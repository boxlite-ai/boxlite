use std::path::PathBuf;
use std::time::Duration;

use boxlite::runtime::advanced_options::{
    AdvancedBoxOptions, ContainerCapabilities, HealthCheckOptions, SecurityOptions,
};
use boxlite::runtime::constants::images;
use boxlite::runtime::options::{
    BoxOptions, BoxliteOptions, CreateBoxOptions, ImageRegistry, ImageRegistryAuth,
    InboundNetworkConfig, MountSpec, NetworkMode, NetworkSpec, OutboundNetworkConfig, PortProtocol,
    PortSpec, RegistryTransport, RootfsSpec, Secret, VolumeSpec,
};
use napi::bindgen_prelude::{
    Either, Error, FromNapiValue, JsObjectValue, JsValue, Null, Object, Unknown, ValidateNapiValue,
    ValueType, sys,
};
use napi_derive::napi;

#[cfg(test)]
use crate::advanced_options::JsContainerCapabilities;
use crate::advanced_options::{JsAdvancedBoxOptions, JsSecurityOptions};

#[cfg(test)]
#[path = "../tests/options/checkpoint_options.rs"]
mod checkpoint_options;

/// Health check options for boxes.
///
/// Defines how to periodically check if a box's guest agent is responsive.
/// Similar to Docker's HEALTHCHECK directive.
///
/// This is an advanced option - most users should rely on the defaults.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsHealthCheckOptions {
    /// Time between health checks (seconds)
    #[napi(js_name = "interval")]
    pub interval_seconds: f64,

    /// Time to wait before considering the check failed (seconds)
    #[napi(js_name = "timeout")]
    pub timeout_seconds: f64,

    /// Number of consecutive failures before marking as unhealthy
    pub retries: u32,

    /// Startup period before health checks count toward failures (seconds)
    #[napi(js_name = "startPeriod")]
    pub start_period_seconds: f64,
}

impl From<JsHealthCheckOptions> for HealthCheckOptions {
    fn from(js_config: JsHealthCheckOptions) -> Self {
        Self {
            interval: Duration::from_secs(js_config.interval_seconds as u64),
            timeout: Duration::from_secs(js_config.timeout_seconds as u64),
            retries: js_config.retries,
            start_period: Duration::from_secs(js_config.start_period_seconds as u64),
        }
    }
}

/// Runtime configuration options.
///
/// Controls where BoxLite stores runtime data (images, boxes, databases).
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsOptions {
    /// Home directory for BoxLite data (defaults to ~/.boxlite)
    pub home_dir: Option<String>,
    /// Registry transport, TLS, search, and auth configuration.
    pub image_registries: Option<Vec<JsImageRegistry>>,
}

pub(crate) fn js_options_into_core(js_opts: JsOptions) -> napi::Result<BoxliteOptions> {
    let mut config = BoxliteOptions::default();

    if let Some(home_dir) = js_opts.home_dir {
        config.home_dir = PathBuf::from(home_dir);
    }

    if let Some(image_registries) = js_opts.image_registries {
        config.image_registries = image_registries
            .into_iter()
            .map(js_image_registry_into_core)
            .collect::<napi::Result<Vec<_>>>()?;
    }

    Ok(config)
}

/// Authentication for an OCI registry host.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsImageRegistryAuth {
    pub username: Option<String>,
    pub password: Option<String>,
    pub bearer_token: Option<String>,
}

/// Registry host configuration for OCI image pulls.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsImageRegistry {
    /// Registry host name, optionally including a port. Do not include a URL scheme.
    pub host: String,
    /// "https" or "http". Defaults to "https".
    pub transport: Option<String>,
    /// Disable TLS certificate and hostname verification for HTTPS registries.
    pub skip_verify: Option<bool>,
    /// Include this host when resolving unqualified image references.
    pub search: Option<bool>,
    /// Authentication credentials for this registry.
    pub auth: Option<JsImageRegistryAuth>,
}

fn js_image_registry_into_core(registry: JsImageRegistry) -> napi::Result<ImageRegistry> {
    validate_registry_host(&registry.host)?;

    let transport = parse_registry_transport(registry.transport.as_deref().unwrap_or("https"))?;
    let auth = registry
        .auth
        .map(js_registry_auth_into_core)
        .transpose()?
        .unwrap_or_default();

    Ok(ImageRegistry {
        host: registry.host,
        transport,
        skip_verify: registry.skip_verify.unwrap_or(false),
        search: registry.search.unwrap_or(false),
        auth,
    })
}

fn js_registry_auth_into_core(auth: JsImageRegistryAuth) -> napi::Result<ImageRegistryAuth> {
    if let Some(token) = auth.bearer_token {
        return Ok(ImageRegistryAuth::Bearer { token });
    }

    match (auth.username, auth.password) {
        (None, None) => Ok(ImageRegistryAuth::Anonymous),
        (Some(username), Some(password)) => Ok(ImageRegistryAuth::Basic { username, password }),
        _ => Err(Error::from_reason(
            "registry username and password must be provided together",
        )),
    }
}

fn validate_registry_host(host: &str) -> napi::Result<()> {
    if host.trim().is_empty() {
        return Err(Error::from_reason("image registry host is required"));
    }
    if host.contains("://") || host.contains('/') {
        return Err(Error::from_reason(format!(
            "image registry host must be host[:port], not a URL: {host}"
        )));
    }
    Ok(())
}

fn parse_registry_transport(transport: &str) -> napi::Result<RegistryTransport> {
    match transport {
        "" | "https" => Ok(RegistryTransport::Https),
        "http" => Ok(RegistryTransport::Http),
        _ => Err(Error::from_reason(format!(
            "unsupported registry transport: {transport}"
        ))),
    }
}

