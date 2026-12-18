//! Protected bootstrap admission under the Box lifecycle lock.

use super::{BoxImpl, BoxStatus};
use crate::litebox::protected_boot::{
    BootRecoveryGate, ProtectedBootAttempt, ProtectedBootKey, ProtectedBootOutcome,
    ProtectedBootReceipt, ProtectedBootRequest, ProtectedGateReceipt, ProtectedGateRequest,
    ProtectedSealedEvidence,
};
use crate::litebox::protected_outbound::ProtectedRouteSnapshot;
use crate::net::gvproxy::{GvproxyBackend, RecoveryGateAction};
use crate::net::{NetworkBackendConfig, OutboundApplicationState, OutboundRevision};
use crate::runtime::options::NetworkSpec;
use crate::util::{PidFileReader, PidRecord, process_start_time};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::time::{Duration, Instant};

impl BoxImpl {
    pub(crate) async fn has_protected_boot(&self) -> BoxliteResult<bool> {
        self.with_operation(async {
            Ok(self
                .runtime
                .box_manager
                .protected_boot(self.id())?
                .is_some_and(|record| !record.settled_direct()))
        })
        .await
    }

    pub(crate) async fn bootstrap_protected(
        &self,
        request: ProtectedBootRequest,
        migration_attempt: Option<OutboundRevision>,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        request.key.validate()?;
        if let Some(import) = migration_attempt.as_ref()
            && (!request.restart
                || self.config.options.advanced.runner_allocation() != Some(import)
                || self
                    .config
                    .options
                    .advanced
                    .imported_disk_checksum
                    .is_none())
        {
            return Err(conflict(
                "Protected restart does not match the imported disk",
            ));
        }
        if let Some(allocation) = self.config.options.advanced.runner_allocation() {
            let is_allocation_attempt = allocation == &request.key.attempt_id;
            if request.restart == is_allocation_attempt {
                return Err(conflict("Protected boot does not match the allocation"));
            }
        }
        self.with_operation(async {
            let manager = &self.runtime.box_manager;
            let mut record = manager.protected_boot(self.id())?.unwrap_or_default();
            let key = request.key.clone();
            if record
                .retired
                .iter()
                .any(|receipt| receipt.key.attempt_id == key.attempt_id)
            {
                return Err(conflict("Protected bootstrap attempt is retired"));
            }
            if let Some(active) = record.active.as_ref() {
                if active.key != key
                    || active.recovery_gate.as_ref().map(|gate| &gate.generation)
                        != request.recovery_generation.as_ref()
                {
                    return Err(conflict(
                        "A different protected bootstrap attempt is admitted",
                    ));
                }
                return self.confirm_protected_boot(&key).await;
            }
            let generation = request.recovery_generation.clone()
                .ok_or_else(|| conflict("Fresh protected startup requires a recovery generation"))?;
            {
                let state = self.state.read();
                let restart = migration_attempt.is_none() && request.restart
                    && state.status == BoxStatus::Stopped
                    && !self.config.options.removes_on_stop()
                    && (record.retired.iter().any(|retired| retired.epoch.is_some())
                        || (self.config.options.advanced.runner_allocation().is_none()
                            && key.registration_id.is_none()
                            && record.retired.is_empty()));
                let first_migrated_boot = migration_attempt.is_some()
                    && state.status == BoxStatus::Configured
                    && record.retired.is_empty();
                let fresh = (!request.restart || first_migrated_boot)
                    && self.can_admit_protected_boot(state.status, !record.retired.is_empty());
                if !(restart || fresh)
                    || record.outbound.pending.is_some()
                    || record.outbound.unbind_settlement.is_some()
                    || state.pid.is_some()
                    || has_shim(&self.layout.pid_file_path())
                {
                    return Err(conflict(
                        "Protected bootstrap requires a fresh Guest network and disabled automatic removal",
                    ));
                }
            }
            let attempt = ProtectedBootAttempt {
                key: key.clone(),
                epoch: OutboundRevision::fresh(),
                spawning: false,
                owner: None,
                confirmed: false,
                recovery_gate: Some(BootRecoveryGate {
                    generation,
                    seal_requested: false,
                    seal_confirmed: false,
                    released: false,
                    evidence: None,
                }),
            };
            let launch = request.into_launch(&attempt)?;
            record.outbound = Default::default();
            record.removable_attempt = None;
            record.active = Some(attempt);
            manager.save_protected_boot(self.id(), &record)?;
            if self.start_inner(Instant::now(), Some(launch)).await? {
                for listener in &self.event_listeners {
                    listener.on_box_started(self.id());
                }
            }
            self.confirm_protected_boot(&key).await
        })
        .await
    }

