//! The host sends one record over the existing stdin pipe. A managed
//! record deliberately cannot deserialize as a bare InstanceSpec.
use super::InstanceSpec;
#[cfg(any(test, feature = "gvproxy"))]
use crate::net::gvproxy::managed::ManagedLaunch;
use crate::net::gvproxy::managed::{ManagedProxyRoute, ManagedRecoveryGateId, ProxyUdp};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Launch {
    Direct {},
    Bound {
        route: Box<ManagedProxyRoute>,
        recovery_gate: ManagedRecoveryGateId,
        udp: ProxyUdp,
    },
}

fn invalid() -> BoxliteError {
    BoxliteError::Engine("Invalid shim network launch".into())
}

impl Launch {
    fn validate(&self, instance: &InstanceSpec) -> BoxliteResult<()> {
        if instance.disable_network
            || instance.network_backend_spec.is_none()
            // Only application templates signal Ready and start a fresh bridge.
            || (instance.checkpoint_restore.is_some() && !instance.signal_ready_on_restore)
        {
            return Err(invalid());
        }
        if let Self::Bound {
            route,
            recovery_gate,
            ..
        } = self
            && (route.binding.epoch != recovery_gate.epoch
                || recovery_gate.epoch.is_empty()
                || recovery_gate.generation.is_empty())
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn encode(&self, instance: &InstanceSpec) -> BoxliteResult<String> {
        #[derive(Serialize)]
        struct Record<'a> {
            instance: &'a InstanceSpec,
            managed_network: &'a Launch,
        }
        self.validate(instance)?;
        serde_json::to_string(&Record {
            instance,
            managed_network: self,
        })
        .map_err(|_| invalid())
    }
}

/// The shim consumes the route once and never puts it in the guest specification.
#[cfg(any(test, feature = "gvproxy"))]
#[derive(Debug)]
pub struct ShimNetwork(Option<ManagedLaunch>);

#[cfg(any(test, feature = "gvproxy"))]
impl ShimNetwork {
    pub fn decode(json: &str) -> BoxliteResult<(InstanceSpec, Self)> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Record {
            instance: InstanceSpec,
            managed_network: Launch,
        }
        let value: serde_json::Value = serde_json::from_str(json).map_err(|_| invalid())?;
        if value.get("managed_network").is_none() && value.get("instance").is_none() {
            let instance = serde_json::from_str(json).map_err(|_| invalid())?;
            return Ok((instance, Self(None)));
        }
        let Record {
            instance,
            managed_network,
        } = serde_json::from_str(json).map_err(|_| invalid())?;
        managed_network.validate(&instance)?;
        let launch = match managed_network {
            Launch::Direct {} => ManagedLaunch {
                route: None,
                recovery_gate: None,
                udp: None,
            },
            Launch::Bound {
                route,
                recovery_gate,
                udp,
            } => ManagedLaunch {
                route: Some(*route),
                recovery_gate: Some(recovery_gate),
                udp: Some(udp),
            },
        };
        Ok((instance, Self(Some(launch))))
    }

    #[cfg(feature = "gvproxy")]
    pub fn start(
        self,
        spec: &crate::net::NetworkBackendSpec,
    ) -> BoxliteResult<(
        crate::net::gvproxy::GvproxyInstance,
        crate::net::NetworkBackendEndpoint,
    )> {
        crate::net::gvproxy::GvproxyInstance::from_launch(spec, self.0.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmm::tests::instance_spec;

    #[test]
    fn managed_bridge_app_restore_keeps_the_current_launch_only_for_templates() {
        let mut spec = instance_spec();
        spec.disable_network = false;
        spec.network_backend_spec =
            Some(serde_json::from_value(serde_json::json!({"socket_path":"net.sock"})).unwrap());
        spec.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("template"));
        let bound: Launch = serde_json::from_value(serde_json::json!({
            "kind": "bound",
            "route": {
                "binding": {"registration_id":"office", "epoch":"boot"},
                "scheme":"https", "host":"proxy.example.org", "port":443,
                "doh_url":"https://dns.google/dns-query", "doh_address":"8.8.8.8:443"
            },
            "recovery_gate":{"epoch":"boot", "generation":"attempt"},
            "udp":"blocked"
        }))
        .unwrap();
        for launch in [Launch::Direct {}, bound] {
            spec.signal_ready_on_restore = false;
            assert!(launch.encode(&spec).is_err());
            spec.signal_ready_on_restore = true;
            let wire = launch.encode(&spec).expect("application template launch");
            let (restored, network) = ShimNetwork::decode(&wire).unwrap();
            assert!(restored.checkpoint_restore.is_some());
            let network = network.0.unwrap();
            match launch {
                Launch::Direct {} => {
                    assert!(network.route.is_none() && network.recovery_gate.is_none())
                }
                Launch::Bound {
                    recovery_gate, udp, ..
                } => {
                    assert_eq!(network.route.unwrap().binding.registration_id, "office");
                    assert_eq!(network.recovery_gate, Some(recovery_gate));
                    assert_eq!(network.udp, Some(udp));
                }
            }
        }
    }

    #[test]
    fn managed_bridge_launch_keeps_ordinary_wire_and_rejects_partial_proxy() {
        let mut spec = instance_spec();
        let original = serde_json::to_string(&spec).unwrap();
        assert!(ShimNetwork::decode(&original).unwrap().1.0.is_none());
        assert!(Launch::Direct {}.encode(&spec).is_err());
        spec.disable_network = false;
        spec.network_backend_spec =
            Some(serde_json::from_value(serde_json::json!({"socket_path":"net.sock"})).unwrap());
        let json = Launch::Direct {}.encode(&spec).unwrap();
        assert!(serde_json::from_str::<InstanceSpec>(&json).is_err());
        let (decoded, net) = ShimNetwork::decode(&json).unwrap();
        assert_eq!(decoded.box_id, spec.box_id);
        assert!(net.0.unwrap().route.is_none());
        let mut broken: serde_json::Value = serde_json::from_str(&json).unwrap();
        broken["managed_network"]["kind"] = "bound".into();
        assert!(ShimNetwork::decode(&broken.to_string()).is_err());
        broken["managed_network"]["kind"] = "direct".into();
        broken["managed_network"]["route"] = "secret".into();
        assert!(ShimNetwork::decode(&broken.to_string()).is_err());
    }
}