/// Box creation options.
///
/// Specifies container image, resource limits, environment, volumes, and networking.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsBoxOptions {
    /// OCI image reference (e.g., "python:slim", "ghcr.io/owner/image:tag")
    pub image: Option<String>,

    /// Path to pre-prepared rootfs directory (alternative to image)
    pub rootfs_path: Option<String>,

    /// REST-managed checkpoint to create from (alternative to image). The box
    /// inherits the saved settings, so every other option must be left unset.
    pub checkpoint: Option<String>,

    /// CPU allocation (default 1, minimum 0.125). Fractional values require a Linux execution host
    pub cpus: Option<f64>,

    /// Memory limit in MiB (default: 512)
    pub memory_mib: Option<u32>,

    /// Disk size in GB for container rootfs (sparse, grows as needed)
    pub disk_size_gb: Option<f64>,

    /// Working directory inside container (default: /root)
    pub working_dir: Option<String>,

    /// Environment variables as array of {key, value} objects
    pub env: Option<Vec<JsEnvVar>>,

    /// Volume mounts as array of volume specs
    pub volumes: Option<Vec<JsVolumeSpec>>,

    /// Structured network configuration.
    pub network: Option<JsNetworkSpec>,

    /// Port mappings as array of port specs
    pub ports: Option<Vec<JsPortSpec>>,

    /// Automatically remove box when stopped (default: false).
    /// @deprecated Use autoDelete.
    pub auto_remove: Option<bool>,

    /// Idle time in seconds before AutoStop; 0 disables AutoStop.
    #[napi(js_name = "autoStop")]
    pub auto_stop: Option<u32>,

    /// Time in seconds after stop before AutoDelete; 0 disables AutoDelete.
    #[napi(js_name = "autoDelete")]
    pub auto_delete: Option<u32>,

    /// Whether the box automatically resumes when accessed after AutoStop.
    #[napi(js_name = "autoResume")]
    pub auto_resume: Option<bool>,

    /// Run box in detached mode (survives parent process exit, default: false)
    pub detach: Option<bool>,

    /// Override image ENTRYPOINT directive.
    ///
    /// When set, completely replaces the image's ENTRYPOINT.
    /// Use with `cmd` to build the full command:
    ///   Final execution = entrypoint + cmd
    pub entrypoint: Option<Vec<String>>,

    /// Override image CMD directive.
    ///
    /// The image ENTRYPOINT is preserved; these args replace the image's CMD.
    /// Final execution = image_entrypoint + cmd.
    pub cmd: Option<Vec<String>>,

    /// Username or UID (format: <name|uid>[:<group|gid>]).
    /// If None, uses the image's USER directive (defaults to root).
    pub user: Option<String>,

    /// Expert-only options introduced after the original flat API.
    pub advanced: Option<JsAdvancedBoxOptions>,

    /// Security isolation options for the box.
    pub security: Option<JsSecurityOptions>,

    /// Health check options for the box.
    #[napi(js_name = "healthCheck")]
    pub health_check: Option<JsHealthCheckOptions>,

    /// Secrets to inject into outbound HTTPS requests via MITM proxy.
    #[napi(ts_type = "Array<JsSecret | { secret: string }>")]
    pub secrets: Option<Vec<serde_json::Value>>,
}

/// Environment variable specification.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsEnvVar {
    pub key: String,
    pub value: String,
}

/// Volume mount specification.
///
/// Maps either a managed volume or a host directory to a guest path inside the
/// container. Exactly one origin may be set.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsVolumeSpec {
    /// Managed volume, by server-assigned id **or** by name — the server
    /// resolves either.
    pub managed_volume: Option<String>,

    /// Path on host machine for local host-path mounts.
    pub host_path: Option<String>,

    /// Path inside container
    pub guest_path: String,

    /// Mount as read-only (default: false)
    pub read_only: Option<bool>,

    /// Relative directory below a managed volume. Promotes the mount to the
    /// typed wire form so an older server cannot drop it silently.
    #[napi(js_name = "subPath")]
    pub sub_path: Option<String>,
}

/// The core mount selected by a JavaScript volume's origin and options.
#[derive(Debug)]
pub(crate) enum JsCoreMount {
    Volume(VolumeSpec),
    Mount(MountSpec),
}

impl JsVolumeSpec {
    pub(crate) fn into_core(self) -> Result<JsCoreMount, boxlite_shared::errors::BoxliteError> {
        if self.sub_path.is_some() {
            let Some(managed_volume) = self.managed_volume else {
                return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                    "volume subPath requires managedVolume".into(),
                ));
            };
            return Ok(JsCoreMount::Mount(MountSpec {
                read_only: self.read_only.unwrap_or(false),
                sub_path: self.sub_path,
                ..MountSpec::volume_mount(managed_volume, self.guest_path)
            }));
        }

        let spec = match (self.managed_volume, self.host_path) {
            (Some(_), Some(_)) => {
                return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                    "volume takes managedVolume or hostPath, not both".into(),
                ));
            }
            (Some(managed_volume), None) => {
                VolumeSpec::managed_volume(managed_volume, self.guest_path)
            }
            (None, Some(host_path)) => VolumeSpec::bind_mount(host_path, self.guest_path),
            (None, None) => {
                return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                    "volume requires managedVolume or hostPath".into(),
                ));
            }
        };

        Ok(JsCoreMount::Volume(VolumeSpec {
            read_only: self.read_only.unwrap_or(false),
            ..spec
        }))
    }
}

/// Re-express a plain volume entry under the typed mount contract, keeping its
/// origin, target, and read-only flag exactly as requested.
fn typed_mount_from_volume(spec: VolumeSpec) -> MountSpec {
    let mut mount = match spec.managed_volume {
        Some(managed_volume) => MountSpec::volume_mount(managed_volume, spec.guest_path.clone()),
        None => MountSpec::bind_mount(spec.host_path.clone(), spec.guest_path.clone()),
    };
    mount.read_only = spec.read_only;
    mount
}

/// Split the requested volume entries into the wire's two lists.
///
/// The wire rejects requests that fill both lists, so one typed mount entry
/// promotes every entry to the typed contract: managed volumes keep their id
/// or name as the mount source and host binds keep their path. A request with
/// no typed entry stays on the legacy `volumes` list unchanged.
fn split_js_volumes(
    entries: Vec<JsVolumeSpec>,
) -> Result<(Vec<VolumeSpec>, Vec<MountSpec>), boxlite_shared::errors::BoxliteError> {
    let converted = entries
        .into_iter()
        .map(JsVolumeSpec::into_core)
        .collect::<Result<Vec<_>, _>>()?;
    let typed = converted
        .iter()
        .any(|mount| matches!(mount, JsCoreMount::Mount(_)));
    let mut volumes = Vec::with_capacity(if typed { 0 } else { converted.len() });
    let mut mounts = Vec::new();
    for entry in converted {
        match entry {
            JsCoreMount::Mount(spec) => mounts.push(spec),
            JsCoreMount::Volume(spec) if typed => mounts.push(typed_mount_from_volume(spec)),
            JsCoreMount::Volume(spec) => volumes.push(spec),
        }
    }
    Ok((volumes, mounts))
}

/// Port mapping specification.
///
/// Maps a host port to a container port for network access.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsPortSpec {
    /// Port on host (None = auto-assign)
    #[napi(js_name = "hostPort")]
    pub host_port: Option<u16>,

    /// Port inside container
    #[napi(js_name = "guestPort")]
    pub guest_port: u16,

    /// Protocol ("tcp"; UDP is rejected)
    pub protocol: Option<String>,

    /// Bind IP address (default: 0.0.0.0)
    #[napi(js_name = "hostIp")]
    pub host_ip: Option<String>,
}

/// Secret injection configuration.
#[napi(object)]
#[derive(Clone, Debug, serde::Deserialize)]
pub struct JsSecret {
    /// Human-readable name for the secret.
    pub name: String,

    /// The real secret value. Never enters the guest.
    pub value: String,

    /// Hostnames where the secret should be injected.
    pub hosts: Option<Vec<String>>,

    /// Placeholder string visible to the guest.
    pub placeholder: Option<String>,
    /// Required, non-empty header-name to template map.
    // Route omitted headers through the same map validation as explicit null.
    #[serde(default)]
    #[napi(ts_type = "Record<string, string>")]
    pub headers: serde_json::Value,
}