    pub(crate) fn runner_allocation(&self) -> Option<crate::net::OutboundRevision> {
        self.config.options.advanced.runner_allocation().cloned()
    }

    pub(crate) async fn change_protected_gate(
        &self,
        request: ProtectedGateRequest,
        action: RecoveryGateAction,
    ) -> BoxliteResult<ProtectedGateReceipt> {
        self.with_operation(async {
            let manager = &self.runtime.box_manager;
            let mut record = manager.protected_boot(self.id())?.unwrap_or_default();
            if matches!(action, RecoveryGateAction::Seal) {
                return self.seal_protected_gate(&mut record, request).await;
            }
            let initial = record
                .active
                .as_ref()
                .ok_or_else(|| conflict("Missing protected epoch"))?;
            let outbound = self.protected_outbound_durable(&record, initial).await?;
            if outbound.snapshot.policy.proxies_udp()
                && (request.outbound.as_ref() != Some(&outbound)
                    || record.outbound.unbind_settlement.is_some()
                    || manager
                        .outbound_control(self.id())?
                        .is_some_and(|control| control.pending.is_some()))
            {
                return Err(conflict("Protected UDP startup state differs"));
            }
            if request
                .outbound
                .as_ref()
                .is_some_and(|claimed| claimed != &outbound)
                || (request.outbound.is_none()
                    && (outbound.snapshot != initial.key.policy
                        || outbound.binding != initial.binding()))
            {
                return Err(conflict("Protected recovery route differs"));
            }
            let attempt = record
                .active
                .as_mut()
                .filter(|attempt| {
                    attempt.confirmed
                        && attempt.key == request.key
                        && attempt.epoch == request.epoch
                })
                .ok_or_else(|| conflict("Protected recovery attempt differs"))?;
            let id = attempt
                .gate_id()
                .filter(|id| id.generation == request.generation)
                .ok_or_else(|| conflict("Protected recovery gate generation differs"))?;
            let gate = attempt
                .recovery_gate
                .as_mut()
                .ok_or_else(|| conflict("Protected recovery gate is missing"))?;
            if gate.seal_requested || record.outbound.pending.is_some() {
                return Err(conflict("Protected recovery gate is retired"));
            }
            let boot = attempt.receipt(ProtectedBootOutcome::Confirmed);
            let backend = self.protected_bridge();
            Self::verify_protected_bridge(
                &backend,
                attempt,
                self.verify_protected_owner(attempt)?,
                &outbound,
            )
            .await?;
            backend
                .change_recovery_gate(
                    &id,
                    &outbound.snapshot.revision,
                    outbound.binding.as_ref(),
                    action,
                )
                .await?;
            let attempt = record
                .active
                .as_mut()
                .ok_or_else(|| conflict("Protected recovery attempt is missing"))?;
            let observed = Self::verify_protected_bridge(
                &backend,
                attempt,
                self.verify_protected_owner(attempt)?,
                &outbound,
            )
            .await?;
            let gate = observed
                .recovery_gate
                .filter(|gate| !gate.closed && !gate.sealed)
                .ok_or_else(|| conflict("Protected recovery gate change is unconfirmed"))?;
            let stored = attempt
                .recovery_gate
                .as_mut()
                .ok_or_else(|| conflict("Protected recovery gate is missing"))?;
            stored.released = true;
            manager.save_protected_boot(self.id(), &record)?;
            if outbound.snapshot.policy.proxies_udp() {
                let udp = observed
                    .proxy_udp
                    .ok_or_else(|| conflict("Protected UDP startup installation is unconfirmed"))?;
                let binding = outbound
                    .binding
                    .as_ref()
                    .ok_or_else(|| conflict("Protected UDP startup binding is missing"))?;
                backend
                    .release_proxy_udp(
                        &crate::net::gvproxy::ManagedRecoveryGateId {
                            epoch: udp.epoch.clone(),
                            generation: udp.generation.clone(),
                        },
                        &outbound.snapshot.revision,
                        binding,
                    )
                    .await?;
                let attempt = record
                    .active
                    .as_ref()
                    .ok_or_else(|| conflict("Protected recovery attempt is missing"))?;
                let opened = Self::verify_protected_bridge(
                    &backend,
                    attempt,
                    self.verify_protected_owner(attempt)?,
                    &outbound,
                )
                .await?;
                if !opened.proxy_udp.is_some_and(|next| {
                    next.epoch == udp.epoch
                        && next.generation == udp.generation
                        && next.phase == crate::net::gvproxy::ManagedProxyUdpPhase::Open
                }) {
                    return Err(conflict("Protected UDP startup release is unconfirmed"));
                }
            }
            Ok(ProtectedGateReceipt {
                boot,
                generation: gate.generation,
                closed: gate.closed,
                sealed: gate.sealed,
                outbound,
                evidence: None,
            })
        })
        .await
    }

