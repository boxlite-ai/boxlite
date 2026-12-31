use boxlite::NetworkMode;
use boxlite::litebox::HealthState as CoreHealthState;
use boxlite::runtime::options::PortProtocol;
use boxlite::runtime::types::{
    BoxInfo, BoxStateInfo, BoxStatus, NetworkInfo, OutboundNetworkInfo, PublishedPort,
};
use napi::bindgen_prelude::{Either, Null};
use napi_derive::napi;

fn port_protocol_to_string(protocol: PortProtocol) -> String {
    match protocol {
        PortProtocol::Tcp => "tcp",
        PortProtocol::Udp => "udp",
    }
    .to_string()
}

fn network_mode_to_string(mode: NetworkMode) -> String {
    match mode {
        NetworkMode::Enabled => "enabled",
        NetworkMode::Disabled => "disabled",
    }
    .to_string()
}

// ============================================================================
// PublishedPort / NetworkInfo - Resolved network metadata
// ============================================================================

#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsPublishedPort {
    #[napi(js_name = "guestPort")]
    pub guest_port: u16,
    #[napi(js_name = "hostIp")]
    pub host_ip: String,
    #[napi(js_name = "hostPort")]
    pub host_port: u16,
    pub protocol: String,
}

impl From<PublishedPort> for JsPublishedPort {
    fn from(port: PublishedPort) -> Self {
        Self {
            guest_port: port.guest_port,
            host_ip: port.host_ip,
            host_port: port.host_port,
            protocol: port_protocol_to_string(port.protocol),
        }
    }
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsOutboundNetworkInfo {
    pub mode: String,
    #[napi(js_name = "allowNet")]
    pub allow_net: Vec<String>,
    #[napi(js_name = "denyNet")]
    pub deny_net: Option<Vec<String>>,
}

impl From<OutboundNetworkInfo> for JsOutboundNetworkInfo {
    fn from(direction: OutboundNetworkInfo) -> Self {
        Self {
            mode: network_mode_to_string(direction.mode),
            allow_net: direction.allow_net,
            deny_net: direction.deny_net,
        }
    }
}

#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsInboundNetworkInfo {
    pub mode: String,
    #[napi(js_name = "allowNet")]
    pub allow_net: Vec<String>,
}

impl From<boxlite::InboundNetworkInfo> for JsInboundNetworkInfo {
    fn from(direction: boxlite::InboundNetworkInfo) -> Self {
        Self {
            mode: network_mode_to_string(direction.mode),
            allow_net: direction.allow_net,
        }
    }
}

#[napi(object, use_nullable = true)]
#[derive(Clone, Debug)]
pub struct JsNetworkInfo {
    pub outbound: JsOutboundNetworkInfo,
    pub inbound: JsInboundNetworkInfo,
    /// Mirrors `outbound.mode` so pre-split readers keep working.
    ///
    /// @deprecated Read `outbound.mode`.
    pub mode: String,
    /// Mirrors `outbound.allowNet` so pre-split readers keep working.
    ///
    /// @deprecated Read `outbound.allowNet`.
    #[napi(js_name = "allowNet")]
    pub allow_net: Vec<String>,
    /// `None` becomes `null` when this handle does not know the bindings; an
    /// empty array means there are no active publications.
    #[napi(js_name = "publishedPorts")]
    pub published_ports: Option<Vec<JsPublishedPort>>,
}

impl From<NetworkInfo> for JsNetworkInfo {
    fn from(network: NetworkInfo) -> Self {
        let outbound = JsOutboundNetworkInfo::from(network.outbound);
        Self {
            mode: outbound.mode.clone(),
            allow_net: outbound.allow_net.clone(),
            outbound,
            inbound: JsInboundNetworkInfo::from(network.inbound),
            published_ports: network
                .published_ports
                .map(|ports| ports.into_iter().map(JsPublishedPort::from).collect()),
        }
    }
}

// ============================================================================
// HealthState - Health check state enumeration
// ============================================================================

/// Health state of a box.
#[napi(string_enum)]
#[derive(Clone, Debug)]
pub enum JsHealthState {
    /// No health check configured
    None,
    /// Within start_period, not yet checked
    Starting,
    /// Last health check passed
    Healthy,
    /// Failed retries consecutive checks
    Unhealthy,
}