pub(crate) fn inline_secret(entry: serde_json::Value) -> boxlite::BoxliteResult<Secret> {
    use boxlite::BoxliteError::InvalidArgument;
    if entry.get("secret").is_some() {
        return Err(InvalidArgument("create requires an inline secret".into()));
    }
    let secret: JsSecret = serde_json::from_value(entry)
        .map_err(|_| InvalidArgument("invalid inline secret".into()))?;
    // N-API's map conversion also accepts arrays as numeric header names.
    let headers = serde_json::from_value(secret.headers).map_err(|_| {
        InvalidArgument("Secret.headers must map header names to string templates".into())
    })?;
    Ok(Secret {
        placeholder: secret
            .placeholder
            .unwrap_or_else(|| format!("<BOXLITE_SECRET:{}>", secret.name)),
        name: secret.name,
        value: secret.value,
        hosts: secret.hosts.unwrap_or_default(),
        headers: Some(headers),
    })
}

/// Structured network configuration.
#[napi(object, object_from_js = false)]
#[derive(Clone, Debug)]
pub struct JsNetworkSpec {
    /// Outbound guest network policy.
    pub outbound: Option<JsOutboundNetworkSpec>,

    /// Inbound service access policy.
    pub inbound: Option<JsInboundNetworkSpec>,

    /// Legacy outbound mode, kept so pre-split callers keep working.
    ///
    /// @deprecated Use `outbound.mode`. Supplying this together with
    /// `outbound` is rejected rather than silently picking one.
    pub mode: Option<String>,

    /// Legacy outbound allowlist, kept so pre-split callers keep working.
    ///
    /// @deprecated Use `outbound.allowNet`.
    #[napi(js_name = "allowNet")]
    pub allow_net: Option<Vec<String>>,
}

impl ValidateNapiValue for JsNetworkSpec {}

impl FromNapiValue for JsNetworkSpec {
    unsafe fn from_napi_value(env: sys::napi_env, value: sys::napi_value) -> napi::Result<Self> {
        // SAFETY: N-API supplies the value and environment for this call.
        let object = network_object(unsafe { Unknown::from_napi_value(env, value)? })?;
        for key in Object::keys(&object)? {
            if matches!(key.as_str(), "denyNet" | "deny_net" | "allow_net") {
                return Err(Error::from_reason(
                    "Use network.outbound.allowNet and network.outbound.denyNet.",
                ));
            }
        }
        Ok(Self {
            outbound: object
                .get::<Option<JsOutboundNetworkSpec>>("outbound")?
                .flatten(),
            inbound: object
                .get::<Option<JsInboundNetworkSpec>>("inbound")?
                .flatten(),
            mode: object.get::<Option<String>>("mode")?.flatten(),
            allow_net: outbound_rules(&object, "allowNet")?,
        })
    }
}

fn outbound_rules(object: &Object<'_>, field: &str) -> napi::Result<Option<Vec<String>>> {
    object
        .get::<Vec<String>>(field)
        .map_err(|_| Error::from_reason(format!("{field} must be an array of strings")))
}

fn network_object(raw: Unknown<'_>) -> napi::Result<Object<'_>> {
    if raw.get_type()? != ValueType::Object || raw.is_array()? {
        return Err(Error::from_reason("network policy must be an object"));
    }
    // SAFETY: the input has been checked to be an object.
    unsafe { raw.cast() }
}

fn validate_policy_fields(
    object: &Object<'_>,
    direction: &str,
    allowed: &[&str],
) -> napi::Result<()> {
    for key in Object::keys(object)? {
        if !allowed.contains(&key.as_str()) {
            return Err(Error::from_reason(format!(
                "unknown {direction} policy field"
            )));
        }
    }
    Ok(())
}

#[napi(object, object_from_js = false)]
#[derive(Clone, Debug)]
pub struct JsOutboundNetworkSpec {
    /// Network mode: "enabled" or "disabled".
    pub mode: String,

    /// Outbound allowlist when network is enabled. Restricts both TCP and UDP.
    /// Hostname entries rely on TLS SNI / HTTP Host inspection, which only TCP
    /// carries, so a hostname-only list denies all UDP egress — add the IP or
    /// CIDR to keep UDP open. A host matched by a configured secret is
    /// additionally reachable on port 443 without an entry of its own, so this
    /// list is not the only egress gate. That connection is dialed by name,
    /// and under a non-empty list an answer in a private, loopback or CGNAT
    /// range is refused unless an IP or CIDR rule covers it.
    #[napi(js_name = "allowNet")]
    pub allow_net: Option<Vec<String>>,
    /// Outbound denials take precedence. An empty array requests a clear.
    #[napi(js_name = "denyNet")]
    pub deny_net: Option<Vec<String>>,
}

pub enum OutboundUpdate {
    Rules(JsOutboundNetworkSpec),
    Binding(Option<String>),
}

impl napi::bindgen_prelude::TypeName for OutboundUpdate {
    fn type_name() -> &'static str {
        "OutboundUpdate"
    }

    fn value_type() -> ValueType {
        ValueType::Object
    }
}

impl ValidateNapiValue for OutboundUpdate {}

impl FromNapiValue for OutboundUpdate {
    unsafe fn from_napi_value(env: sys::napi_env, value: sys::napi_value) -> napi::Result<Self> {
        let object = network_object(unsafe { Unknown::from_napi_value(env, value)? })?;
        if object.has_named_property("proxy")? {
            validate_policy_fields(&object, "binding", &["proxy"])?;
            return Ok(Self::Binding(
                match object.get_named_property::<Either<String, Null>>("proxy")? {
                    Either::A(name) => Some(name),
                    Either::B(_) => None,
                },
            ));
        }
        unsafe { JsOutboundNetworkSpec::from_napi_value(env, value) }.map(Self::Rules)
    }
}

impl ValidateNapiValue for JsOutboundNetworkSpec {}

impl FromNapiValue for JsOutboundNetworkSpec {
    unsafe fn from_napi_value(env: sys::napi_env, value: sys::napi_value) -> napi::Result<Self> {
        // SAFETY: N-API supplies the value and environment for this call.
        let object = network_object(unsafe { Unknown::from_napi_value(env, value)? })?;
        validate_policy_fields(&object, "outbound", &["mode", "allowNet", "denyNet"])?;
        Ok(Self {
            mode: object
                .get("mode")?
                .ok_or_else(|| Error::from_reason("outbound.mode is required"))?,
            allow_net: outbound_rules(&object, "allowNet")?,
            deny_net: outbound_rules(&object, "denyNet")?,
        })
    }
}

/// Inbound `mode="enabled"`
/// means exposed services follow each tunnel's access policy;
/// `mode="disabled"` means unreachable from outside. `allowNet` exists for
/// shape symmetry only — no layer enforces an inbound allowlist yet, so a
/// non-empty value is rejected.
#[napi(object, object_from_js = false)]
#[derive(Clone, Debug)]
pub struct JsInboundNetworkSpec {
    /// Inbound mode: "enabled" or "disabled".
    pub mode: String,