    async fn seal_protected_gate(
        &self,
        record: &mut crate::litebox::protected_boot::ProtectedBootState,
        request: ProtectedGateRequest,
    ) -> BoxliteResult<ProtectedGateReceipt> {
        let attempt = record
            .active
            .as_ref()
            .filter(|attempt| {
                attempt.key == request.key
                    && attempt.epoch == request.epoch
                    && attempt
                        .recovery_gate
                        .as_ref()
                        .is_some_and(|gate| gate.generation == request.generation)
            })
            .ok_or_else(|| conflict("Protected recovery attempt differs"))?;
        let boot = attempt.receipt(ProtectedBootOutcome::Confirmed);
        if let Some(evidence) = attempt
            .recovery_gate
            .as_ref()
            .and_then(|gate| gate.evidence.clone())
        {
            return Ok(ProtectedGateReceipt {
                boot,
                generation: request.generation,
                closed: true,
                sealed: !evidence.terminated,
                outbound: evidence.durable.clone(),
                evidence: Some(evidence),
            });
        }
        let durable = self.protected_outbound_durable(record, attempt).await?;
        let id = attempt
            .gate_id()
            .ok_or_else(|| conflict("Protected recovery gate is missing"))?;
        let manager = &self.runtime.box_manager;
        let owner_exited = {
            let state = self.state.read();
            attempt.confirmed
                && attempt
                    .owner
                    .is_some_and(|owner| owner.start_time.is_some() && !owns_shim(owner))
                && !state.status.is_active()
                && state.pid.is_none()
                && !has_shim(&self.layout.pid_file_path())
        };
        let terminated = if owner_exited {
            self.reap_protected_orphans(attempt).await;
            termination_confirmed(self.id(), attempt)
        } else {
            false
        };
        let installed = if terminated {
            None
        } else {
            let owner = self.verify_protected_owner(attempt)?;
            let backend = self.protected_bridge();
            let observed = backend.managed_proxy_status().await?;
            if !observed
                .recovery_gate
                .as_ref()
                .is_some_and(|gate| gate.epoch == id.epoch && gate.generation == id.generation)
                || observed
                    .binding
                    .as_ref()
                    .is_some_and(|binding| binding.epoch != id.epoch)
                || !owns_shim(owner)
            {
                return Err(conflict("Installed protected epoch is unconfirmed"));
            }
            let stored = record
                .active
                .as_mut()
                .and_then(|attempt| attempt.recovery_gate.as_mut())
                .ok_or_else(|| conflict("Protected recovery gate is missing"))?;
            stored.seal_requested = true;
            manager.save_protected_boot(self.id(), record)?;
            backend
                .change_recovery_gate(
                    &id,
                    &observed.status.snapshot.revision,
                    observed.binding.as_ref(),
                    RecoveryGateAction::Seal,
                )
                .await?;
            let sealed = backend.managed_proxy_status().await?;
            if !sealed.recovery_gate.as_ref().is_some_and(|gate| {
                gate.epoch == id.epoch
                    && gate.generation == id.generation
                    && gate.closed
                    && gate.sealed
            }) || sealed.status.snapshot != observed.status.snapshot
                || sealed.binding != observed.binding
                || !owns_shim(owner)
            {
                return Err(conflict("Protected epoch sealing is unconfirmed"));
            }
            (sealed.status.application_state == OutboundApplicationState::Confirmed).then_some(
                ProtectedRouteSnapshot {
                    snapshot: sealed.status.snapshot,
                    binding: sealed.binding,
                },
            )
        };
        let evidence = ProtectedSealedEvidence {
            durable: durable.clone(),
            installed,
            terminated,
            pending: record
                .outbound
                .pending
                .as_ref()
                .map(|pending| pending.update.clone()),
            rollback: record.outbound.rollback.clone(),
            unbind_settlement: record.outbound.unbind_settlement.clone(),
            ordinary_pending: manager
                .outbound_control(self.id())?
                .is_some_and(|control| control.pending.is_some()),
        };
        let stored = record
            .active
            .as_mut()
            .and_then(|attempt| attempt.recovery_gate.as_mut())
            .ok_or_else(|| conflict("Protected recovery gate is missing"))?;
        stored.seal_requested = true;
        stored.seal_confirmed = !terminated;
        stored.released = false;
        stored.evidence = Some(evidence.clone());
        manager.save_protected_boot(self.id(), record)?;
        Ok(ProtectedGateReceipt {
            boot,
            generation: request.generation,
            closed: true,
            sealed: !terminated,
            outbound: durable,
            evidence: Some(evidence),
        })
    }