fn health_state_to_js(state: &CoreHealthState) -> JsHealthState {
    match state {
        CoreHealthState::None => JsHealthState::None,
        CoreHealthState::Starting => JsHealthState::Starting,
        CoreHealthState::Healthy => JsHealthState::Healthy,
        CoreHealthState::Unhealthy => JsHealthState::Unhealthy,
    }
}

// ============================================================================
// HealthStatus - Health check status
// ============================================================================

/// Health status of a box with health check enabled.
///
/// Tracks the current health state and consecutive failure count.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsHealthStatus {
    /// Current health state
    pub state: JsHealthState,
    /// Consecutive health check failures
    pub failures: u32,
    /// Last health check timestamp (ISO 8601 format)
    pub last_check: Option<String>,
}

// ============================================================================
// BoxStateInfo - Runtime state (Docker-like State object)
// ============================================================================

/// Runtime state information for a box.
///
/// Contains dynamic state that changes during the box lifecycle,
/// following Docker's State object pattern.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsBoxStateInfo {
    /// Current lifecycle status ("configured", "running", "stopped", etc.)
    pub status: String,

    /// Whether the box is currently running
    pub running: bool,

    /// Process ID of the VMM subprocess (undefined if not running)
    pub pid: Option<u32>,

    /// How the box's main command ended, set once the runtime recorded it and
    /// undefined otherwise. Stopping a box signals that command, so this also
    /// carries what the stop produced.
    ///
    /// `0` is a real value here — it is what separates a command that
    /// succeeded from one that did not — so callers must check for
    /// `undefined` rather than for falsiness.
    pub exit_code: Option<i32>,
}

fn status_to_string(status: BoxStatus) -> String {
    match status {
        BoxStatus::Unknown => "unknown",
        BoxStatus::Configured => "configured",
        BoxStatus::Running => "running",
        BoxStatus::Stopping => "stopping",
        BoxStatus::Stopped => "stopped",
        BoxStatus::Paused => "paused",
        BoxStatus::Failed => "failed",
    }
    .to_string()
}

impl From<BoxStateInfo> for JsBoxStateInfo {
    fn from(state_info: BoxStateInfo) -> Self {
        Self {
            status: status_to_string(state_info.status),
            running: state_info.running,
            pid: state_info.pid,
            exit_code: state_info.exit_code,
        }
    }
}

// ============================================================================
// BoxInfo - Container info with nested state
// ============================================================================

/// Public metadata about a box (returned by list operations).
///
/// Provides read-only information about a box's identity, configuration,
/// and runtime state. The `state` field contains dynamic runtime information.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsBoxInfo {
    /// Unique box identifier (ULID format)
    pub id: String,

    /// User-defined name (optional)
    pub name: Option<String>,

    /// Runtime state information
    pub state: JsBoxStateInfo,

    /// Creation timestamp (ISO 8601 format)
    pub created_at: String,

    /// When the box most recently entered `Running` (RFC 3339), when recorded
    pub started_at: Option<String>,

    /// When the box was last active (RFC 3339), as recorded by the control
    /// plane; absent for local runtimes and before any activity
    pub last_activity_at: Option<String>,

    /// Image reference or rootfs path
    pub image: String,

    /// Allocated CPU count
    pub cpus: f64,

    /// Allocated memory in MiB
    pub memory_mib: u32,

    /// Configured or resized virtual root disk size in GiB, when reported.
    #[napi(js_name = "diskSizeGb")]
    pub disk_size_gb: Option<i64>,

    /// Guest privilege recorded at creation, when the producer reported it.
    pub privileged: Option<bool>,

    /// VMM backend recorded at creation (`"libkrun"` or `"native"`), when reported.
    pub vmm: Option<String>,

    /// Network configuration and resolved local publications, when available.
    pub network: Either<JsNetworkInfo, Null>,

    /// Bandwidth caps applied to the box, when it is capped and the producer
    /// reports caps.
    pub network_rate_limit: Option<crate::advanced_options::JsNetworkRateLimit>,

    /// Idle time in seconds before AutoStop; 0 disables it.
    #[napi(js_name = "autoStop")]
    pub auto_stop: u32,

    /// Stopped time in seconds before AutoDelete; 0 disables it.
    #[napi(js_name = "autoDelete")]
    pub auto_delete: u32,

    /// Whether the box automatically resumes when accessed after AutoStop.
    #[napi(js_name = "autoResume")]
    pub auto_resume: bool,

    /// Health status
    pub health_status: JsHealthStatus,
}