    /// Not supported yet: a non-empty value is rejected. Exists for shape
    /// symmetry with the outbound spec; inbound access follows `mode` alone.
    #[napi(js_name = "allowNet")]
    pub allow_net: Option<Vec<String>>,
}

impl ValidateNapiValue for JsInboundNetworkSpec {}

impl FromNapiValue for JsInboundNetworkSpec {
    unsafe fn from_napi_value(env: sys::napi_env, value: sys::napi_value) -> napi::Result<Self> {
        // SAFETY: N-API supplies the value and environment for this call.
        let object = network_object(unsafe { Unknown::from_napi_value(env, value)? })?;
        validate_policy_fields(&object, "inbound", &["mode", "allowNet"])?;
        Ok(Self {
            mode: object
                .get("mode")?
                .ok_or_else(|| Error::from_reason("inbound.mode is required"))?,
            allow_net: object.get::<Option<Vec<String>>>("allowNet")?.flatten(),
        })
    }
}

impl From<JsPortSpec> for PortSpec {
    fn from(p: JsPortSpec) -> Self {
        let protocol = match p.protocol.as_deref() {
            Some("udp") => PortProtocol::Udp,
            _ => PortProtocol::Tcp,
        };

        PortSpec {
            host_port: p.host_port,
            guest_port: p.guest_port,
            protocol,
            host_ip: p.host_ip,
        }
    }
}

impl From<PortSpec> for JsPortSpec {
    fn from(port: PortSpec) -> Self {
        let protocol = match port.protocol {
            PortProtocol::Tcp => "tcp",
            PortProtocol::Udp => "udp",
        };

        Self {
            host_port: port.host_port,
            guest_port: port.guest_port,
            protocol: Some(protocol.to_string()),
            host_ip: port.host_ip,
        }
    }
}

/// Both directions of the JS-facing network spec, converted into the two
/// independent `BoxOptions` fields.
impl TryFrom<JsNetworkSpec> for (NetworkSpec, NetworkSpec) {
    type Error = boxlite_shared::errors::BoxliteError;

    fn try_from(js_spec: JsNetworkSpec) -> Result<Self, Self::Error> {
        let JsNetworkSpec {
            outbound,
            inbound,
            mode,
            allow_net,
        } = js_spec;

        // Legacy flat shape (`{ mode, allowNet }`) maps onto the outbound
        // direction, which is what it configured before the split. Mixing the
        // two shapes is a caller error, not something to resolve silently.
        let outbound = match (outbound, mode, allow_net) {
            (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                return Err(Self::Error::InvalidArgument(
                    "network cannot mix outbound with legacy mode/allowNet".to_string(),
                ));
            }
            (Some(outbound), None, None) => Some(outbound),
            (None, None, None) => None,
            (None, mode, allow_net) => Some(JsOutboundNetworkSpec {
                deny_net: None,
                mode: mode.unwrap_or_else(|| "enabled".to_string()),
                allow_net,
            }),
        };

        let outbound = match outbound {
            Some(outbound) => NetworkSpec::try_from(OutboundNetworkConfig {
                deny_net: None,
                mode: outbound.mode.parse::<NetworkMode>()?,
                allow_net: outbound.allow_net.unwrap_or_default(),
            })?,
            None => NetworkSpec::default(),
        };
        let inbound = match inbound {
            Some(inbound) => NetworkSpec::try_from(InboundNetworkConfig {
                mode: inbound.mode.parse::<NetworkMode>()?,
                allow_net: inbound.allow_net.unwrap_or_default(),
            })?,
            None => NetworkSpec::disabled(),
        };
        Ok((outbound, inbound))
    }
}

impl TryFrom<JsBoxOptions> for CreateBoxOptions {
    type Error = boxlite_shared::errors::BoxliteError;

    /// Reject supplied checkpoint settings before conversion erases defaults.
    #[allow(deprecated)]
    fn try_from(mut js_opts: JsBoxOptions) -> Result<Self, Self::Error> {
        if js_opts.checkpoint.is_some()
            && (js_opts.cpus.is_some()
                || js_opts.memory_mib.is_some()
                || js_opts.disk_size_gb.is_some()
                || js_opts.working_dir.is_some()
                || js_opts.env.is_some()
                || js_opts.volumes.is_some()
                || js_opts.network.is_some()
                || js_opts.ports.is_some()
                || js_opts.auto_remove.is_some()
                || js_opts.auto_stop.is_some()
                || js_opts.auto_delete.is_some()
                || js_opts.auto_resume.is_some()
                || js_opts.detach.is_some()
                || js_opts.entrypoint.is_some()
                || js_opts.cmd.is_some()
                || js_opts.user.is_some()
                || js_opts.advanced.is_some()
                || js_opts.security.is_some()
                || js_opts.health_check.is_some()
                || js_opts.secrets.is_some())
        {
            return Err(Self::Error::InvalidArgument(
                "a box created from a checkpoint inherits its saved settings; leave every other option unset".into(),
            ));
        }
        if let Some(cpus) = js_opts.cpus {
            boxlite::runtime::cpu_count::CpuCount::new(cpus)?;
        }
        // This SDK keeps boxes on stop unless asked otherwise. A checkpoint box
        // inherits its saved settings instead, so an unset value must stay at
        // the core default: only a caller-set option counts as an override.
        let auto_remove = js_opts
            .auto_remove
            .unwrap_or_else(|| js_opts.checkpoint.is_some() && BoxOptions::default().auto_remove);
        let auto_delete = js_opts.auto_delete;
        // Convert volumes
        let (volumes, mounts) = split_js_volumes(js_opts.volumes.unwrap_or_default())?;

        // NetworkSpec holds only the mode and grants. BoxOptions stores denials separately.
        let deny_net = js_opts
            .network
            .as_mut()
            .and_then(|network| network.outbound.as_mut()?.deny_net.take());
        let (network, inbound_network) = match js_opts.network {
            Some(spec) => <(NetworkSpec, NetworkSpec)>::try_from(spec)?,
            None => (NetworkSpec::default(), NetworkSpec::disabled()),
        };

        // Convert ports
        let ports = js_opts
            .ports
            .unwrap_or_default()
            .into_iter()
            .map(PortSpec::from)
            .collect();

        // Convert image/rootfs_path/checkpoint to RootfsSpec
        let rootfs = match (&js_opts.checkpoint, &js_opts.rootfs_path) {
            (Some(_), _) if js_opts.image.is_some() || js_opts.rootfs_path.is_some() => {
                return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                    "checkpoint cannot be combined with image or rootfsPath".into(),
                ));
            }
            (Some(checkpoint), _) => RootfsSpec::Checkpoint(checkpoint.clone()),
            (None, Some(path)) if !path.is_empty() => RootfsSpec::RootfsPath(path.clone()),
            _ => {
                let image = js_opts
                    .image
                    .clone()
                    .unwrap_or_else(|| images::DEFAULT.to_string());
                RootfsSpec::Image(image)
            }
        };

        // Convert environment variables
        let env = js_opts
            .env
            .unwrap_or_default()
            .into_iter()
            .map(|e| (e.key, e.value))
            .collect();

        let security = js_opts
            .security
            .map(SecurityOptions::from)
            .unwrap_or_default();

        let health_check = js_opts.health_check.map(HealthCheckOptions::from);
        let privileged = js_opts
            .advanced
            .as_ref()
            .and_then(|a| a.privileged)
            .unwrap_or(false);
        let vmm = js_opts
            .advanced
            .as_ref()
            .and_then(|a| a.vmm.as_deref())
            .map(boxlite::VmmKind::parse_selectable)
            .transpose()?;
        let capabilities: Option<ContainerCapabilities> = js_opts
            .advanced
            .and_then(|advanced| advanced.capabilities)
            .map(Into::into);
        let mut secrets = boxlite::runtime::options::SecretBindings::default();
        for entry in js_opts.secrets.unwrap_or_default() {
            if let Some(name) = entry.get("secret") {
                if let Some(name) = name.as_str()
                    && entry.as_object().is_some_and(|o| o.len() == 1)
                {
                    secrets.push_reference(name);
                    continue;
                }
                return Err(Self::Error::InvalidArgument(
                    "a named secret takes only a string secret key".into(),
                ));
            }
            secrets.push(inline_secret(entry)?);
        }

        let mut advanced = AdvancedBoxOptions::default();
        advanced.set_privileged(privileged);
        advanced.set_capabilities(capabilities)?;
        advanced.vmm = vmm;
        advanced.security = security;
        advanced.health_check = health_check;

        Ok(CreateBoxOptions {
            cpus: js_opts.cpus,
            max_cpus: None,
            memory_mib: js_opts.memory_mib,
            disk_size_gb: js_opts.disk_size_gb.map(|v| v as u64),
            working_dir: js_opts.working_dir,
            env,
            rootfs,
            volumes,
            mounts,
            network,
            deny_net,
            inbound_network,
            ports,
            auto_remove,
            advanced,
            auto_stop: js_opts.auto_stop,
            auto_delete,
            auto_resume: js_opts.auto_resume,
            detach: js_opts.detach.unwrap_or(false),
            entrypoint: js_opts.entrypoint,
            cmd: js_opts.cmd,
            user: js_opts.user,
            // Not surfaced on JsBoxOptions yet: a TTY is only useful to a
            // client that attaches to the main command, which this SDK cannot
            // do until it grows `attach()` (see sdk-run-semantics-api.md).
            // Python does surface it, because the reference server builds
            // BoxOptions through PyBoxOptions and the REST wire schema carries
            // `tty`; Node has no such caller yet.
            tty: false,
            secrets,
        })
    }
}

