//! Host-only proxy launch configuration and bridge readback.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
use super::GvproxyBackend;
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
use hyper::Method;

/// Non-secret identity published with the installed route.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedProxyIdentity {
    pub registration_id: String,
    pub epoch: String,
}

/// Proxy credentials transferred through the host launch pipe.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedProxyCredential {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for ManagedProxyCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagedProxyCredential([REDACTED])")
    }
}

/// Route selected by the trusted bootstrap coordinator.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedProxyRoute {
    pub binding: ManagedProxyIdentity,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub doh_url: String,
    pub doh_address: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<ManagedProxyCredential>,
}

/// An explicit null unbinds. A rules-only write keeps the bridge's
/// installed credential and therefore carries no proxy address or secret.
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouteChange {
    Keep,
    #[serde(untagged)]
    Replace(Box<ManagedProxyRoute>),
    #[serde(untagged)]
    Direct,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
impl RouteChange {
    pub(crate) fn binding<'a>(
        &'a self,
        before: &'a RouteReceipt,
    ) -> Option<&'a ManagedProxyIdentity> {
        match self {
            Self::Keep => before.binding.as_ref(),
            Self::Replace(route) => Some(&route.binding),
            Self::Direct => None,
        }
    }
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
const GATE: &str = "/network/outbound/recovery-gate";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedRecoveryGateId {
    pub epoch: String,
    pub generation: String,
}

#[cfg(any(test, feature = "gvproxy"))]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedLaunch {
    pub recovery_gate: Option<ManagedRecoveryGateId>,
    pub route: Option<ManagedProxyRoute>,
    pub udp: Option<ProxyUdp>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyUdp {
    Blocked,
    Proxy,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoutePolicy {
    pub mode: NetworkMode,
    pub allow_net: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::runtime::options::present_rules"
    )]
    pub deny_net: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udp: Option<ProxyUdp>,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
impl RoutePolicy {
    /// Mirror the bridge's binding-only transition. Adding an empty deny
    /// marker would reinterpret historical host text as a port rule.
    pub(crate) fn installed_after(&self, previous: &Self) -> Self {
        let mut installed = self.clone();
        if self.deny_net.is_some()
            || previous.deny_net.is_some()
            || self.allow_net != previous.allow_net
        {
            installed.deny_net = self.ordinary().for_storage().deny_net;
        }
        installed
    }