impl From<BoxInfo> for JsBoxInfo {
    fn from(info: BoxInfo) -> Self {
        let state_info = BoxStateInfo::from(&info);
        let state = JsBoxStateInfo::from(state_info);
        let health_status = JsHealthStatus {
            state: health_state_to_js(&info.health_status.state),
            failures: info.health_status.failures,
            last_check: info.health_status.last_check.map(|dt| dt.to_rfc3339()),
        };
        Self {
            id: info.id.to_string(),
            name: info.name,
            state,
            created_at: info.created_at.to_rfc3339(),
            started_at: info.started_at.map(|at| at.to_rfc3339()),
            last_activity_at: info.last_activity_at.map(|at| at.to_rfc3339()),
            image: info.image,
            cpus: info.cpus,
            memory_mib: info.memory_mib,
            disk_size_gb: info
                .disk_size_gb
                .map(|size| i64::try_from(size).unwrap_or(i64::MAX)),
            privileged: info.privileged,
            vmm: info.vmm.map(|v| v.as_str().to_string()),
            network: match info.network {
                Some(network) => Either::A(JsNetworkInfo::from(network)),
                None => Either::B(Null),
            },
            network_rate_limit: info.network_rate_limit.map(Into::into),
            auto_stop: info.auto_stop,
            auto_delete: info.auto_delete,
            auto_resume: info.auto_resume,
            health_status,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    use boxlite::runtime::options::PortProtocol;
    use boxlite::{
        BoxID, BoxInfo, BoxStatus, HealthStatus, InboundNetworkInfo, NetworkInfo, NetworkMode,
        OutboundNetworkInfo, PublishedPort,
    };

    use napi::bindgen_prelude::Either;

    use super::JsBoxInfo;

    fn core_info(network: Option<NetworkInfo>) -> BoxInfo {
        BoxInfo {
            id: BoxID::parse("box-node-info").unwrap(),
            name: Some("node-info".to_string()),
            status: BoxStatus::Running,
            created_at: SystemTime::UNIX_EPOCH.into(),
            last_updated: SystemTime::UNIX_EPOCH.into(),
            pid: Some(1234),
            image: "alpine:latest".to_string(),
            cpus: 2.0,
            memory_mib: 512,
            disk_size_gb: None,
            privileged: None,
            vmm: None,
            network,
            network_rate_limit: None,
            labels: HashMap::new(),
            auto_stop: 0,
            auto_delete: 0,
            auto_resume: true,
            health_status: HealthStatus::default(),
            exit_code: None,
            started_at: None,
            last_activity_at: None,
            resolved_image: None,
        }
    }

    // 0 is a real exit code — it is what separates a command that succeeded
    // from one that did not — so the binding has to carry it as a value rather
    // than fold it into "nothing recorded".
    #[test]
    fn box_info_conversion_carries_the_main_command_exit_code() {
        for code in [0, 42] {
            let mut info = core_info(None);
            info.exit_code = Some(code);

            assert_eq!(JsBoxInfo::from(info).state.exit_code, Some(code));
        }

        assert_eq!(JsBoxInfo::from(core_info(None)).state.exit_code, None);
    }

    #[test]
    fn box_info_conversion_preserves_network_and_publication_state() {
        let resolved = JsBoxInfo::from(core_info(Some(NetworkInfo::new(
            OutboundNetworkInfo {
                deny_net: None,
                mode: NetworkMode::Enabled,
                allow_net: vec!["api.example.com".to_string()],
            },
            InboundNetworkInfo {
                mode: NetworkMode::Disabled,
                allow_net: Vec::new(),
            },
            Some(vec![PublishedPort {
                guest_port: 3000,
                host_ip: "127.0.0.1".to_string(),
                host_port: 49152,
                protocol: PortProtocol::Tcp,
            }]),
        ))));

        let network = match resolved.network {
            Either::A(network) => network,
            Either::B(_) => panic!("network metadata missing"),
        };
        assert_eq!(network.outbound.mode, "enabled");
        assert_eq!(network.outbound.allow_net, vec!["api.example.com"]);
        assert_eq!(network.inbound.mode, "disabled");
        let ports = network.published_ports.expect("resolved publications");
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].guest_port, 3000);
        assert_eq!(ports[0].host_ip, "127.0.0.1");
        assert_eq!(ports[0].host_port, 49152);
        assert_eq!(ports[0].protocol, "tcp");

        let resolved_empty = JsBoxInfo::from(core_info(Some(NetworkInfo::new(
            OutboundNetworkInfo {
                deny_net: None,
                mode: NetworkMode::Disabled,
                allow_net: Vec::new(),
            },
            InboundNetworkInfo {
                mode: NetworkMode::Enabled,
                allow_net: Vec::new(),
            },
            Some(Vec::new()),
        ))));
        let network = match resolved_empty.network {
            Either::A(network) => network,
            Either::B(_) => panic!("network metadata missing"),
        };
        assert!(
            network
                .published_ports
                .expect("resolved publications")
                .is_empty()
        );

        let unresolved = JsBoxInfo::from(core_info(Some(NetworkInfo::new(
            OutboundNetworkInfo {
                deny_net: None,
                mode: NetworkMode::Enabled,
                allow_net: Vec::new(),
            },
            InboundNetworkInfo {
                mode: NetworkMode::Enabled,
                allow_net: Vec::new(),
            },
            None,
        ))));
        let network = match unresolved.network {
            Either::A(network) => network,
            Either::B(_) => panic!("network metadata missing"),
        };
        assert!(network.published_ports.is_none());

        assert!(matches!(
            JsBoxInfo::from(core_info(None)).network,
            Either::B(_)
        ));
    }