/// A bearer token plus its expiry. Mirrors the Rust `AccessToken`.
/// `expiresAt` is epoch seconds, or `null` for non-expiring tokens
/// (e.g. API keys).
#[napi(object)]
#[derive(Clone)]
pub struct JsAccessToken {
    pub token: String,
    #[napi(js_name = "expiresAt")]
    pub expires_at: Option<f64>,
}

/// Long-lived opaque API key credential.
///
/// Concrete implementation of the `Credential` interface (see
/// `lib/credential.ts`). Pass an instance to `Boxlite.rest(url, credential)`.
#[napi]
#[derive(Clone)]
pub struct ApiKeyCredential {
    key: String,
}

#[napi]
impl ApiKeyCredential {
    #[napi(constructor)]
    pub fn new(key: String) -> Self {
        Self { key }
    }

    /// Build from `BOXLITE_API_KEY`. Returns `null` when unset/empty.
    #[napi]
    pub fn from_env() -> Option<ApiKeyCredential> {
        std::env::var("BOXLITE_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
            .map(|key| Self { key })
    }

    /// Return the bearer token. API keys never expire (`expiresAt` is
    /// `null`); the SDK core fetches once and caches.
    #[napi]
    pub fn get_token(&self) -> JsAccessToken {
        JsAccessToken {
            token: self.key.clone(),
            expires_at: None,
        }
    }
}

impl ApiKeyCredential {
    /// Crate-internal accessor for the conversion in `runtime::rest`.
    pub(crate) fn core_key(&self) -> &str {
        &self.key
    }
}

/// Options for connecting to a remote BoxLite REST server.
///
/// The positional→bag adaptation lives here (not in JS): JS constructs
/// this class, the native `rest` factory consumes it via the `From`
/// conversion below. Twin of Python's `PyBoxliteRestOptions`
/// (`sdks/python/src/options.rs`).
#[napi]
pub struct JsBoxliteRestOptions {
    url: String,
    credential: Option<ApiKeyCredential>,
    /// Routing-slot value substituted into the `{prefix}` URL
    /// segment. `None` or empty → URL skips the segment — the
    /// single-tenant deployment shape. Opaque to the client,
    /// deployment decides what it means.
    path_prefix: Option<String>,
}

#[napi]
impl JsBoxliteRestOptions {
    #[napi(constructor)]
    pub fn new(
        url: String,
        credential: Option<&ApiKeyCredential>,
        path_prefix: Option<String>,
    ) -> Self {
        Self {
            url,
            credential: credential.cloned(),
            path_prefix,
        }
    }
}

/// Conversion to the core options, consumed by `JsBoxlite::rest`.
/// Borrowed source because napi passes class arguments by reference.
/// Twin of Python's `impl From<PyBoxliteRestOptions> for BoxliteRestOptions`.
impl From<&JsBoxliteRestOptions> for boxlite::BoxliteRestOptions {
    fn from(js: &JsBoxliteRestOptions) -> Self {
        let mut opts = boxlite::BoxliteRestOptions::new(js.url.clone());
        if let Some(cred) = &js.credential {
            opts = opts.with_api_key(cred.core_key().to_string());
        }
        if let Some(path_prefix) = &js.path_prefix {
            opts = opts.with_path_prefix(path_prefix.clone());
        }
        opts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxlite::runtime::options::NetworkSpec;

    fn js_registry(host: &str) -> JsImageRegistry {
        JsImageRegistry {
            host: host.into(),
            transport: None,
            skip_verify: None,
            search: None,
            auth: None,
        }
    }

    fn test_registry_password() -> String {
        String::from_utf8(vec![115, 101, 99, 114, 101, 116]).unwrap()
    }

    fn test_bearer_token() -> String {
        String::from_utf8(vec![111, 112, 97, 113, 117, 101]).unwrap()
    }

    #[test]
    fn js_options_into_core_maps_image_registries() {
        let password = test_registry_password();
        let token = test_bearer_token();
        let opts = js_options_into_core(JsOptions {
            home_dir: Some("/tmp/boxlite-node".into()),
            image_registries: Some(vec![
                JsImageRegistry {
                    host: "ghcr.io".into(),
                    search: Some(true),
                    ..js_registry("ghcr.io")
                },
                JsImageRegistry {
                    host: "registry.local:5000".into(),
                    transport: Some("http".into()),
                    skip_verify: Some(true),
                    search: Some(true),
                    auth: Some(JsImageRegistryAuth {
                        username: Some("alice".into()),
                        password: Some(password.clone()),
                        bearer_token: None,
                    }),
                },
                JsImageRegistry {
                    host: "registry.example.com".into(),
                    auth: Some(JsImageRegistryAuth {
                        username: None,
                        password: None,
                        bearer_token: Some(token.clone()),
                    }),
                    ..js_registry("registry.example.com")
                },
            ]),
        })
        .unwrap();

        assert_eq!(opts.home_dir, PathBuf::from("/tmp/boxlite-node"));
        assert_eq!(
            opts.image_registries,
            vec![
                ImageRegistry::https("ghcr.io").with_search(true),
                ImageRegistry::http("registry.local:5000")
                    .with_skip_verify(true)
                    .with_search(true)
                    .with_basic_auth("alice", password),
                ImageRegistry::https("registry.example.com").with_bearer_auth(token),
            ]
        );
    }

    #[test]
    fn js_image_registry_rejects_invalid_config() {
        let cases = [
            JsImageRegistry {
                host: " ".into(),
                ..js_registry(" ")
            },
            JsImageRegistry {
                host: "https://registry.local".into(),
                ..js_registry("https://registry.local")
            },
            JsImageRegistry {
                host: "registry.local/ns".into(),
                ..js_registry("registry.local/ns")
            },
            JsImageRegistry {
                host: "registry.local".into(),
                transport: Some("ftp".into()),
                ..js_registry("registry.local")
            },
            JsImageRegistry {
                host: "registry.local".into(),
                auth: Some(JsImageRegistryAuth {
                    username: Some("alice".into()),
                    password: None,
                    bearer_token: None,
                }),
                ..js_registry("registry.local")
            },
        ];

        for registry in cases {
            assert!(js_image_registry_into_core(registry).is_err());
        }
    }

    /// A managed volume is taken verbatim — by id or by name, no scheme, no
    /// rewriting. Whatever the caller wrote is what the server resolves.
    #[test]
    fn js_managed_volume_is_taken_verbatim() {
        for reference in ["vol_01K2EXAMPLE", "my-data"] {
            let JsCoreMount::Volume(volume) = JsVolumeSpec {
                managed_volume: Some(reference.into()),
                host_path: None,
                guest_path: "/data".into(),
                read_only: None,
                sub_path: None,
            }
            .into_core()
            .unwrap() else {
                panic!("a managed volume without subPath stays a legacy volume");
            };

            assert_eq!(volume.managed_volume.as_deref(), Some(reference));
            assert_eq!(volume.host_path, "");
            assert_eq!(volume.guest_path, "/data");
            assert!(!volume.read_only);
        }
    }

    #[test]
    fn js_managed_subpath_promotes_to_typed_mount() {
        let mut options = empty_js_box_options();
        options.volumes = Some(vec![JsVolumeSpec {
            managed_volume: Some("workspace".into()),
            host_path: None,
            guest_path: "/workspace".into(),
            read_only: Some(true),
            sub_path: Some("team/backend".into()),
        }]);

        let core = BoxOptions::try_from(CreateBoxOptions::try_from(options).unwrap())
            .expect("typed mount converts");
        core.mounts[0].validate().expect("typed mount is valid");
        assert!(core.volumes.is_empty());
        assert_eq!(
            serde_json::to_value(&core.mounts).unwrap(),
            serde_json::json!([{
                "type": "volume",
                "source": "workspace",
                "target": "/workspace",
                "read_only": true,
                "sub_path": "team/backend"
            }])
        );
    }

    #[test]
    fn js_empty_subpath_fails_closed() {
        let mut options = empty_js_box_options();
        options.volumes = Some(vec![JsVolumeSpec {
            managed_volume: Some("workspace".into()),
            host_path: None,
            guest_path: "/workspace".into(),
            read_only: None,
            sub_path: Some(String::new()),
        }]);

        let core = BoxOptions::try_from(CreateBoxOptions::try_from(options).unwrap())
            .expect("the binding preserves the boundary value");
        let error = core.mounts[0]
            .validate()
            .expect_err("an empty subPath is invalid");
        assert!(error.to_string().contains("empty sub_path"), "{error}");
    }

    #[test]
    fn js_subpath_requires_a_managed_volume() {
        let error = JsVolumeSpec {
            managed_volume: None,
            host_path: Some("/tmp/data".into()),
            guest_path: "/data".into(),
            read_only: None,
            sub_path: Some("team/backend".into()),
        }
        .into_core()
        .unwrap_err();

        assert!(
            error.to_string().contains("subPath requires managedVolume"),
            "{error}"
        );
    }

    fn empty_js_box_options() -> JsBoxOptions {
        JsBoxOptions {
            image: None,
            rootfs_path: None,
            checkpoint: None,
            cpus: None,
            memory_mib: None,
            disk_size_gb: None,
            working_dir: None,
            env: None,
            volumes: None,
            network: None,
            ports: None,
            auto_remove: None,
            auto_stop: None,
            auto_delete: None,
            auto_resume: None,
            detach: None,
            entrypoint: None,
            cmd: None,
            user: None,
            advanced: None,
            security: None,
            health_check: None,
            secrets: None,
        }
    }

    #[test]
    fn auto_stop_preserves_omission_and_explicit_seconds() {
        for seconds in [None, Some(0), Some(900)] {
            let mut options = empty_js_box_options();
            options.auto_stop = seconds;
            let core = CreateBoxOptions::try_from(options).unwrap();
            assert_eq!(core.auto_stop, seconds);
        }
    }

    #[test]
    fn js_volume_requires_exactly_one_origin() {
        let error = JsVolumeSpec {
            managed_volume: Some("my-data".into()),
            host_path: Some("/tmp/data".into()),
            guest_path: "/data".into(),
            read_only: None,
            sub_path: None,
        }
        .into_core()
        .unwrap_err();

        assert!(error.to_string().contains("not both"), "{error}");

        let error = JsVolumeSpec {
            managed_volume: None,
            host_path: None,
            guest_path: "/data".into(),
            read_only: None,
            sub_path: None,
        }
        .into_core()
        .unwrap_err();

        assert!(
            error.to_string().contains("managedVolume or hostPath"),
            "{error}"
        );
    }

    #[test]
    fn api_key_credential_get_token() {
        let cred = ApiKeyCredential::new("opaque-key".into());
        let tok = cred.get_token();
        assert_eq!(tok.token, "opaque-key");
        // API keys never expire.
        assert!(tok.expires_at.is_none());
        assert_eq!(cred.core_key(), "opaque-key");
    }

    #[test]
    fn api_key_credential_from_env() {
        // SAFETY: single-threaded test; no other test reads this var.
        unsafe { std::env::set_var("BOXLITE_API_KEY", "env-key") };
        let cred = ApiKeyCredential::from_env().expect("from_env");
        assert_eq!(cred.get_token().token, "env-key");
        unsafe { std::env::remove_var("BOXLITE_API_KEY") };
        assert!(ApiKeyCredential::from_env().is_none());
    }

    #[test]
    fn rest_options_convert_to_core_fields() {
        let cred = ApiKeyCredential::new("opaque-key".into());
        let with_auth = boxlite::BoxliteRestOptions::from(&JsBoxliteRestOptions::new(
            "https://api.example.com".into(),
            Some(&cred),
            Some("acme".into()),
        ));
        assert_eq!(with_auth.url, "https://api.example.com");
        assert_eq!(with_auth.path_prefix.as_deref(), Some("acme"));
        assert!(with_auth.credential.is_some());

        let unauthenticated = boxlite::BoxliteRestOptions::from(&JsBoxliteRestOptions::new(
            "http://localhost:8100".into(),
            None,
            None,
        ));
        assert_eq!(unauthenticated.url, "http://localhost:8100");
        assert!(unauthenticated.path_prefix.is_none());
        assert!(unauthenticated.credential.is_none());
    }

    #[test]
    #[allow(deprecated)]
    fn box_options_from_js_allow_net() {
        let js = JsBoxOptions {
            image: Some("alpine:latest".into()),
            rootfs_path: None,
            checkpoint: None,
            cpus: None,
            memory_mib: None,
            disk_size_gb: None,
            working_dir: None,
            env: None,
            volumes: None,
            network: Some(JsNetworkSpec {
                outbound: Some(JsOutboundNetworkSpec {
                    deny_net: None,
                    mode: "enabled".into(),
                    allow_net: Some(vec!["example.com".into(), "*.openai.com".into()]),
                }),
                inbound: Some(JsInboundNetworkSpec {
                    mode: "enabled".into(),
                    allow_net: None,
                }),
                mode: None,
                allow_net: None,
            }),
            ports: None,
            auto_remove: None,
            auto_stop: None,
            auto_delete: None,
            auto_resume: None,
            detach: None,
            entrypoint: None,
            cmd: None,
            user: None,
            advanced: None,
            security: None,
            health_check: None,
            secrets: None,
        };

        for cores in [0.125, 0.126, 1.5, 2.0] {
            let mut options = js.clone();
            options.cpus = Some(cores);
            assert_eq!(
                CreateBoxOptions::try_from(options).unwrap().cpus,
                Some(cores)
            );
        }
        for cores in [0.0, -0.5, 0.124, 0.1255, f64::NAN, f64::INFINITY] {
            let mut options = js.clone();
            options.cpus = Some(cores);
            assert!(CreateBoxOptions::try_from(options).is_err(), "{cores}");
        }

        let mut both = js.clone();
        both.auto_remove = Some(false);
        both.auto_delete = Some(60);
        let both = CreateBoxOptions::try_from(both).unwrap();
        assert!(!both.auto_remove);
        assert_eq!(both.auto_delete, Some(60));

        let mut with_capabilities = js.clone();
        with_capabilities.advanced = Some(JsAdvancedBoxOptions {
            privileged: None,
            capabilities: Some(JsContainerCapabilities {
                add: Some(vec!["NET_ADMIN".into(), "SYS_PTRACE".into()]),
                drop: Some(vec!["MKNOD".into(), "NET_RAW".into()]),
            }),
            vmm: None,
        });
        let with_capabilities = CreateBoxOptions::try_from(with_capabilities).unwrap();
        let capabilities = with_capabilities
            .advanced
            .capabilities()
            .expect("capabilities set");
        assert_eq!(capabilities.add, ["NET_ADMIN", "SYS_PTRACE"]);
        assert_eq!(capabilities.drop, ["MKNOD", "NET_RAW"]);

        let mut privileged = js.clone();
        privileged.advanced = Some(JsAdvancedBoxOptions {
            privileged: Some(true),
            capabilities: None,
            vmm: None,
        });
        let privileged = CreateBoxOptions::try_from(privileged).unwrap();
        assert!(privileged.advanced.privileged);
        assert_eq!(privileged.advanced.security, SecurityOptions::default());
        assert!(privileged.advanced.capabilities().is_none());
        assert_eq!(privileged.advanced.vmm, None);

        for (raw, expected) in [
            ("libkrun", boxlite::VmmKind::Libkrun),
            ("native", boxlite::VmmKind::Native),
        ] {
            let mut with_vmm = js.clone();
            with_vmm.advanced = Some(JsAdvancedBoxOptions {
                privileged: None,
                capabilities: None,
                vmm: Some(raw.into()),
            });
            let converted = CreateBoxOptions::try_from(with_vmm).unwrap();
            assert_eq!(converted.advanced.vmm, Some(expected));
        }

        for invalid in ["", "firecracker", "NATIVE", "Libkrun", "bogus"] {
            let mut with_invalid_vmm = js.clone();
            with_invalid_vmm.advanced = Some(JsAdvancedBoxOptions {
                privileged: None,
                capabilities: None,
                vmm: Some(invalid.into()),
            });
            let err = CreateBoxOptions::try_from(with_invalid_vmm)
                .expect_err("invalid vmm must fail conversion");
            assert!(
                matches!(err, boxlite::BoxliteError::InvalidArgument(_)),
                "expected InvalidArgument for {invalid:?}, got {err:?}"
            );
        }

        let opts = CreateBoxOptions::try_from(js).unwrap();
        assert!(!opts.auto_remove);
        assert_eq!(opts.auto_delete, None);
        assert!(opts.advanced.capabilities().is_none());
        assert!(matches!(
            opts.inbound_network,
            NetworkSpec::Enabled { ref allow_net } if allow_net.is_empty()
        ));
        match opts.network {
            NetworkSpec::Enabled { allow_net } => {
                assert_eq!(allow_net, vec!["example.com", "*.openai.com"]);
            }
            NetworkSpec::Disabled => panic!("network should be enabled"),
        }
    }

    fn js_options_with_secrets(secrets: Vec<serde_json::Value>) -> JsBoxOptions {
        JsBoxOptions {
            image: Some("python:slim".into()),
            rootfs_path: None,
            checkpoint: None,
            cpus: None,
            memory_mib: None,
            disk_size_gb: None,
            working_dir: None,
            env: None,
            volumes: None,
            network: None,
            ports: None,
            auto_remove: None,
            auto_stop: None,
            auto_delete: None,
            auto_resume: None,
            detach: None,
            entrypoint: None,
            cmd: None,
            user: None,
            advanced: None,
            security: None,
            health_check: None,
            secrets: Some(secrets),
        }
    }

    #[test]
    fn secret_headers_binding_preserves_templates() {
        let js = js_options_with_secrets(vec![serde_json::json!({
            "name": "openai", "value":"sk-test","hosts":["api.openai.com"],
            "headers":{"Authorization":"Bot {value}","X-Key":"{value}"}
        })]);
        let options = BoxOptions::try_from(CreateBoxOptions::try_from(js).unwrap()).unwrap();
        let [secret] = options.secrets.as_slice() else {
            panic!("expected one inline secret")
        };
        assert_eq!(secret.name, "openai");
        assert_eq!(secret.hosts, vec!["api.openai.com"]);
        assert_eq!(secret.placeholder, "<BOXLITE_SECRET:openai>");
        let wire = serde_json::to_value(secret).unwrap();
        assert_eq!(wire["headers"]["Authorization"], "Bot {value}");
        assert_eq!(wire["headers"]["X-Key"], "{value}");
    }

    #[test]
    fn secret_binding_accepts_a_name_without_inline_fields() {
        let js = js_options_with_secrets(vec![serde_json::json!({"secret": "shared"})]);
        let entries = CreateBoxOptions::try_from(js).unwrap().secrets;
        assert_eq!(
            serde_json::to_value(entries).unwrap(),
            serde_json::json!([{"secret": "shared"}])
        );
    }

    #[test]
    fn secret_binding_rejects_ambiguous_and_malformed_entries() {
        for (entry, expected) in [
            (
                serde_json::json!({"secret": 42}),
                "a named secret takes only a string secret key",
            ),
            (
                serde_json::json!({"secret": "shared", "value": "override"}),
                "a named secret takes only a string secret key",
            ),
            (
                serde_json::json!({"name": "inline"}),
                "invalid inline secret",
            ),
        ] {
            let result = CreateBoxOptions::try_from(js_options_with_secrets(vec![entry]));
            assert!(
                matches!(result, Err(boxlite::BoxliteError::InvalidArgument(message)) if message == expected)
            );
        }
    }

    #[test]
    fn disabled_network_rejects_allow_net() {
        let err = <(NetworkSpec, NetworkSpec)>::try_from(JsNetworkSpec {
            outbound: Some(JsOutboundNetworkSpec {
                deny_net: None,
                mode: "disabled".into(),
                allow_net: Some(vec!["example.com".into()]),
            }),
            inbound: None,
            mode: None,
            allow_net: None,
        })
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("network.outbound.mode=\"disabled\"")
        );
    }

