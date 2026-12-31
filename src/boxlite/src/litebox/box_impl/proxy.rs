//! Runner-only control under the same operation lock as ordinary networking.
//! A bridge reply proves installation. Only a separate matching grant may
//! release a direct route or enable its newly installed UDP relay.
use super::*;
use crate::db::proxy::{Operation, Pin};
use crate::net::{
    NetworkBackendConfig,
    gvproxy::{
        GvproxyBackend,
        managed::{
            GateAction, InstallFailure, ManagedProxyRoute, ManagedRecoveryGateId, ProxyUdp,
            RouteChange, RoutePolicy, RouteReceipt, UdpPhase, UdpRelay,
        },
    },
};
use crate::vmm::shim_launch::Launch;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestoredDisk {
    native_id: String,
    restore_key: String,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Direct {
        limits: Option<crate::litebox::state::BootLimits>,
    },
    Boot {
        limits: Option<crate::litebox::state::BootLimits>,
        organization: String,
        runner: String,
        previous: Option<String>,
        disk: Option<RestoredDisk>,
        gate: ManagedRecoveryGateId,
        route: Box<ManagedProxyRoute>,
        udp: ProxyUdp,
    },
    CheckFull,
    Stop {
        owner: Operation,
    },
    VerifyExit {
        owner: Operation,
    },
    CheckStopped {
        owner: Operation,
        #[serde(deserialize_with = "Option::deserialize")]
        predecessor: Option<Operation>,
        disk: Option<RestoredDisk>,
    },
    AbortUpdate {
        owner: Operation,
        previous: String,
        #[serde(deserialize_with = "Option::deserialize")]
        predecessor: Option<Operation>,
        expected: RoutePolicy,
    },
    RollbackBoot {
        owner: Operation,
        #[serde(deserialize_with = "Option::deserialize")]
        predecessor: Option<Operation>,
    },
    Inspect,
    Apply {
        owner: Operation,
        previous: String,
        expected: RoutePolicy,
        policy: RoutePolicy,
        // Omitting a route must never be interpreted as requesting direct access.
        route: RouteChange,
    },
    Gate {
        owner: Operation,
        action: GateAction,
        relay: Option<ManagedRecoveryGateId>,
        policy: Option<RoutePolicy>,
    },
}

fn conflict() -> BoxliteError {
    BoxliteError::InvalidState("Proxy owner, policy or installation changed".into())
}

fn reply(live: &RouteReceipt) -> BoxliteResult<String> {
    #[derive(Serialize)]
    struct Reply<'a> {
        attempt: &'a str,
        policy: &'a RoutePolicy,
        binding: &'a Option<crate::net::gvproxy::managed::ManagedProxyIdentity>,
        recovery_gate: &'a crate::net::gvproxy::managed::Gate,
        proxy_udp: &'a Option<UdpRelay>,
        diagnostic: Option<&'a str>,
    }
    serde_json::to_string(&Reply {
        attempt: &live.attempt,
        policy: &live.policy,
        binding: &live.binding,
        recovery_gate: &live.recovery_gate,
        proxy_udp: &live.proxy_udp,
        diagnostic: live.diagnostic(),
    })
    .map_err(|_| conflict())
}

fn installed(pin: &Pin, live: &RouteReceipt) -> bool {
    let Pin::Installed { operation, relay } = pin else {
        return false;
    };
    operation.matches(live)
        && (live.recovery_gate.sealed
            || relay.as_ref().map(|r| &r.id) == live.proxy_udp.as_ref().map(|r| &r.id))
}

impl BoxImpl {
    fn verified_proxy_exit(&self) -> BoxliteResult<BoxState> {
        use crate::util::{PausedShimState, PidFileReader};
        let state = self.refresh_state()?;
        if !matches!(state.status, BoxStatus::Stopped | BoxStatus::Failed) || state.pid.is_some() {
            return Err(conflict());
        }
        let path = self.layout.pid_file_path();
        let reader = PidFileReader::at(&path);
        if path.try_exists().map_err(|_| conflict())? {
            reader.read()?;
        }
        if !matches!(reader.inspect_for_pid(None), PausedShimState::Exited) {
            return Err(conflict());
        }
        Ok(state)
    }