    pub(crate) async fn protected_boot_receipt(
        &self,
        key: &ProtectedBootKey,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        self.with_operation(async {
            let record = self
                .runtime
                .box_manager
                .protected_boot(self.id())?
                .unwrap_or_default();
            if let Some(receipt) = record.retired.iter().find(|receipt| &receipt.key == key) {
                return Ok(receipt.clone());
            }
            let active = record
                .active
                .as_ref()
                .filter(|active| &active.key == key && active.confirmed)
                .ok_or_else(|| conflict("Protected startup is unconfirmed"))?;
            let expected = self.protected_outbound_durable(&record, active).await?;
            self.verify_protected_boot(active, &expected).await?;
            Ok(active.receipt(ProtectedBootOutcome::Confirmed))
        })
        .await
    }

    pub(crate) async fn retire_protected_boot(
        &self,
        key: ProtectedBootKey,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        self.retire_protected_boot_inner(key, false, None).await
    }

    pub(crate) async fn stop_and_retire_protected(
        &self,
        key: ProtectedBootKey,
        expected_epoch: Option<OutboundRevision>,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        self.retire_protected_boot_inner(key, true, expected_epoch)
            .await
    }

    async fn retire_protected_boot_inner(
        &self,
        key: ProtectedBootKey,
        stop_owned: bool,
        expected_epoch: Option<OutboundRevision>,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        key.validate()?;
        self.with_operation(async {
            let manager = &self.runtime.box_manager;
            let mut record = manager.protected_boot(self.id())?.unwrap_or_default();
            if let Some(receipt) = record
                .retired
                .iter()
                .find(|receipt| receipt.key.attempt_id == key.attempt_id)
            {
                return if receipt.key == key && (expected_epoch.is_none() || receipt.epoch == expected_epoch) {
                    Ok(receipt.clone())
                } else {
                    Err(conflict("Retired attempt identity differs"))
                };
            }
            // Check under the lifecycle lock before sealing a gate or stopping its owner.
            if let Some(epoch) = expected_epoch.as_ref()
                && record.active.as_ref().map(|boot| &boot.epoch) != Some(epoch)
            {
                return Err(conflict("Protected stop does not match its epoch"));
            }
            if record.active.is_none()
                && record.retired.is_empty()
                && self.config.options.advanced.runner_allocation()
                    .is_some_and(|reserved| reserved != &key.attempt_id)
            {
                return Err(conflict("Retirement does not match the reserved allocation"));
            }
            if stop_owned && let Some(attempt) = record.active.as_ref() {
                if attempt.key != key {
                    return Err(conflict("Protected stop does not match its attempt"));
                }
                let mut seal = attempt
                    .recovery_gate
                    .as_ref()
                    .filter(|gate| attempt.confirmed && !gate.seal_confirmed && gate.evidence.is_none())
                    .map(|gate| ProtectedGateRequest {
                        key: key.clone(),
                        epoch: attempt.epoch.clone(),
                        generation: gate.generation.clone(),
                        outbound: None,
                    });
                if attempt.owner.is_some_and(owns_shim) && let Some(request) = seal.take() {
                    self.seal_protected_gate(&mut record, request).await?;
                }
                let attempt = record
                    .active
                    .as_ref()
                    .ok_or_else(|| conflict("Protected stop lost its attempt"))?;
                let pid_file = self.layout.pid_file_path();
                if self.state.read().status.is_active() {
                    if !attempt.owner.is_some_and(owns_shim)
                        && (attempt.owner.is_none() || has_shim(&pid_file))
                    {
                        return Err(conflict("Protected stop has no exact process owner"));
                    }
                    // Stop can reattach the VM. Keep that future out of every retirement replay.
                    Box::pin(self.stop_inner()).await?;
                }
                self.reap_protected_orphans(attempt).await;
                if let Some(request) = seal {
                    self.seal_protected_gate(&mut record, request).await?;
                }
            }
            let state = self.state.read();
            let legacy_unbound_restart = key.registration_id.is_none() && state.status == BoxStatus::Stopped
                && !self.config.options.removes_on_stop();
            if record.active.is_none()
                && !self.can_admit_protected_boot(state.status, !record.retired.is_empty())
                && !legacy_unbound_restart
            {
                return Err(conflict(
                    "Protected bootstrap requires a fresh Guest network and disabled automatic removal",
                ));
            }
            if state.status.is_active()
                || state.pid.is_some()
                || has_shim(&self.layout.pid_file_path())
            {
                return Err(conflict("Protected bootstrap child may still be live"));
            }
            let receipt = match record.active.take() {
                Some(attempt) => {
                    if attempt.key != key
                        || (attempt.confirmed
                            && attempt.recovery_gate.as_ref().is_some_and(|gate| {
                                !gate.seal_confirmed
                                    && !gate.evidence.as_ref().is_some_and(|proof| proof.terminated)
                            }))
                        || !termination_confirmed(self.id(), &attempt)
                    {
                        return Err(conflict("Protected bootstrap retirement is unconfirmed"));
                    }
                    // Sealed evidence belongs to the terminated epoch. Keep the retirement receipt
                    // and persisted policy, and discard authorizations that cannot cross a restart.
                    record.outbound = Default::default();
                    attempt.receipt(ProtectedBootOutcome::Retired)
                }
                None => ProtectedBootReceipt {
                    key,
                    epoch: None,
                    generation: None,
                    outcome: ProtectedBootOutcome::Retired,
                },
            };
            record.removable_attempt = Some(receipt.key.attempt_id.clone());
            record.retired.push(receipt.clone());
            manager.save_protected_boot(self.id(), &record)?;
            Ok(receipt)
        })
        .await
    }