    #[test]
    fn nested_network_spec_converts() {
        let (outbound, inbound) = <(NetworkSpec, NetworkSpec)>::try_from(JsNetworkSpec {
            outbound: None,
            inbound: Some(JsInboundNetworkSpec {
                mode: "disabled".into(),
                allow_net: None,
            }),
            mode: None,
            allow_net: None,
        })
        .unwrap();

        assert!(matches!(inbound, NetworkSpec::Disabled));
        assert!(matches!(outbound, NetworkSpec::Enabled { .. }));
    }

    /// The pre-split shape configured the outbound direction; it must keep
    /// doing exactly that, and leave inbound at its default (disabled).
    #[test]
    fn legacy_flat_network_spec_converts_to_outbound() {
        let (outbound, inbound) = <(NetworkSpec, NetworkSpec)>::try_from(JsNetworkSpec {
            outbound: None,
            inbound: None,
            mode: Some("disabled".into()),
            allow_net: None,
        })
        .unwrap();

        assert!(matches!(outbound, NetworkSpec::Disabled));
        assert!(matches!(inbound, NetworkSpec::Disabled));
    }

    #[test]
    fn legacy_flat_network_spec_rejects_mixing_with_outbound() {
        let err = <(NetworkSpec, NetworkSpec)>::try_from(JsNetworkSpec {
            outbound: Some(JsOutboundNetworkSpec {
                deny_net: None,
                mode: "enabled".into(),
                allow_net: None,
            }),
            inbound: None,
            mode: Some("disabled".into()),
            allow_net: None,
        })
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("cannot mix outbound with legacy mode/allowNet")
        );
    }