    pub fn ordinary(&self) -> OutboundNetworkConfig {
        OutboundNetworkConfig {
            mode: self.mode.clone(),
            allow_net: self.allow_net.clone(),
            deny_net: self.deny_net.clone(),
        }
    }
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub(crate) struct Gate {
    #[serde(flatten)]
    pub id: ManagedRecoveryGateId,
    pub closed: bool,
    pub sealed: bool,
    pub unbind_pending: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UdpPhase {
    InstalledClosed,
    Open,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UdpRelay {
    #[serde(flatten)]
    pub id: ManagedRecoveryGateId,
    pub phase: UdpPhase,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RouteReceipt {
    pub policy: RoutePolicy,
    pub attempt: String,
    application_state: String,
    pub binding: Option<ManagedProxyIdentity>,
    pub recovery_gate: Gate,
    pub proxy_udp: Option<UdpRelay>,
    proxy_diagnostic: Option<String>,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateAction {
    Release,
    ReleaseUdp,
    SettleUnbind,
    Seal,
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
fn mismatch() -> BoxliteError {
    BoxliteError::Network("Proxy operation was not confirmed".into())
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
impl RouteReceipt {
    pub(crate) fn diagnostic(&self) -> Option<&str> {
        match self.proxy_diagnostic.as_deref()? {
            v @ ("proxy_unreachable"
            | "proxy_auth_failed"
            | "proxy_handshake_failed"
            | "proxy_timeout") => Some(v),
            _ => None,
        }
    }

    fn decode(body: &str) -> BoxliteResult<Self> {
        let proof: Self = serde_json::from_str(body).map_err(|_| mismatch())?;
        let gate = &proof.recovery_gate;
        let udp = proof.policy.mode == NetworkMode::Enabled
            && proof.policy.udp == Some(ProxyUdp::Proxy)
            && !gate.sealed;
        if proof.application_state != "confirmed"
            || proof.attempt.is_empty()
            || gate.id.epoch.is_empty()
            || gate.id.generation.is_empty()
            || proof
                .binding
                .as_ref()
                .is_some_and(|b| b.epoch != gate.id.epoch || b.registration_id.is_empty())
            || (proof.binding.is_none() && proof.policy.udp.is_some())
            || (gate.unbind_pending && proof.binding.is_some())
            || udp != proof.proxy_udp.is_some()
            || proof
                .proxy_udp
                .as_ref()
                .is_some_and(|u| u.id.epoch != gate.id.epoch || u.id.generation.is_empty())
        {
            return Err(mismatch());
        }
        Ok(proof)
    }
}

/// Only a definite rejection permits the runtime to restore the previous pin.
#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
#[derive(Debug)]
pub(crate) enum InstallFailure {
    Rejected(BoxliteError),
    Unconfirmed(BoxliteError),
}

#[cfg(any(feature = "runner-internal", all(test, feature = "gvproxy")))]
impl GvproxyBackend {
    pub(crate) async fn proxy_receipt(&self) -> BoxliteResult<RouteReceipt> {
        let (status, body) = self.request(Method::GET, GATE, None).await?;
        if status != 200 {
            return Err(mismatch());
        }
        RouteReceipt::decode(&body)
    }

    /// Transfer credentials in the request body only. Do not reflect a peer's error body.
    pub(crate) async fn install_route(
        &self,
        before: &RouteReceipt,
        attempt: &str,
        policy: &RoutePolicy,
        route: &RouteChange,
    ) -> Result<RouteReceipt, InstallFailure> {
        use InstallFailure::{Rejected, Unconfirmed};
        policy.ordinary().validate_write().map_err(Rejected)?;
        let binding = route.binding(before);
        let gate = &before.recovery_gate;
        if gate.closed
            || gate.sealed
            || attempt == before.attempt
            || attempt.is_empty()
            || binding.is_some_and(|b| b.epoch != gate.id.epoch)
            || (matches!(route, RouteChange::Keep) && binding.is_none())
            || (binding.is_none() && (before.binding.is_none() || policy.udp.is_some()))
        {
            return Err(Rejected(mismatch()));
        }
        #[derive(Serialize)]
        struct Change<'a> {
            epoch: &'a str,
            previous: &'a str,
            attempt: &'a str,
            route: &'a RouteChange,
        }
        #[derive(Serialize)]
        struct Request<'a> {
            #[serde(flatten)]
            policy: &'a RoutePolicy,
            proxy_change: Change<'a>,
        }
        // The control PUT must explicitly clear prior denials, even when
        // the resulting receipt uses the ordinary unmarked storage form.
        let mut replacement = policy.clone();
        if before.policy.ordinary().has_denies() {
            replacement.deny_net.get_or_insert_default();
        }
        let body = serde_json::to_string(&Request {
            policy: &replacement,
            proxy_change: Change {
                epoch: &gate.id.epoch,
                previous: &before.attempt,
                attempt,
                route,
            },
        })
        .map_err(|_| Rejected(mismatch()))?;
        if body.len() > 65536 {
            return Err(Rejected(BoxliteError::InvalidArgument(
                "Proxy update exceeds 64 KiB".into(),
            )));
        }
        let (status, response) = self
            .request(Method::PUT, "/network/outbound", Some(body))
            .await
            .map_err(Unconfirmed)?;
        // The bridge emits 400 only before replacing the active route.
        if status == 400 {
            return Err(Rejected(mismatch()));
        }
        if status != 200 {
            return Err(Unconfirmed(mismatch()));
        }
        let receipt = RouteReceipt::decode(&response).map_err(Unconfirmed)?;
        if receipt.policy != replacement.installed_after(&before.policy)
            || receipt.attempt != attempt
            || receipt.binding.as_ref() != binding
            || receipt.recovery_gate.id != gate.id
            || receipt.recovery_gate.closed
            || receipt.recovery_gate.sealed
            || receipt.recovery_gate.unbind_pending != binding.is_none()
            || receipt
                .proxy_udp
                .as_ref()
                .is_some_and(|udp| udp.phase != UdpPhase::InstalledClosed)
        {
            return Err(Unconfirmed(mismatch()));
        }
        Ok(receipt)
    }

    /// Only the durable owner may supply this proof. Never look up the latest
    /// relay to release it on behalf of an earlier operation.
    pub(crate) async fn change_gate(
        &self,
        proof: &RouteReceipt,
        action: GateAction,
    ) -> BoxliteResult<RouteReceipt> {
        let mut expected = proof.clone();
        let id = match action {
            GateAction::ReleaseUdp => {
                let udp = expected.proxy_udp.as_mut().ok_or_else(mismatch)?;
                udp.phase = UdpPhase::Open;
                &udp.id
            }
            GateAction::Release => {
                expected.recovery_gate.closed = false;
                &expected.recovery_gate.id
            }
            GateAction::SettleUnbind => {
                expected.recovery_gate.unbind_pending = false;
                &expected.recovery_gate.id
            }
            GateAction::Seal => {
                expected.recovery_gate.closed = true;
                expected.recovery_gate.sealed = true;
                expected.proxy_udp = None;
                &expected.recovery_gate.id
            }
        };
        let body = serde_json::json!({"action":action,"epoch":id.epoch,"generation":id.generation,
            "attempt":proof.attempt,"binding":proof.binding});
        let (status, _) = self
            .request(Method::PUT, GATE, Some(body.to_string()))
            .await?;
        if status != 204 {
            return Err(mismatch());
        }
        let result = self.proxy_receipt().await?;
        // Operational diagnostics can change between the write and its readback.
        expected
            .proxy_diagnostic
            .clone_from(&result.proxy_diagnostic);
        if result != expected {
            return Err(mismatch());
        }
        Ok(result)
    }
}

#[cfg(all(test, feature = "gvproxy"))]
#[path = "tests/managed.rs"]
mod tests;