    pub(crate) async fn remove_retired_allocation(
        &self,
        receipt: &ProtectedBootReceipt,
    ) -> BoxliteResult<()> {
        self.with_operation(async {
            if has_shim(&self.layout.pid_file_path()) {
                return Err(conflict("Protected removal may still have a live shim"));
            }
            self.runtime
                .remove_box_with_retirement(self.id(), false, Some((receipt, None)))
        })
        .await
    }

    async fn reap_protected_orphans(&self, attempt: &ProtectedBootAttempt) {
        // An admitted owner proves membership in this Box's cgroup. The
        // remaining tree can outlive the launcher after a crash.
        if attempt.owner.is_some()
            && !has_shim(&self.layout.pid_file_path())
            && !termination_confirmed(self.id(), attempt)
        {
            // The PID file can disappear before the last process exits.
            // A host without cgroup cleanup still needs the bounded wait.
            crate::jailer::reap_box(self.id());
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while !termination_confirmed(self.id(), attempt) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        }
    }

    fn can_admit_protected_boot(&self, status: BoxStatus, has_retirement: bool) -> bool {
        matches!(self.config.options.network, NetworkSpec::Disabled)
            && !self.config.options.removes_on_stop()
            && status.can_start()
            && (has_retirement || status == BoxStatus::Configured)
    }