    fn js_volume(
        managed_volume: Option<&str>,
        host_path: Option<&str>,
        guest_path: &str,
        read_only: Option<bool>,
        sub_path: Option<&str>,
    ) -> JsVolumeSpec {
        JsVolumeSpec {
            managed_volume: managed_volume.map(str::to_string),
            host_path: host_path.map(str::to_string),
            guest_path: guest_path.to_string(),
            read_only,
            sub_path: sub_path.map(str::to_string),
        }
    }

    /// The documented mixed request — a whole managed volume next to a
    /// `subPath` one — must land entirely in the typed contract: the wire
    /// rejects requests that fill both lists, so the split encoding could
    /// never reach the server.
    #[test]
    fn mixed_managed_volumes_all_reach_the_typed_contract() {
        let (volumes, mounts) = split_js_volumes(vec![
            js_volume(Some("my-data"), None, "/data", None, None),
            js_volume(
                Some("vol_01K2EXAMPLE"),
                None,
                "/workspace",
                Some(true),
                Some("team/backend"),
            ),
        ])
        .expect("mixed managed volumes should convert");

        assert!(volumes.is_empty(), "volumes = {volumes:?}");
        assert_eq!(mounts.len(), 2, "mounts = {mounts:?}");
        assert_eq!(mounts[0].source.as_deref(), Some("my-data"));
        assert_eq!(mounts[0].target, "/data");
        assert!(!mounts[0].read_only);
        assert_eq!(mounts[0].sub_path, None);
        assert_eq!(mounts[1].source.as_deref(), Some("vol_01K2EXAMPLE"));
        assert_eq!(mounts[1].target, "/workspace");
        assert!(mounts[1].read_only);
        assert_eq!(mounts[1].sub_path.as_deref(), Some("team/backend"));
    }