    #[test]
    fn box_info_conversion_exposes_started_at() {
        let mut info = core_info(None);
        info.started_at = Some((SystemTime::UNIX_EPOCH + Duration::from_secs(1)).into());

        let started = JsBoxInfo::from(info);
        assert_eq!(
            started.started_at.as_deref(),
            Some("1970-01-01T00:00:01+00:00")
        );
        assert!(JsBoxInfo::from(core_info(None)).started_at.is_none());
    }

    #[test]
    fn box_info_conversion_exposes_last_activity_at() {
        let mut info = core_info(None);
        info.last_activity_at = Some((SystemTime::UNIX_EPOCH + Duration::from_secs(2)).into());

        let active = JsBoxInfo::from(info);
        assert_eq!(
            active.last_activity_at.as_deref(),
            Some("1970-01-01T00:00:02+00:00")
        );
        assert!(JsBoxInfo::from(core_info(None)).last_activity_at.is_none());
    }

    /// Only a capped box carries the object; its uncapped directions are
    /// `undefined` rather than `0`.
    #[test]
    fn box_info_conversion_exposes_the_network_rate_limit() {
        use boxlite::runtime::advanced_options::NetworkRateLimit;

        assert!(
            JsBoxInfo::from(core_info(None))
                .network_rate_limit
                .is_none()
        );

        let mut info = core_info(None);
        info.network_rate_limit = Some(NetworkRateLimit {
            tx_kbps: Some(20_000),
            rx_kbps: None,
        });
        let limit = JsBoxInfo::from(info)
            .network_rate_limit
            .expect("capped box");
        assert_eq!(limit.tx_kbps, Some(20_000.0));
        assert_eq!(limit.rx_kbps, None);
    }

    #[test]
    fn box_info_conversion_exposes_vmm() {
        use boxlite::VmmKind;

        for (vmm, expected) in [
            (Some(VmmKind::Libkrun), Some("libkrun")),
            (Some(VmmKind::Native), Some("native")),
            (None, None),
        ] {
            let mut info = core_info(None);
            info.vmm = vmm;
            assert_eq!(JsBoxInfo::from(info).vmm.as_deref(), expected);
        }
    }
}
