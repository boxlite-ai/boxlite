//! Only the Box owner and route identities survive a restart. Credentials
//! arrive on a fresh grant and never enter the Box state.
use super::BoxStore;
use crate::db::db_err;
use crate::net::gvproxy::managed::{
    ManagedProxyIdentity, ManagedRecoveryGateId, ProxyUdp, UdpRelay,
};
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
use crate::net::gvproxy::managed::{RouteReceipt, UdpPhase};
use crate::runtime::options::OutboundNetworkConfig;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Operation {
    pub organization: String,
    pub runner: String,
    pub gate: ManagedRecoveryGateId,
    pub attempt: String,
    pub binding: Option<ManagedProxyIdentity>,
    pub udp: Option<ProxyUdp>,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
impl Operation {
    pub(crate) fn matches(&self, receipt: &RouteReceipt) -> bool {
        self.gate == receipt.recovery_gate.id
            && self.attempt == receipt.attempt
            && self.binding == receipt.binding
            && self.udp == receipt.policy.udp
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Pin {
    Preparing {
        operation: Operation,
        previous: Option<String>,
        policy: OutboundNetworkConfig,
        child: Option<crate::util::PidRecord>,
    },
    Installed {
        operation: Operation,
        relay: Option<UdpRelay>,
    },
}

impl Pin {
    pub(crate) fn operation(&self) -> &Operation {
        match self {
            Self::Preparing { operation, .. } | Self::Installed { operation, .. } => operation,
        }
    }
}

fn conflict() -> BoxliteError {
    BoxliteError::InvalidState("Cannot verify proxy ownership for this operation".into())
}

impl BoxStore {
    pub(crate) fn proxy_pin(&self, id: &str) -> BoxliteResult<Option<Pin>> {
        let conn = self.db.conn();
        let raw: Option<String> = db_err!(
            conn.query_row(
                "SELECT json_extract(json, '$.protected_boot') FROM box_state WHERE id=?1",
                [id],
                |row| row.get(0)
            )
            .optional()
        )?
        .ok_or_else(|| BoxliteError::NotFound(id.into()))?;
        raw.map(|s| serde_json::from_str(&s).map_err(|_| conflict()))
            .transpose()
    }

    /// Reserve before handing a route to the bridge. Even if the process dies
    /// immediately after the switch, an ordinary restart cannot go direct.
    pub(crate) fn begin_proxy(
        &self,
        id: &str,
        before: Option<&Pin>,
        operation: Operation,
        previous: Option<String>,
        policy: OutboundNetworkConfig,
    ) -> BoxliteResult<Pin> {
        if operation.organization.is_empty()
            || operation.runner.is_empty()
            || operation.attempt.is_empty()
            || operation.gate.epoch.is_empty()
            || operation.gate.generation.is_empty()
            || operation
                .binding
                .as_ref()
                .is_some_and(|b| b.epoch != operation.gate.epoch)
            || (operation.binding.is_none() && (before.is_none() || operation.udp.is_some()))
            || before.is_some_and(|pin| {
                matches!(pin, Pin::Preparing { .. })
                    || pin.operation().organization != operation.organization
                    || pin.operation().attempt == operation.attempt
                    || previous.as_ref() != Some(&pin.operation().attempt)
            })
        {
            return Err(conflict());
        }
        let pin = Pin::Preparing {
            operation,
            previous,
            policy,
            child: None,
        };
        self.replace_pin(id, before, Some(&pin), None)?;
        Ok(pin)
    }

    #[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
    pub(crate) fn cancel_rejected_update(
        &self,
        id: &str,
        pending: &Pin,
        prior: Option<&Pin>,
    ) -> BoxliteResult<()> {
        let Pin::Preparing {
            previous: Some(previous),
            child: None,
            ..
        } = pending
        else {
            return Err(conflict());
        };
        if prior.is_some_and(|pin| &pin.operation().attempt != previous) {
            return Err(conflict());
        }
        self.replace_pin(id, Some(pending), prior, None)
    }

    pub(crate) fn record_proxy_child(
        &self,
        id: &str,
        pending: &mut Pin,
        pid: u32,
    ) -> BoxliteResult<()> {
        let mut started = pending.clone();
        let Pin::Preparing { child, .. } = &mut started else {
            return Err(conflict());
        };
        if pid == 0 {
            return Err(conflict());
        }
        // Cold fallback may replace only the exact, reaped template child.
        // Permission failures and PID reuse are not evidence of exit.
        if let Some(previous) = child {
            let old = i32::try_from(previous.pid).map_err(|_| conflict())?;
            // SAFETY: signal zero probes a positive PID without signalling it.
            if old <= 0
                || unsafe { libc::kill(old, 0) } != -1
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            {
                return Err(conflict());
            }
        }
        *child = Some(crate::util::PidRecord {
            pid,
            start_time: crate::util::process_start_time(pid),
        });
        self.replace_pin(id, Some(pending), Some(&started), None)?;
        *pending = started;
        Ok(())
    }

    /// Install the rules and the release identity together. No decision to
    /// forward is made here. A separate primary grant owns that decision.
    #[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
    pub(crate) fn persist_proxy(
        &self,
        id: &str,
        pending: &Pin,
        receipt: &RouteReceipt,
    ) -> BoxliteResult<Pin> {
        let Pin::Preparing {
            operation, policy, ..
        } = pending
        else {
            return Err(conflict());
        };
        if !operation.matches(receipt)
            || policy.clone().for_storage() != receipt.policy.ordinary()
            || receipt
                .proxy_udp
                .as_ref()
                .is_some_and(|u| u.phase != UdpPhase::InstalledClosed)
            || receipt.recovery_gate.sealed
            || receipt.recovery_gate.unbind_pending != operation.binding.is_none()
        {
            return Err(conflict());
        }
        let installed = Pin::Installed {
            operation: operation.clone(),
            relay: receipt.proxy_udp.clone(),
        };
        let policy = serde_json::to_string(&receipt.policy.ordinary()).map_err(|_| conflict())?;
        self.replace_pin(id, Some(pending), Some(&installed), Some(&policy))?;
        Ok(installed)
    }

    #[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
    pub(crate) fn settle_direct(
        &self,
        id: &str,
        installed: &Pin,
        receipt: &RouteReceipt,
    ) -> BoxliteResult<()> {
        let Pin::Installed {
            operation,
            relay: None,
        } = installed
        else {
            return Err(conflict());
        };
        let gate = &receipt.recovery_gate;
        if !operation.matches(receipt)
            || operation.binding.is_some()
            || gate.closed
            || gate.sealed
            || gate.unbind_pending
        {
            return Err(conflict());
        }
        self.replace_pin(id, Some(installed), None, None)
    }

    #[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
    pub(crate) fn rollback_boot(
        &self,
        id: &str,
        owner: &Operation,
        predecessor: Option<Operation>,
    ) -> BoxliteResult<()> {
        let pin = self.proxy_pin(id)?;
        if pin.as_ref().map(Pin::operation) == predecessor.as_ref() {
            return Ok(());
        }
        if pin.as_ref().map(Pin::operation) != Some(owner)
            || predecessor.as_ref().is_some_and(|p| {
                p.organization != owner.organization
                    || p.runner != owner.runner
                    || p.attempt == owner.attempt
                    || p.binding.is_none()
            })
        {
            return Err(conflict());
        }
        let stopped = predecessor.map(|operation| Pin::Installed {
            operation,
            relay: None,
        });
        self.replace_pin(id, pin.as_ref(), stopped.as_ref(), None)
    }

    /// A stopped first bind has no predecessor pin. Keep the exact abort
    /// receipt with the restored rules until the next route change.
    #[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
    pub(crate) fn abort_update(
        &self,
        id: &str,
        owner: &Operation,
        predecessor: Option<Operation>,
        policy: &OutboundNetworkConfig,
    ) -> BoxliteResult<()> {
        let current = self.proxy_pin(id)?;
        let restored = predecessor.map(|operation| Pin::Installed {
            operation,
            relay: None,
        });
        let receipt = serde_json::to_string(&(owner, &restored, policy)).map_err(|_| conflict())?;
        let conn = self.db.conn();
        if current == restored {
            let matches: bool = db_err!(conn.query_row(
                "SELECT json_extract(json,'$.proxy_abort') IS ?2 FROM box_state WHERE id=?1",
                params![id, receipt],
                |row| row.get(0)
            ))?;
            return if matches { Ok(()) } else { Err(conflict()) };
        }
        if current.as_ref().map(Pin::operation) != Some(owner) {
            return Err(conflict());
        }
        let rows = db_err!(conn.execute(
            "UPDATE box_state SET json=json_set(
               CASE WHEN ?3 IS NULL THEN json_remove(json,'$.protected_boot')
                    ELSE json_set(json,'$.protected_boot',json(?3)) END,
               '$.outbound_policy',json(?4),'$.proxy_abort',?5)
             WHERE id=?1 AND json_extract(json,'$.protected_boot') IS ?2",
            params![
                id,
                encode_pin(current.as_ref())?,
                encode_pin(restored.as_ref())?,
                serde_json::to_string(policy).map_err(|_| conflict())?,
                receipt
            ],
        ))?;
        if rows != 1 {
            return Err(conflict());
        }
        Ok(())
    }

    fn replace_pin(
        &self,
        id: &str,
        before: Option<&Pin>,
        next: Option<&Pin>,
        policy: Option<&str>,
    ) -> BoxliteResult<()> {
        let conn = self.db.conn();
        let rows = db_err!(conn.execute(
            "UPDATE box_state SET json=json_remove(CASE
               WHEN ?3 IS NULL THEN json_remove(json,'$.protected_boot')
               WHEN ?4 IS NULL THEN json_set(json,'$.protected_boot',json(?3))
               ELSE json_set(json,'$.protected_boot',json(?3),'$.outbound_policy',json(?4)) END, '$.proxy_abort')
             WHERE id=?1 AND json_extract(json,'$.protected_boot') IS ?2",
            params![id, encode_pin(before)?, encode_pin(next)?, policy],
        ))?;
        if rows != 1 {
            return Err(conflict());
        }
        Ok(())
    }
}

fn encode_pin(pin: Option<&Pin>) -> BoxliteResult<Option<String>> {
    pin.map(serde_json::to_string)
        .transpose()
        .map_err(|_| conflict())
}