    /// A host bind in a typed request keeps its path as a bind mount source:
    /// the bind type is the typed contract's spelling for host paths.
    #[test]
    fn host_bind_in_a_typed_request_stays_a_bind() {
        let (volumes, mounts) = split_js_volumes(vec![
            js_volume(Some("workspace"), None, "/workspace", None, Some("nested")),
            js_volume(None, Some("/host/config"), "/etc/app/config", None, None),
        ])
        .expect("host bind next to a typed mount should convert");

        assert!(volumes.is_empty(), "volumes = {volumes:?}");
        assert_eq!(mounts.len(), 2, "mounts = {mounts:?}");
        assert_eq!(mounts[0].source.as_deref(), Some("workspace"));
        assert_eq!(mounts[0].sub_path.as_deref(), Some("nested"));
        assert_eq!(mounts[1].source.as_deref(), Some("/host/config"));
        assert_eq!(mounts[1].target, "/etc/app/config");
        assert_eq!(mounts[1].sub_path, None);
    }

    /// Without a typed entry the legacy `volumes` list stays untouched — the
    /// promotion must not rewrite requests that never needed it.
    #[test]
    fn request_without_typed_entries_stays_on_volumes() {
        let (volumes, mounts) = split_js_volumes(vec![
            js_volume(Some("my-data"), None, "/data", None, None),
            js_volume(
                None,
                Some("/host/config"),
                "/etc/app/config",
                Some(true),
                None,
            ),
        ])
        .expect("legacy volumes should convert");

        assert!(mounts.is_empty(), "mounts = {mounts:?}");
        assert_eq!(volumes.len(), 2, "volumes = {volumes:?}");
        assert_eq!(volumes[0].managed_volume.as_deref(), Some("my-data"));
        assert_eq!(volumes[1].host_path, "/host/config");
        assert!(volumes[1].read_only);
    }
}