    async fn confirm_protected_boot(
        &self,
        key: &ProtectedBootKey,
    ) -> BoxliteResult<ProtectedBootReceipt> {
        let manager = &self.runtime.box_manager;
        let mut record = manager.protected_boot(self.id())?.unwrap_or_default();
        let active = record
            .active
            .as_ref()
            .ok_or_else(|| conflict("Missing protected epoch"))?;
        let expected = self.protected_outbound_durable(&record, active).await?;
        let attempt = record
            .active
            .as_mut()
            .filter(|attempt| &attempt.key == key)
            .ok_or_else(|| conflict("Protected bootstrap attempt differs"))?;
        self.verify_protected_boot(attempt, &expected).await?;
        let receipt = attempt.receipt(ProtectedBootOutcome::Confirmed);
        if !attempt.confirmed {
            attempt.confirmed = true;
            if attempt.recovery_gate.is_some() {
                record.outbound.committed = Some(expected.clone());
                manager.save_protected_outbound(
                    self.id(),
                    &record,
                    Some(&expected.snapshot.ordinary()),
                )?;
                self.state.write().outbound_policy = Some(expected.snapshot.policy.ordinary());
            } else {
                manager.save_protected_boot(self.id(), &record)?;
            }
        }
        Ok(receipt)
    }

    pub(super) async fn verify_protected_boot(
        &self,
        attempt: &ProtectedBootAttempt,
        expected: &ProtectedRouteSnapshot,
    ) -> BoxliteResult<()> {
        Self::verify_protected_bridge(
            &self.protected_bridge(),
            attempt,
            self.verify_protected_owner(attempt)?,
            expected,
        )
        .await?;
        Ok(())
    }

    pub(super) fn verify_protected_owner(
        &self,
        attempt: &ProtectedBootAttempt,
    ) -> BoxliteResult<PidRecord> {
        let owner = attempt
            .owner
            .ok_or_else(|| conflict("Missing protected bootstrap process owner"))?;
        let state = self.runtime.box_manager.update_box(self.id())?;
        if state.status != BoxStatus::Running || state.pid != Some(owner.pid) || !owns_shim(owner) {
            return Err(conflict("Protected Guest readiness is unconfirmed"));
        }
        Ok(owner)
    }

    pub(super) fn protected_bridge(&self) -> GvproxyBackend {
        GvproxyBackend::from_config(&NetworkBackendConfig {
            outbound_disabled: true,
            socket_path: self.layout.net_backend_socket_path(),
            ca_dir: self.layout.ca_dir(),
            allow_net: Vec::new(),
            secrets: Vec::new(),
            rate_limit: Default::default(),
        })
    }

    async fn verify_protected_bridge(
        backend: &GvproxyBackend,
        attempt: &ProtectedBootAttempt,
        owner: PidRecord,
        expected: &ProtectedRouteSnapshot,
    ) -> BoxliteResult<crate::net::gvproxy::ManagedProxyStatus> {
        let observed = backend.managed_proxy_status().await?;
        let gate_matches = match (attempt.gate_id(), &observed.recovery_gate) {
            (Some(id), Some(gate)) => {
                gate.epoch == id.epoch
                    && gate.generation == id.generation
                    && (attempt.confirmed || (gate.closed && !gate.sealed))
            }
            // Previously admitted boots may have a bridge-assigned generation.
            (None, Some(gate)) => {
                attempt.confirmed
                    && expected
                        .binding
                        .as_ref()
                        .is_some_and(|binding| binding.epoch == attempt.epoch)
                    && gate.epoch == attempt.epoch
                    && !gate.closed
                    && !gate.sealed
                    && !gate.unbind_pending
            }
            (None, None) => attempt.confirmed,
            _ => false,
        };
        // Sealing removes the UDP generation. Reattaching to stop the VM
        // requires the same durable seal and the live closed gate.
        let sealed = attempt.confirmed
            && observed.proxy_udp.is_none()
            && observed
                .recovery_gate
                .as_ref()
                .is_some_and(|gate| gate.closed && gate.sealed)
            && attempt.recovery_gate.as_ref().is_some_and(|gate| {
                gate.seal_requested
                    && gate.seal_confirmed
                    && !gate.released
                    && gate.evidence.as_ref().is_some_and(|proof| {
                        !proof.terminated
                            && proof.durable == *expected
                            && proof.installed.as_ref() == Some(expected)
                    })
            });
        if observed.status.application_state != OutboundApplicationState::Confirmed
            || observed.status.snapshot != expected.snapshot
            || observed.binding != expected.binding
            || (expected.snapshot.policy.proxies_udp()
                && !sealed
                && (!observed
                    .capabilities
                    .iter()
                    .any(|value| value == "managed-proxy-udp-v1")
                    || !observed.proxy_udp.as_ref().is_some_and(|udp| {
                        udp.epoch == attempt.epoch
                            && (attempt.confirmed
                                || udp.phase
                                    == crate::net::gvproxy::ManagedProxyUdpPhase::InstalledClosed)
                    })))
            || (observed.recovery_gate.is_some()
                && !observed
                    .capabilities
                    .iter()
                    .any(|capability| capability == "managed-proxy-v1"))
            || !gate_matches
            || !owns_shim(owner)
        {
            return Err(conflict(
                "Installed proxy snapshot does not confirm protected startup",
            ));
        }
        Ok(observed)
    }
}

