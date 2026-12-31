//! Wire types (request/response JSON) for the REST API.

use std::collections::HashMap;

use boxlite::{NetworkInfo, NetworkMode};
use serde::{Deserialize, Serialize};

// ============================================================================
// Box Types
// ============================================================================

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateBoxRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub rootfs_path: Option<String>,
    #[serde(default)]
    pub cpus: Option<f64>,
    #[serde(default)]
    pub memory_mib: Option<u32>,
    #[serde(default)]
    pub disk_size_gb: Option<u64>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub user: Option<String>,
    /// Run the box's main command on a terminal (docker `run -t`). Belongs on
    /// *create* because the main command is the container's init: whether it
    /// gets a PTY is fixed when the container is built, and no later attach can
    /// add one.
    #[serde(default)]
    pub tty: Option<bool>,
    /// Expert-only container options.
    #[serde(default)]
    pub advanced: CreateBoxAdvancedOptions,
    #[serde(default)]
    pub network: Option<NetworkSpec>,
    #[serde(default)]
    pub auto_stop: Option<u32>,
    #[serde(default)]
    pub auto_delete: Option<u32>,
    #[serde(default)]
    pub auto_resume: Option<bool>,
    #[serde(default)]
    pub detach: Option<bool>,
    /// Secrets injected into outbound HTTPS request headers. Placeholder
    /// defaults to `<BOXLITE_SECRET:{name}>` when omitted — applied in
    /// `build_box_options`, matching the Go SDK's own default.
    #[serde(default)]
    pub secrets: Option<Vec<SecretSpecRequest>>,
    /// The pre-typed managed-volume field. Kept for callers written against the
    /// old API; the server still rejects a host path at its security boundary.
    #[serde(default)]
    pub volumes: Option<Vec<VolumeSpecRequest>>,
    #[serde(default)]
    pub mounts: Option<Vec<MountSpecRequest>>,
    // `security` / `security_settings` are intentionally absent from
    // the REST wire schema. Sandbox security is the operator's
    // policy, set server-side. Because the struct carries
    // `#[serde(deny_unknown_fields)]`, any attempt by a client to
    // smuggle a security knob in surfaces as a 400 from
    // serde_json::from_str — there is no quiet fall-through. See
    // `build_box_options_rejects_client_supplied_security_*` tests
    // below for the wire-shape pin.
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SecretSpecRequest {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub placeholder: Option<String>,
    pub headers: std::collections::BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct CreateBoxAdvancedOptions {
    pub privileged: bool,
    /// `None` when the wire omits `capabilities` (or sends `null`) — distinct
    /// from `Some` of an empty policy, the same distinction the core
    /// `AdvancedBoxOptions.capabilities` makes and for the same reason: an
    /// explicit empty policy conflicts with `privileged`, an unspecified one
    /// doesn't, and `archive_version_for_options` keys off which one this is.
    pub capabilities: Option<ContainerCapabilitiesRequest>,
    pub network_rate_limit: Option<NetworkRateLimitRequest>,
}

/// `advanced.network_rate_limit` exactly as the client wrote it.
///
/// Deliberately untyped: burst allowances, connection and packet-rate limits
/// are platform policy with no public field, and a typed struct would let a
/// client smuggle one in under a spelling serde accepts. Parsing
/// ([`NetworkRateLimitRequest::parse`]) refuses every key but the two public
/// ones, whatever the casing, and that refusal reaches the client as a 400
/// from the handler rather than axum's generic body rejection.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub(super) struct NetworkRateLimitRequest(serde_json::Map<String, serde_json::Value>);

impl NetworkRateLimitRequest {
    /// The two public caps, with `0` and `null` both read as "no cap". A local
    /// server applies no platform defaults, so a direction left unset stays
    /// unlimited. Any other key is an error naming the key alone, never its
    /// value: the value belongs to internal configuration this server refuses
    /// to echo back.
    pub(super) fn parse(
        &self,
    ) -> Result<boxlite::runtime::advanced_options::NetworkRateLimit, boxlite::BoxliteError> {
        use boxlite::runtime::advanced_options::NetworkRateLimit;

        let mut limit = NetworkRateLimit::default();
        for (key, value) in &self.0 {
            let kbps = match key.as_str() {
                "tx_kbps" => &mut limit.tx_kbps,
                "rx_kbps" => &mut limit.rx_kbps,
                other => {
                    return Err(boxlite::BoxliteError::InvalidArgument(format!(
                        "advanced.network_rate_limit does not accept the field {other:?}; \
                         only tx_kbps and rx_kbps are supported"
                    )));
                }
            };
            if !value.is_null() {
                *kbps = Some(serde_json::from_value(value.clone()).map_err(|_| {
                    boxlite::BoxliteError::InvalidArgument(format!(
                        "advanced.network_rate_limit.{key} must be a non-negative integer"
                    ))
                })?);
            }
        }
        limit.validate()?;
        Ok(limit)
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ContainerCapabilitiesRequest {
    pub add: Vec<String>,
    pub drop: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NetworkSpec {
    #[serde(default)]
    pub outbound: Option<OutboundNetworkSpec>,
    #[serde(default)]
    pub inbound: Option<InboundNetworkSpec>,
    #[serde(flatten)]
    pub legacy: LegacyNetworkSpec,
}

impl NetworkSpec {
    pub(super) fn uses_legacy_fields(&self) -> bool {
        self.legacy.mode.is_some() || self.legacy.allow_net.is_some()
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyNetworkSpec {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub allow_net: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutboundNetworkSpec {
    pub mode: String,
    #[serde(default)]
    pub allow_net: Vec<String>,
    #[serde(default, deserialize_with = "present_rules")]
    pub deny_net: Option<Vec<String>>,
}

fn present_rules<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(d).map(Some)
}

/// For inbound traffic, `mode="enabled"`
/// means services the box exposes are reachable under each tunnel's access
/// policy (public: no sign-in; private: tunnel token or membership),
/// `mode="disabled"` keeps them unreachable from outside. `allow_net` exists
/// for shape symmetry only — no layer enforces an inbound allowlist yet, so
/// a non-empty value is rejected.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InboundNetworkSpec {
    pub mode: String,
    #[serde(default)]
    pub allow_net: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct BoxResponse {
    pub box_id: String,
    pub name: Option<String>,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub pid: Option<u32>,
    pub image: String,
    #[serde(serialize_with = "boxlite::runtime::cpu_count::serialize")]
    pub cpus: f64,
    pub memory_mib: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_size_gb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privileged: Option<bool>,
    pub labels: HashMap<String, String>,
    pub auto_stop: u32,
    pub auto_delete: u32,
    pub auto_resume: bool,
    /// How the box's main command ended, once the runtime recorded it —
    /// including what a stop produced, since that signals the command. `None`
    /// while it is still running: a remote `inspect` must be able to tell
    /// "not finished" apart from "finished with 0".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The policy in both directions. `None` only when the runtime does not
    /// know it; the field is then left out so a client reads it as unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkInfoResponse>,
    /// The caps applied to the box. Omitted when the box is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_rate_limit: Option<boxlite::runtime::advanced_options::NetworkRateLimit>,
}

/// Network policy as `GET /v1/boxes/{box_id}` reports it: both directions and
/// nothing else. Local host publications are not a remote caller's to use,
/// so they stay off the wire, as do the deprecated flat mirrors.
#[derive(Serialize)]
pub(super) struct NetworkInfoResponse {
    pub outbound: NetworkDirectionResponse,
    pub inbound: NetworkDirectionResponse,
}

#[derive(Serialize)]
pub(super) struct NetworkDirectionResponse {
    pub mode: NetworkMode,
    pub allow_net: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_net: Option<Vec<String>>,
}

impl From<&NetworkInfo> for NetworkInfoResponse {
    fn from(network: &NetworkInfo) -> Self {
        Self {
            outbound: NetworkDirectionResponse {
                mode: network.outbound.mode.clone(),
                allow_net: network.outbound.allow_net.clone(),
                deny_net: network.outbound.deny_net.clone(),
            },
            inbound: NetworkDirectionResponse {
                mode: network.inbound.mode.clone(),
                allow_net: network.inbound.allow_net.clone(),
                deny_net: None,
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct ListBoxesResponse {
    pub boxes: Vec<BoxResponse>,
}

// ============================================================================
// Named volume types (`/v1/volumes`)
// ============================================================================

#[derive(Serialize)]
pub(super) struct VolumeResponse {
    pub id: String,
    pub name: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub size_bytes: Option<u64>,
}

/// Body for `POST /v1/volumes`. An absent body means an unnamed volume.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateVolumeRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "storageBackend")]
    pub storage_backend: Option<String>,
}

#[derive(Serialize)]
pub(super) struct ListVolumesResponse {
    pub volumes: Vec<VolumeResponse>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VolumeSpecRequest {
    #[serde(default)]
    pub managed_volume: Option<String>,
    #[serde(default)]
    pub host_path: Option<String>,
    pub guest_path: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MountTypeRequest {
    Bind,
    Volume,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MountSpecRequest {
    #[serde(rename = "type")]
    pub mount_type: MountTypeRequest,
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub sub_path: Option<String>,
}

/// One reference, as `GET /v1/images` lists it.
#[derive(Serialize)]
pub(super) struct ImageInfoResponse {
    pub reference: String,
    pub repository: String,
    pub tag: String,
    pub id: String,
    pub cached_at: String,
    pub size_bytes: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct ListImagesResponse {
    pub images: Vec<ImageInfoResponse>,
}

#[derive(Serialize)]
pub(super) struct ImageVersionResponse {
    pub digest: String,
    pub size_bytes: Option<u64>,
    pub source_ref: String,
    pub recorded_at: String,
    pub aliases: Vec<String>,
    pub last_used_at: Option<String>,
    pub upstream_missing_at: Option<String>,
}

#[derive(Serialize)]
pub(super) struct ImageAliasEventResponse {
    pub alias: String,
    pub from_digest: Option<String>,
    pub to_digest: String,
    pub actor: Option<String>,
    pub recorded_at: String,
}

/// Body for `GET /v1/images/{name}` and `PUT /v1/images/{name}/aliases/{tag}`.
#[derive(Serialize)]
pub(super) struct ImageDetailResponse {
    pub name: String,
    pub aliases: Vec<String>,
    pub curated: bool,
    pub versions: Vec<ImageVersionResponse>,
    pub history: Vec<ImageAliasEventResponse>,
}

/// Body for `PUT /v1/images/{name}/aliases/{tag}`.
#[derive(Deserialize)]
pub(super) struct CreateAliasRequest {
    pub alias: String,
    pub digest: String,
}

#[derive(Serialize)]
pub(super) struct ImageUsageResponse {
    pub count: u64,
    pub limit: u64,
    pub known_bytes: u64,
}

// ============================================================================
// Execution Types
// ============================================================================

#[derive(Deserialize)]
pub(super) struct ExecRequest {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub sync: bool,
    /// Per-stream capture limit for sync exec. The handler maps type errors to 400.
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct SyncExecResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Serialize)]
pub(super) struct ExecResponse {
    pub execution_id: String,
}

#[derive(Deserialize)]
pub(super) struct SignalRequest {
    pub signal: i32,
}

#[derive(Deserialize)]
pub(super) struct ResizeRequest {
    pub cols: u32,
    pub rows: u32,
}

// ============================================================================
// Config Types
// ============================================================================

/// Server configuration & capabilities — the `GET /v1/config` response
/// from the local Axum reference server. Mirrors the `ServerConfig`
/// schema in `openapi/box.openapi.yaml`.
#[derive(Serialize)]
pub(super) struct ServerConfig {
    pub capabilities: ServerCapabilities,
}

#[derive(Serialize)]
pub(super) struct ServerCapabilities {
    pub checkpoints_enabled: bool,
    pub memory_checkpoints_enabled: bool,
    pub linux_capabilities_enabled: bool,
    pub privileged_enabled: bool,
    pub snapshots_enabled: bool,
    pub clone_enabled: bool,
    pub export_enabled: bool,
    pub import_enabled: bool,
    pub exec_user_enabled: bool,
    pub sync_exec_enabled: bool,
    pub volume_read_only_enabled: bool,
    pub typed_mounts_enabled: bool,
    pub runtime_mounts_enabled: bool,
    pub file_upload_chunks_enabled: bool,
}

#[derive(Serialize)]
pub(super) struct ListMountsResponse {
    pub mounts: Vec<boxlite::MountInfo>,
}

// ============================================================================
// Snapshot Types
// ============================================================================

#[derive(Deserialize)]
pub(super) struct CreateSnapshotRequest {
    pub name: String,
}

#[derive(Serialize)]
pub(super) struct SnapshotResponse {
    pub id: String,
    pub box_id: String,
    pub name: String,
    pub created_at: i64,
    pub container_disk_bytes: u64,
    pub size_bytes: u64,
}

#[derive(Serialize)]
pub(super) struct ListSnapshotsResponse {
    pub snapshots: Vec<SnapshotResponse>,
}

// ============================================================================
// Clone & Import Types
// ============================================================================

#[derive(Deserialize)]
pub(super) struct CloneRequest {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ImportQuery {
    #[serde(default)]
    pub name: Option<String>,
}

// ============================================================================
// Metrics Types
// ============================================================================

#[derive(Serialize)]
pub(super) struct RuntimeMetricsResponse {
    pub boxes_created_total: u64,
    pub boxes_failed_total: u64,
    pub boxes_stopped_total: u64,
    pub num_running_boxes: u64,
    pub total_commands_executed: u64,
    pub total_exec_errors: u64,
}

#[derive(Serialize)]
pub(super) struct BoxMetricsResponse {
    pub commands_executed_total: u64,
    pub exec_errors_total: u64,
    pub bytes_sent_total: u64,
    pub bytes_received_total: u64,
    pub cpu_percent: Option<f32>,
    pub memory_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub network_bytes_sent: Option<u64>,
    pub network_bytes_received: Option<u64>,
    pub network_tcp_connections: Option<u64>,
    pub network_tcp_errors: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_timing: Option<BootTimingResponse>,
}

#[derive(Serialize)]
pub(super) struct BootTimingResponse {
    pub total_create_ms: Option<u64>,
    pub guest_boot_ms: Option<u64>,
    pub filesystem_setup_ms: Option<u64>,
    pub image_prepare_ms: Option<u64>,
    pub guest_rootfs_ms: Option<u64>,
    pub box_config_ms: Option<u64>,
    pub box_spawn_ms: Option<u64>,
    pub container_init_ms: Option<u64>,
}

// ============================================================================
// Error Types
// ============================================================================

#[derive(Serialize)]
pub(super) struct ErrorBody {
    pub error: ErrorDetail,
}

/// Wire shape for HTTP error responses.
///
/// - `message` — human-readable description with context (for logs and
///   end-user display).
/// - `type` — stable PascalCase identifier (K8s `Status.reason` style).
///   `BoxliteError::http()` is the source of truth in
///   `boxlite_shared::errors`.
/// - `code` — stable snake_case machine identifier (Stripe `code` style).
///   Clients pattern-match on this for typed error handling.
/// - `request_id` — populated from `X-Request-Id` if propagated by the
///   middleware; omitted when absent.
///
/// The HTTP numeric status lives in the response status line, not in the
/// body — including it twice (header + body) was the legacy shape and
/// added no information.
#[derive(Serialize)]
pub(super) struct ErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

// ============================================================================
// Query Types
// ============================================================================

#[derive(Deserialize)]
pub(super) struct RemoveQuery {
    #[serde(default)]
    pub force: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct FileQuery {
    pub path: String,
    pub overwrite: Option<bool>,
}

#[cfg(test)]
mod upload_query_tests {
    use super::FileQuery;

    #[test]
    fn upload_overwrite_defaults_and_false_remain_distinct() {
        let missing: FileQuery = serde_json::from_str(r#"{"path":"/app"}"#).unwrap();
        let disabled: FileQuery =
            serde_json::from_str(r#"{"path":"/app","overwrite":false}"#).unwrap();
        assert!(missing.overwrite.unwrap_or(true));
        assert!(!disabled.overwrite.unwrap_or(true));
        assert!(
            serde_json::from_str::<FileQuery>(r#"{"path":"/app","overwrite":"invalid"}"#).is_err()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_headers_create_rejects_missing_map() {
        let result = serde_json::from_str::<SecretSpecRequest>(
            r#"{"name":"x","value":"token","hosts":["api.test.com"]}"#,
        );
        assert!(result.is_err(), "serve accepted a secret with no headers");
    }
}