    pub(crate) async fn runner_proxy(&self, request: &str) -> BoxliteResult<String> {
        let command: Request = serde_json::from_str(request)
            .map_err(|_| BoxliteError::InvalidArgument("Invalid Runner proxy operation".into()))?;
        let command = match command {
            Request::CheckFull => {
                let _lock = self.enter_operation().await?;
                if self
                    .runtime
                    .box_manager
                    .store()
                    .proxy_pin(self.id().as_str())?
                    .is_some()
                {
                    return Err(conflict());
                }
                return Ok("{}".into());
            }
            Request::VerifyExit { owner } => {
                let _lock = self.enter_operation().await?;
                let pin = self
                    .runtime
                    .box_manager
                    .store()
                    .proxy_pin(self.id().as_str())?;
                if !matches!(pin, Some(Pin::Installed { operation, .. }) if operation == owner) {
                    return Err(conflict());
                }
                self.verified_proxy_exit()?;
                return Ok("{}".into());
            }
            Request::Stop { owner } => {
                let lock = Arc::new(self.enter_operation().await?);
                let pin = self
                    .runtime
                    .box_manager
                    .store()
                    .proxy_pin(self.id().as_str())?;
                if !matches!(pin, Some(Pin::Installed { operation, .. }) if operation == owner) {
                    return Err(conflict());
                }
                if self.state.read().status != BoxStatus::Stopped {
                    self.stop_inner_with_guard(None, Some(lock)).await?;
                }
                return Ok("{}".into());
            }
            Request::CheckStopped {
                owner,
                predecessor,
                disk,
            } => {
                let _lock = self.enter_operation().await?;
                let store = self.runtime.box_manager.store();
                let state = self.refresh_state()?;
                if !state.status.can_start() || state.pid.is_some() {
                    return Err(conflict());
                }
                match (store.proxy_pin(self.id().as_str())?, predecessor, disk) {
                    (Some(Pin::Installed { operation, .. }), Some(old), None)
                        if operation == old
                            && old.runner == owner.runner
                            && old.organization == owner.organization
                            && old.gate.epoch != owner.gate.epoch
                            && old.attempt != owner.attempt
                            && old.binding.is_some() => {}
                    (None, None, Some(disk))
                        if disk.native_id == self.id().as_str()
                            && store.matches_restore(self.id(), &disk.restore_key)? => {}
                    _ => return Err(conflict()),
                }
                return Ok("{}".into());
            }
            Request::AbortUpdate {
                owner,
                previous,
                predecessor,
                expected,
            } => {
                let lock = Arc::new(self.enter_operation().await?);
                let store = self.runtime.box_manager.store();
                let id = self.id().as_str();
                let pin = store.proxy_pin(id)?;
                let current = pin.as_ref().map(Pin::operation);
                if previous == owner.attempt
                    || predecessor.as_ref().is_some_and(|p| {
                        p.attempt != previous
                            || p.gate != owner.gate
                            || p.runner != owner.runner
                            || p.organization != owner.organization
                            || p.binding.is_none()
                    })
                    || expected.udp != predecessor.as_ref().and_then(|p| p.udp)
                {
                    return Err(conflict());
                }
                if current != Some(&owner) && current != predecessor.as_ref() {
                    return Err(conflict());
                }
                let running = self.state.read().status == BoxStatus::Running;
                let released = current.is_none() && owner.binding.is_none();
                if released && running {
                    // The stop raced a lost release reply. Reconcile the live
                    // rules just as a settlement retry would before confirming.
                    Request::Gate {
                        owner,
                        action: GateAction::SettleUnbind,
                        relay: None,
                        policy: Some(expected),
                    }
                } else if current != Some(&owner) && running {
                    // Authorization raced delivery. Return the normal inspection
                    // receipt so the API can verify that nothing was installed.
                    Request::Inspect
                } else {
                    if running {
                        self.stop_inner_with_guard(None, Some(lock.clone())).await?;
                    }
                    let state = self.verified_proxy_exit()?;
                    let policy = expected.ordinary();
                    if current.is_none()
                        && !released
                        && state
                            .outbound_policy
                            .unwrap_or_else(|| self.config.options.outbound_config())
                            != policy
                    {
                        return Err(conflict());
                    }
                    store.abort_update(id, &owner, &previous, predecessor, &policy)?;
                    self.state.write().outbound_policy = Some(policy);
                    return Ok(r#"{"stopped":true}"#.into());
                }
            }
            Request::RollbackBoot { owner, predecessor } => {
                let lock = Arc::new(self.enter_operation().await?);
                let store = self.runtime.box_manager.store();
                let id = self.id().as_str();
                let pin = store.proxy_pin(id)?;
                let current = pin.as_ref().map(Pin::operation);
                if current != Some(&owner) && current != predecessor.as_ref() {
                    return Err(conflict());
                }
                if self.state.read().status == BoxStatus::Running {
                    if current != Some(&owner) {
                        return Err(conflict());
                    }
                    self.stop_inner_with_guard(None, Some(lock.clone())).await?;
                }
                let state = self.refresh_state()?;
                if !state.status.can_start() || state.pid.is_some() {
                    return Err(conflict());
                }
                store.rollback_boot(id, &owner, predecessor)?;
                return Ok("{}".into());
            }
            Request::Direct { limits }
                if matches!(
                    self.config.options.network,
                    crate::runtime::options::NetworkSpec::Disabled
                ) =>
            {
                // No NIC means no bridge launch. Cold start still checks the disk pin.
                self.start_with_network(limits, None).await?;
                return Ok("{}".into());
            }
            Request::Direct { .. } if self.state.read().status == BoxStatus::Running => command,
            Request::Direct { limits } => {
                let boot = crate::litebox::init::ProxyBoot {
                    organization: String::new(),
                    runner: String::new(),
                    previous: None,
                    launch: Launch::Direct {},
                };
                self.start_with_network(limits, Some(Box::new(boot)))
                    .await?;
                // Ordinary creation publishes StartedAt on success. A separate
                // inspection is required only before a later binding.
                return Ok("{}".into());
            }
            Request::Boot {
                limits,
                organization,
                runner,
                previous,
                disk,
                gate,
                route,
                udp,
            } => {
                if let Some(disk) = disk
                    && (disk.native_id != self.id().as_str()
                        || previous.is_some()
                        || !self
                            .runtime
                            .box_manager
                            .store()
                            .matches_restore(self.id(), &disk.restore_key)?)
                {
                    return Err(conflict());
                }
                let boot = crate::litebox::init::ProxyBoot {
                    organization,
                    runner,
                    previous,
                    launch: Launch::Bound {
                        route,
                        recovery_gate: gate,
                        udp,
                    },
                };
                self.start_with_network(limits, Some(Box::new(boot)))
                    .await?;
                Request::Inspect
            }
            c => c,
        };
        let (guard, current, control) = self.running_outbound().await?;
        let store = self.runtime.box_manager.store();
        let id = self.id().as_str();
        let saved = current
            .outbound_policy
            .clone()
            .unwrap_or_else(|| self.config.options.outbound_config());
        let backend = GvproxyBackend::from_config(&NetworkBackendConfig {
            socket_path: self.layout.net_backend_socket_path(),
            allow_net: crate::net::StartupRules::saved(
                saved.allow_net.clone(),
                saved.deny_net.clone(),
            ),
            outbound_disabled: false,
            secrets: Vec::new(),
            ca_dir: self.layout.ca_dir(),
            rate_limit: Default::default(),
        });
        let live = backend.proxy_receipt().await?;
        let mut pin = store.proxy_pin(id)?;
        // A replay may only observe the existing managed direct run. Never
        // settle or promote a pending route on behalf of an ordinary start.
        if matches!(command, Request::Direct { .. }) && pin.is_some() {
            return Err(conflict());
        }
        // A crash after the bridge installed a closed route may have lost
        // its reply. Observe the exact operation without redelivering credentials.
        if let Some(
            pending @ Pin::Preparing {
                operation, child, ..
            },
        ) = &pin
        {
            if !operation.matches(&live)
                || child.is_some_and(|pid| Some(pid.pid) != current.pid)
                || (child.is_some()
                    && (!live.recovery_gate.closed || saved != live.policy.ordinary()))
            {
                return Err(conflict());
            }
            pin = Some(store.persist_proxy(id, pending, &live)?);
            self.state.write().outbound_policy = Some(live.policy.ordinary());
        } else if live.policy.ordinary() != saved {
            return Err(conflict());
        }
        match pin.as_ref() {
            Some(p) if installed(p, &live) => {}
            None if live.binding.is_none()
                && !live.recovery_gate.unbind_pending
                && !live.recovery_gate.closed
                && !live.recovery_gate.sealed => {}
            _ => return Err(conflict()),
        }
        // A release may have taken effect just before the process lost the
        // acknowledgement. Only an exact, open direct receipt settles that pin.
        if let Some(installed) = &pin
            && live.binding.is_none()
            && !live.recovery_gate.unbind_pending
        {
            store.settle_direct(id, installed, &live)?;
            pin = None;
        }
        match command {
            Request::Direct { .. } => Ok("{}".into()),
            Request::Inspect => {
                if pin.is_none() {
                    store.observe_direct(id, &live)?;
                }
                reply(&live)
            }
            Request::Apply {
                owner,
                previous,
                expected,
                policy,
                route,
            } => {
                if previous != live.attempt
                    || expected != live.policy
                    || owner.gate != live.recovery_gate.id
                    || owner.binding.as_ref() != route.binding(&live)
                    || owner.udp != policy.udp
                    || owner.binding.is_some() != owner.udp.is_some()
                    || live.recovery_gate.unbind_pending
                    || live.recovery_gate.closed
                    || live.recovery_gate.sealed
                    || owner.attempt == previous
                    || pin.as_ref().is_some_and(|p| {
                        p.operation().runner != owner.runner
                            || p.operation().organization != owner.organization
                    })
                    || live
                        .proxy_udp
                        .as_ref()
                        .is_some_and(|u| u.phase == UdpPhase::InstalledClosed)
                {
                    return Err(conflict());
                }
                policy.ordinary().validate_write()?;
                let pending = store.begin_proxy(
                    id,
                    pin.as_ref(),
                    owner,
                    Some(previous),
                    policy.installed_after(&live.policy).ordinary(),
                )?;
                let updated = match backend
                    .install_route(&live, &pending.operation().attempt, &policy, &route)
                    .await
                {
                    Ok(receipt) => receipt,
                    Err(InstallFailure::Rejected(error)) => {
                        store.cancel_rejected_update(id, &pending, pin.as_ref())?;
                        return Err(error);
                    }
                    Err(InstallFailure::Unconfirmed(error)) => return Err(error),
                };
                store.persist_proxy(id, &pending, &updated)?;
                self.state.write().outbound_policy = Some(updated.policy.ordinary());
                reply(&updated)
            }
            // Only an already-open direct route can reach this arm without a pin.
            // A late ordinary PUT can change its rules after the release reply was lost.
            Request::Gate {
                owner,
                action: GateAction::SettleUnbind,
                relay: None,
                policy: Some(policy),
            } if pin.is_none() && owner.matches(&live) && policy.udp.is_none() => {
                store.verify_direct_release(id, &owner, &policy.ordinary())?;
                if live.policy == policy {
                    return reply(&live);
                }
                let mut rules = policy.ordinary();
                // A rules PUT cannot restore an unmarked historical port rule.
                if rules.deny_net.is_none() && rules.needs_extended_storage() {
                    return Err(conflict());
                }
                // The committed policy is complete, including an empty deny list.
                rules.deny_net.get_or_insert_default();
                rules.validate_write()?;
                let _guard = self
                    .replace_outbound_locked(guard, current, control, rules)
                    .await?;
                let updated = backend.proxy_receipt().await?;
                if !owner.matches(&updated)
                    || updated.policy != policy
                    || updated.recovery_gate != live.recovery_gate
                {
                    return Err(conflict());
                }
                reply(&updated)
            }
            Request::Gate {
                owner,
                action,
                relay,
                policy,
            } => {
                let installed = pin.as_ref().ok_or_else(conflict)?;
                if installed.operation() != &owner
                    || !owner.matches(&live)
                    || policy
                        .is_some_and(|p| action != GateAction::SettleUnbind || p != live.policy)
                {
                    return Err(conflict());
                }
                match action {
                    GateAction::ReleaseUdp
                        if relay.is_some()
                            && relay.as_ref() == live.proxy_udp.as_ref().map(|r| &r.id) => {}
                    GateAction::SettleUnbind if relay.is_none() && live.binding.is_none() => {}
                    GateAction::Release if relay.is_none() && live.binding.is_some() => {}
                    GateAction::Seal if relay.is_none() => {}
                    _ => return Err(conflict()),
                }
                let changed = backend.change_gate(&live, action).await?;
                if action == GateAction::SettleUnbind {
                    store.settle_direct(id, installed, &changed)?;
                }
                reply(&changed)
            }
            _ => Err(conflict()),
        }
    }
}