fn has_shim(path: &std::path::Path) -> bool {
    !matches!(
        PidFileReader::at(path).process_identity(),
        crate::util::ProcessIdentity::Absent
    )
}

fn owns_shim(owner: PidRecord) -> bool {
    owner.start_time.is_some()
        && process_start_time(owner.pid) == owner.start_time
        && crate::util::is_process_alive(owner.pid)
}

fn termination_confirmed(box_id: &crate::BoxID, attempt: &ProtectedBootAttempt) -> bool {
    let Some(owner) = attempt.owner else {
        return !attempt.spawning;
    };
    if owner.pid <= 1 || owns_shim(owner) {
        return false;
    }
    crate::jailer::protected_processes_terminated(box_id, owner.pid)
}

fn conflict(message: &str) -> BoxliteError {
    BoxliteError::InvalidState(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::OutboundSnapshot;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn protected_boot_reads_legacy_gate_free_bridge() {
        let temp = tempfile::TempDir::new_in("/tmp").unwrap();
        let config = NetworkBackendConfig {
            outbound_disabled: true,
            socket_path: temp.path().join("net.sock"),
            ca_dir: temp.path().to_path_buf(),
            allow_net: vec![],
            secrets: vec![],
            rate_limit: Default::default(),
        };
        let listener = tokio::net::UnixListener::bind(crate::net::gvproxy::control_socket_path(
            &config.socket_path,
        ))
        .unwrap();
        let key = ProtectedBootKey {
            runner_id: OutboundRevision::fresh(),
            attempt_id: OutboundRevision::fresh(),
            registration_id: Some(OutboundRevision::fresh()),
            registration_revision: Some(OutboundRevision::parse("1").unwrap()),
            policy: OutboundSnapshot {
                policy: Default::default(),
                revision: OutboundRevision::fresh(),
            }
            .into(),
        };
        let owner = PidRecord::current();
        let attempt = ProtectedBootAttempt {
            key,
            epoch: OutboundRevision::fresh(),
            spawning: false,
            owner: Some(owner),
            confirmed: true,
            recovery_gate: None,
        };
        let expected = ProtectedRouteSnapshot {
            snapshot: attempt.key.policy.clone(),
            binding: attempt.binding(),
        };
        let response = serde_json::json!({
            "policy": expected.snapshot.policy,
            "revision": expected.snapshot.revision,
            "application_state": "confirmed",
            "capabilities": ["revision-v1"],
            "binding": expected.binding,
        })
        .to_string();
        let bridge = tokio::spawn(async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let n = peer.read(&mut request).await.unwrap();
            assert!(request[..n].starts_with(b"GET /network/outbound/status HTTP/1.1"));
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            peer.write_all(reply.as_bytes()).await.unwrap();
        });
        let observed = BoxImpl::verify_protected_bridge(
            &GvproxyBackend::from_config(&config),
            &attempt,
            owner,
            &expected,
        )
        .await;
        bridge.await.unwrap();
        assert!(observed.is_ok(), "{observed:?}");
    }
}
