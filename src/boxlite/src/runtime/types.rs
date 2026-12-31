//! Core data types for box lifecycle management.

use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;

pub use crate::litebox::{BoxState, BoxStatus, HealthStatus};
use crate::runtime::id::BoxID;
use crate::runtime::options::{NetworkConfig, NetworkMode, PortProtocol};
/// Re-exported here so the CLI can reach volume metadata the same way it
/// reaches [`ImageInfo`] (`boxlite::runtime::types::VolumeInfo`). The type
/// itself lives with the store in [`crate::volumes`].
pub use crate::volumes::VolumeInfo;

// ============================================================================
// RESOURCE LIMIT TYPES (C-NEWTYPE: Semantic newtypes for distinct concepts)
// ============================================================================

/// Byte size for memory and file size limits.
///
/// Using a dedicated type prevents mixing bytes with counts or other units.
/// Provides convenient constructors for common size notations.
///
/// # Example
///
/// ```
/// use boxlite::runtime::types::Bytes;
///
/// let size = Bytes::from_mib(512);
/// assert_eq!(size.as_bytes(), 512 * 1024 * 1024);
///
/// // From raw bytes
/// let exact = Bytes::from_bytes(1_000_000);
/// assert_eq!(exact.as_bytes(), 1_000_000);
/// ```
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Bytes(pub u64);

impl Bytes {
    /// Create from raw byte count.
    #[inline]
    pub const fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Create from kibibytes (1 KiB = 1024 bytes).
    #[inline]
    pub const fn from_kib(kib: u64) -> Self {
        Self(kib * 1024)
    }

    /// Create from mebibytes (1 MiB = 1024² bytes).
    #[inline]
    pub const fn from_mib(mib: u64) -> Self {
        Self(mib * 1024 * 1024)
    }

    /// Create from gibibytes (1 GiB = 1024³ bytes).
    #[inline]
    pub const fn from_gib(gib: u64) -> Self {
        Self(gib * 1024 * 1024 * 1024)
    }

    /// Get the raw byte count.
    #[inline]
    pub const fn as_bytes(&self) -> u64 {
        self.0
    }

    /// Get size in kibibytes (truncating).
    #[inline]
    pub const fn as_kib(&self) -> u64 {
        self.0 / 1024
    }

    /// Get size in mebibytes (truncating).
    #[inline]
    pub const fn as_mib(&self) -> u64 {
        self.0 / (1024 * 1024)
    }
}

impl From<u64> for Bytes {
    fn from(bytes: u64) -> Self {
        Self(bytes)
    }
}

impl From<Bytes> for u64 {
    fn from(b: Bytes) -> Self {
        b.0
    }
}

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 >= 1024 * 1024 * 1024 && self.0.is_multiple_of(1024 * 1024 * 1024) {
            write!(f, "{} GiB", self.0 / (1024 * 1024 * 1024))
        } else if self.0 >= 1024 * 1024 && self.0.is_multiple_of(1024 * 1024) {
            write!(f, "{} MiB", self.0 / (1024 * 1024))
        } else if self.0 >= 1024 && self.0.is_multiple_of(1024) {
            write!(f, "{} KiB", self.0 / 1024)
        } else {
            write!(f, "{} bytes", self.0)
        }
    }
}

/// Duration in seconds for CPU time limits.
///
/// Using a dedicated type prevents mixing seconds with milliseconds or counts.
///
/// # Example
///
/// ```
/// use boxlite::runtime::types::Seconds;
///
/// let timeout = Seconds::from_minutes(5);
/// assert_eq!(timeout.as_seconds(), 300);
///
/// let short = Seconds::from_seconds(30);
/// assert_eq!(short.as_seconds(), 30);
/// ```
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seconds(pub u64);

impl Seconds {
    /// Create from raw seconds.
    #[inline]
    pub const fn from_seconds(s: u64) -> Self {
        Self(s)
    }

    /// Create from minutes.
    #[inline]
    pub const fn from_minutes(m: u64) -> Self {
        Self(m * 60)
    }

    /// Create from hours.
    #[inline]
    pub const fn from_hours(h: u64) -> Self {
        Self(h * 60 * 60)
    }

    /// Get the raw seconds count.
    #[inline]
    pub const fn as_seconds(&self) -> u64 {
        self.0
    }

    /// Get duration in minutes (truncating).
    #[inline]
    pub const fn as_minutes(&self) -> u64 {
        self.0 / 60
    }
}

impl From<u64> for Seconds {
    fn from(s: u64) -> Self {
        Self(s)
    }
}

impl From<Seconds> for u64 {
    fn from(s: Seconds) -> Self {
        s.0
    }
}

impl fmt::Display for Seconds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 >= 3600 && self.0.is_multiple_of(3600) {
            write!(f, "{} hours", self.0 / 3600)
        } else if self.0 >= 60 && self.0.is_multiple_of(60) {
            write!(f, "{} minutes", self.0 / 60)
        } else {
            write!(f, "{} seconds", self.0)
        }
    }
}

// ============================================================================
// CONTAINER ID
// ============================================================================

/// Container identifier (64-character lowercase hex).
///
/// Follows the OCI convention: SHA256 hash encoded as 64 lowercase hex characters.
/// This format matches Docker/containerd container IDs.
///
/// # Example
///
/// ```
/// use boxlite::runtime::types::ContainerID;
///
/// let id = ContainerID::new();
/// assert_eq!(id.as_str().len(), 64);
/// assert_eq!(id.short().len(), 12);
/// ```
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContainerID(String);

impl ContainerID {
    /// Length of full container ID (64 hex chars = 256 bits).
    pub const FULL_LENGTH: usize = 64;

    /// Length of short container ID for display (12 hex chars).
    pub const SHORT_LENGTH: usize = 12;

    /// Generate a new random container ID.
    ///
    /// Uses SHA256 of 32 random bytes to produce a 64-char hex string.
    pub fn new() -> Self {
        let mut random_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut random_bytes);

        let mut hasher = Sha256::new();
        hasher.update(random_bytes);
        let result = hasher.finalize();

        Self(hex::encode(result))
    }

    /// Parse a ContainerID from an existing string.
    ///
    /// Returns `None` if the string is not a valid 64-char lowercase hex string.
    pub fn parse(s: &str) -> Option<Self> {
        if Self::is_valid(s) {
            Some(Self(s.to_string()))
        } else {
            None
        }
    }

    /// Check if a string is a valid container ID format.
    pub fn is_valid(s: &str) -> bool {
        s.len() == Self::FULL_LENGTH
            && s.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
    }

    /// Get the full container ID as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Get the short form (first 12 characters) for display.
    pub fn short(&self) -> &str {
        &self.0[..Self::SHORT_LENGTH]
    }
}

impl Default for ContainerID {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ContainerID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl fmt::Debug for ContainerID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContainerID({})", self.short())
    }
}

impl AsRef<str> for ContainerID {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Second-based lifecycle policy for an existing box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxLifecyclePolicy {
    /// Idle time before AutoStop; `0` disables AutoStop.
    pub auto_stop: u32,
    /// Stopped time before AutoDelete; `0` disables AutoDelete.
    pub auto_delete: u32,
    /// Whether the box should automatically resume when accessed after AutoStop.
    pub auto_resume: bool,
}

impl BoxLifecyclePolicy {
    pub fn validate(&self) -> boxlite_shared::errors::BoxliteResult<()> {
        if self.auto_delete > 0 && self.auto_delete <= self.auto_stop {
            return Err(boxlite_shared::errors::BoxliteError::Config(
                "auto_delete must be greater than auto_stop".into(),
            ));
        }
        Ok(())
    }
}

/// A concrete host listener published to a guest port.
///
/// Unlike request-side [`crate::runtime::options::PortSpec`], every field here
/// describes a binding that the network backend has already resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPort {
    /// Guest port receiving traffic from the host listener.
    pub guest_port: u16,

    /// Concrete host address bound by the network backend.
    pub host_ip: String,

    /// Concrete host port bound by the network backend.
    pub host_port: u16,

    /// Transport protocol used by the publication.
    pub protocol: PortProtocol,
}

/// Network configuration for outbound (guest → internet) traffic.
///
/// Records whether the guest can reach external hosts and which hosts are
/// allowed when [`mode`][Self::mode] is [`NetworkMode::Enabled`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundNetworkInfo {
    pub mode: NetworkMode,
    /// Empty permits destinations outside the deny list when enabled.
    #[serde(default)]
    pub allow_net: Vec<String>,
    /// Saved destination exclusions. A denial takes precedence over an allow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_net: Option<Vec<String>>,
}

/// Network configuration for inbound (internet → guest) traffic.
///
/// Records whether the guest's exposed ports/preview are reachable through
/// the proxy, under each tunnel's access policy (public: no sign-in;
/// private: tunnel token or membership).
/// `allow_net` is always empty today — an inbound allowlist is not yet
/// enforced by any layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundNetworkInfo {
    pub mode: NetworkMode,
    #[serde(default)]
    pub allow_net: Vec<String>,
}

/// Metadata that omits inbound reads as disabled, matching the inbound
/// default of [`BoxOptions`](crate::runtime::options::BoxOptions).
impl Default for InboundNetworkInfo {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Disabled,
            allow_net: Vec::new(),
        }
    }
}

/// Public network metadata for a box.
///
/// Deserialization accepts the pre-split flat shape (`{"mode", "allow_net"}`)
/// and folds it into `outbound`, so JSON produced before the outbound/inbound
/// split still loads. Serialization emits both shapes for the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "NetworkInfoWire")]
pub struct NetworkInfo {
    /// Guest egress: whether the box can reach out, and to where.
    pub outbound: OutboundNetworkInfo,

    /// External reachability: whether the box's exposed ports/preview are
    /// reachable under each tunnel's access policy. Its `allow_net` is always empty today (see
    /// [`InboundNetworkInfo::allow_net`]).
    pub inbound: InboundNetworkInfo,

    /// Concrete publications for the current runtime lifecycle.
    ///
    /// `None` means this handle does not know the current bindings. `Some([])`
    /// means there are no active publications.
    #[serde(default)]
    pub published_ports: Option<Vec<PublishedPort>>,

    /// Mirror of `outbound.mode`, kept so pre-split readers keep compiling.
    ///
    /// Deprecated: read `outbound.mode`. Derived — set it through
    /// [`NetworkInfo::new`] rather than by hand, so the two cannot disagree.
    pub mode: NetworkMode,

    /// Mirror of `outbound.allow_net`, kept so pre-split readers keep
    /// compiling.
    ///
    /// Deprecated: read `outbound.allow_net`.
    pub allow_net: Vec<String>,
}

impl NetworkInfo {
    /// Build metadata for both directions, filling the deprecated flat
    /// mirrors from `outbound`.
    pub fn new(
        outbound: OutboundNetworkInfo,
        inbound: InboundNetworkInfo,
        published_ports: Option<Vec<PublishedPort>>,
    ) -> Self {
        Self {
            mode: outbound.mode.clone(),
            allow_net: outbound.allow_net.clone(),
            outbound,
            inbound,
            published_ports,
        }
    }
}

/// Deserialization shape for [`NetworkInfo`], accepting both the nested
/// directions and the pre-split flat fields. A payload carrying only
/// `mode`/`allow_net` predates the split and described egress, so it folds
/// into `outbound`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct NetworkInfoWire {
    #[serde(default)]
    outbound: Option<OutboundNetworkInfo>,
    #[serde(default)]
    inbound: Option<InboundNetworkInfo>,
    #[serde(default)]
    published_ports: Option<Vec<PublishedPort>>,
    #[serde(default)]
    mode: Option<NetworkMode>,
    #[serde(default)]
    allow_net: Option<Vec<String>>,
}

#[cfg(feature = "rest")]
impl NetworkInfoWire {
    pub(crate) fn has_outbound_mode(&self) -> bool {
        self.outbound.is_some() || self.mode.is_some()
    }
}

impl From<NetworkInfoWire> for NetworkInfo {
    fn from(wire: NetworkInfoWire) -> Self {
        let outbound = wire.outbound.unwrap_or_else(|| OutboundNetworkInfo {
            deny_net: None,
            mode: wire.mode.unwrap_or_default(),
            allow_net: wire.allow_net.unwrap_or_default(),
        });
        Self::new(
            outbound,
            wire.inbound.unwrap_or_default(),
            wire.published_ports,
        )
    }
}

/// Public metadata about a box (returned by list operations).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoxInfo {
    /// Unique box identifier.
    pub id: BoxID,

    /// User-defined name (optional).
    pub name: Option<String>,

    /// Current lifecycle status.
    pub status: BoxStatus,

    /// Creation timestamp (UTC).
    pub created_at: DateTime<Utc>,

    /// Last state change timestamp (UTC).
    pub last_updated: DateTime<Utc>,

    /// Process ID of the VMM subprocess (None if not running).
    pub pid: Option<u32>,

    /// Image reference or rootfs path.
    pub image: String,

    /// Allocated CPU count.
    #[serde(serialize_with = "crate::runtime::cpu_count::serialize")]
    pub cpus: f64,

    /// Allocated memory in MiB.
    pub memory_mib: u32,

    /// Configured or resized virtual root disk size in GiB. `None` when not
    /// explicitly set and not reported by a remote server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_size_gb: Option<u64>,

    /// Guest privilege recorded at creation. `None` means a remote server did
    /// not report the mode; local metadata always contains the stored value.
    #[serde(default)]
    pub privileged: Option<bool>,

    /// VMM recorded at creation. `None` means a remote server did not report
    /// the VMM; local metadata always contains the persisted VMM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmm: Option<crate::vmm::VmmKind>,

    /// Network configuration and current runtime publication metadata.
    ///
    /// Local producers always populate this field. `None` indicates metadata
    /// from an older or remote producer that did not include `network`.
    #[serde(default)]
    pub network: Option<NetworkInfo>,

    /// Bandwidth caps applied to the box, one per direction. `None` when the
    /// box is unlimited or a remote server did not report it; a direction the
    /// box does not cap is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_rate_limit: Option<crate::runtime::advanced_options::NetworkRateLimit>,

    /// User-defined labels for filtering and organization.
    pub labels: HashMap<String, String>,

    /// Idle time in seconds before AutoStop. `0` disables AutoStop.
    pub auto_stop: u32,

    /// Time in seconds after a successful stop before AutoDelete. `0` disables it.
    pub auto_delete: u32,

    /// Whether the box should automatically resume when accessed after AutoStop.
    pub auto_resume: bool,

    /// Health status.
    pub health_status: HealthStatus,

    /// How the container's init process ended, once the runtime recorded it
    /// (docker semantics). Stopping a box signals that process, so this
    /// carries what the stop produced as well as a self-chosen exit: the
    /// process's own code when it handles `SIGTERM`, and `128 + n` when a
    /// signal ends it.
    pub exit_code: Option<i32>,

    /// When the box most recently entered [`BoxStatus::Running`] (docker's
    /// `State.StartedAt`); `None` when no service-level start was recorded.
    /// The value survives stop and reboot as lifecycle history. When
    /// [`Self::pid`] is present, the timestamp describes that live PID.
    ///
    /// This is BoxLite's service-level start timestamp. It does not report when
    /// the configured user task becomes ready, exits, or completes. Those are
    /// workload lifecycle outcomes. The cloud runner reads this timestamp to
    /// confirm a start whose job-completion callback was lost. Serde default
    /// keeps metadata from an older producer
    /// readable.
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,

    /// When the box was last active, as recorded by the control plane from
    /// execution, file and proxy traffic — the clock AutoStop measures idleness
    /// against. `None` when no activity has been recorded yet.
    ///
    /// Local runtimes never report this: AutoStop needs an idle sweeper they
    /// do not have, so they record no activity. Serde default keeps metadata
    /// from an older producer readable.
    #[serde(default)]
    pub last_activity_at: Option<DateTime<Utc>>,
    /// What `image` resolved to when this box's disk was built — the build the
    /// box actually runs, where `image` is the reference as given. `None` for a
    /// box booted from a local rootfs path, for one imported from an archive,
    /// for one whose disk predates the record, and from a backend that does not
    /// know it.
    ///
    /// Serde default keeps metadata from an older producer readable.
    #[serde(default)]
    pub resolved_image: Option<crate::images::ResolvedImage>,
}

impl BoxInfo {
    /// Create BoxInfo from config and state.
    pub fn new(config: &crate::litebox::config::BoxConfig, state: &BoxState) -> Self {
        use crate::runtime::constants::vm_defaults::DEFAULT_CPUS;
        use crate::runtime::options::RootfsSpec;

        let mut network_config =
            NetworkConfig::from_specs(&config.options.network, &config.options.inbound_network);
        network_config.outbound.deny_net = config.options.deny_net.clone();
        if let Some(outbound) = &state.outbound_policy {
            network_config.outbound = outbound.clone();
        }

        Self {
            id: config.id.clone(),
            name: config.name.clone(),
            status: state.status,
            created_at: config.created_at,
            last_updated: state.last_updated,
            pid: state.pid,
            image: match &config.options.rootfs {
                RootfsSpec::Image(r) => r.clone(),
                RootfsSpec::RootfsPath(p) => format!("rootfs:{}", p),
                RootfsSpec::Checkpoint(c) => format!("checkpoint:{}", c),
            },
            cpus: state
                .cpu_allocation
                .map(|cpu| cpu.cores())
                .or(config.options.cpus)
                .unwrap_or(f64::from(DEFAULT_CPUS)),
            memory_mib: state.effective_memory_mib(config.options.memory_mib),
            disk_size_gb: state.disk_size_gb.or(config.options.disk_size_gb),
            privileged: Some(config.options.advanced.privileged),
            vmm: Some(config.engine_kind),
            network: Some(NetworkInfo::new(
                OutboundNetworkInfo {
                    mode: network_config.outbound.mode,
                    allow_net: network_config.outbound.allow_net,
                    deny_net: network_config.outbound.deny_net,
                },
                InboundNetworkInfo {
                    mode: network_config.inbound.mode,
                    allow_net: network_config.inbound.allow_net,
                },
                crate::litebox::ports::resolved_from_state(config, state),
            )),
            network_rate_limit: config.options.advanced.network_rate_limit.applied(),
            labels: HashMap::new(),
            // Local runtimes do not sweep lifecycle deadlines, but metadata keeps
            // the configured values so callers can inspect the effective policy.
            auto_stop: config.options.auto_stop.unwrap_or(0),
            auto_delete: config.options.effective_auto_delete(),
            auto_resume: config.options.auto_resume.unwrap_or(true),
            health_status: state.health_status,
            exit_code: state.exit_code,
            started_at: state.started_at,
            // Activity is recorded by the control plane, not by a local box.
            last_activity_at: None,
            resolved_image: state.resolved_image.clone(),
        }
    }
}

impl PartialEq for BoxInfo {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.status == other.status
            && self.created_at == other.created_at
            && self.pid == other.pid
            && self.image == other.image
            && self.cpus == other.cpus
            && self.memory_mib == other.memory_mib
            && self.disk_size_gb == other.disk_size_gb
            && self.privileged == other.privileged
            && self.vmm == other.vmm
            && self.network == other.network
            && self.labels == other.labels
            && self.auto_stop == other.auto_stop
            && self.auto_delete == other.auto_delete
            && self.auto_resume == other.auto_resume
            && self.health_status == other.health_status
            && self.resolved_image == other.resolved_image
    }
}

// ============================================================================
// BOX STATE INFO (Docker-like State object)
// ============================================================================

/// Runtime state information (like Docker's State object).
///
/// Contains dynamic state that changes during the box lifecycle.
/// This is separate from BoxInfo which includes static configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoxStateInfo {
    /// Current lifecycle status.
    pub status: BoxStatus,

    /// Whether the box is currently running.
    pub running: bool,

    /// Process ID of the VMM subprocess (None if not running).
    pub pid: Option<u32>,

    /// How init ended, once the runtime recorded it — its own code, or
    /// `128 + n` when a signal ended it, as stopping a box does.
    pub exit_code: Option<i32>,
}

impl BoxStateInfo {
    /// Create BoxStateInfo from internal BoxState.
    pub fn new(state: &BoxState) -> Self {
        Self {
            status: state.status,
            running: state.status.is_running(),
            pid: state.pid,
            exit_code: state.exit_code,
        }
    }
}

impl From<&BoxInfo> for BoxStateInfo {
    /// Build state view from public BoxInfo (e.g. for CLI templates).
    /// Equivalent to `BoxStateInfo::new(state)` when the same box is BoxInfo.
    fn from(info: &BoxInfo) -> Self {
        Self {
            status: info.status,
            running: info.status.is_running(),
            pid: info.pid,
            exit_code: info.exit_code,
        }
    }
}

// ============================================================================
// IMAGE INFO
// ============================================================================

/// Public metadata about a cached image.
///
/// Designed to provide all necessary information  without exposing internal storage details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageInfo {
    /// Full image reference (e.g., "docker.io/library/alpine:latest")
    pub reference: String,

    /// Registry and repository, without a tag (e.g. "docker.io/library/alpine"):
    /// the name `ImageHandle::get` and `ImageHandle::remove` take.
    pub repository: String,

    /// Parsed image tag (e.g. "latest")
    pub tag: String,

    /// Image ID (Manifest Digest)
    pub id: String,

    /// When this image was pulled/cached locally.
    /// Note: This is NOT the image build time (which requires reading config blob).
    pub cached_at: DateTime<Utc>,

    /// Image size in bytes (if available)
    pub size: Option<Bytes>,
}

/// One image name and every build of it the runtime holds.
///
/// Locally that is the cache's entries under the name; on a REST runtime it
/// is the server's catalog entry, including images the operator provides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageDetail {
    /// Registry and repository, without a tag (e.g. "docker.io/library/alpine").
    pub name: String,

    /// Aliases held for this name.
    pub aliases: Vec<String>,

    /// Provided by the operator rather than pulled by a box. Only a catalog
    /// has these; a local cache never does.
    pub curated: bool,

    /// Each build held under the name, newest first.
    pub versions: Vec<ImageVersion>,

    /// Where each tag has pointed, newest first. Only a catalog keeps it, and
    /// only its most recent moves; a local cache answers it empty.
    #[serde(default)]
    pub history: Vec<ImageAliasEvent>,
}

/// One build of an image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageVersion {
    /// Manifest digest (e.g. "sha256:…").
    pub digest: String,

    /// Sum of the layer sizes the manifest declares, when known.
    pub size_bytes: Option<u64>,

    /// The reference that was pulled to get this build.
    pub source_ref: String,

    /// When this build was recorded.
    pub recorded_at: DateTime<Utc>,

    /// Aliases that point at this build now.
    #[serde(default)]
    pub aliases: Vec<String>,

    /// When a box last started from this build, when that is known. Only a
    /// catalog tracks it.
    #[serde(default)]
    pub last_used_at: Option<DateTime<Utc>>,

    /// When a pull first found this build gone from its registry. Runners
    /// that cached it still start it. Only a catalog records it.
    #[serde(default)]
    pub upstream_missing_at: Option<DateTime<Utc>>,
}

/// A catalog alias registration or a historical binding change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAliasEvent {
    /// The alias that was recorded.
    pub alias: String,

    /// The build it pointed at before; `None` when the alias did not exist yet.
    pub from_digest: Option<String>,

    /// The build it points at from then on.
    pub to_digest: String,

    /// Who recorded it; `None` when a pull recorded it.
    pub actor: Option<String>,

    /// When the binding was recorded.
    pub recorded_at: DateTime<Utc>,
}

/// How much of its image allowance a REST runtime's caller holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageUsage {
    /// Images held.
    pub count: u64,

    /// Images the caller may hold.
    pub limit: u64,

    /// Sum of the sizes the held builds' manifests declare. Not the bytes
    /// stored: a layer two builds share is counted for each of them.
    pub known_bytes: u64,
}

// ============================================================================
// BOX CONFIG (Podman-style separation)
// ============================================================================

// BoxMetadata is replaced by BoxConfig + BoxState
// Old BoxMetadata struct removed - use BoxConfig + BoxState instead

#[cfg(test)]
mod tests {
    use super::*;
    use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
    use crate::runtime::options::{BoxOptions, RootfsSpec};
    use std::path::PathBuf;

    fn published_ports(info: &BoxInfo) -> Option<&[PublishedPort]> {
        info.network
            .as_ref()
            .and_then(|network| network.published_ports.as_deref())
    }

    /// JSON written before the outbound/inbound split carried a flat
    /// `mode`/`allow_net` pair describing egress. It must still load.
    #[test]
    fn network_info_deserializes_the_pre_split_flat_shape() {
        let network: NetworkInfo = serde_json::from_str(
            r#"{"mode":"disabled","allow_net":["api.example.com"],"published_ports":null}"#,
        )
        .expect("pre-split network metadata must still deserialize");

        assert_eq!(network.outbound.mode, NetworkMode::Disabled);
        assert_eq!(
            network.outbound.allow_net,
            vec!["api.example.com".to_string()]
        );
        // The direction the pre-split shape could not express reads as disabled.
        assert_eq!(network.inbound.mode, NetworkMode::Disabled);
        assert!(network.inbound.allow_net.is_empty());
        // And the deprecated mirrors follow outbound.
        assert_eq!(network.mode, NetworkMode::Disabled);
        assert_eq!(network.allow_net, vec!["api.example.com".to_string()]);
    }

    /// Readers that predate the split look for top-level `mode`/`allow_net`,
    /// so serialization has to keep emitting them alongside the directions.
    #[test]
    fn network_info_serializes_both_shapes() {
        let network = NetworkInfo::new(
            OutboundNetworkInfo {
                deny_net: None,
                mode: NetworkMode::Enabled,
                allow_net: vec!["api.example.com".to_string()],
            },
            InboundNetworkInfo {
                mode: NetworkMode::Disabled,
                allow_net: Vec::new(),
            },
            None,
        );

        let value = serde_json::to_value(&network).unwrap();

        assert_eq!(value["outbound"]["mode"], "enabled");
        assert_eq!(value["inbound"]["mode"], "disabled");
        assert_eq!(value["mode"], "enabled");
        assert_eq!(value["allow_net"][0], "api.example.com");
    }

    /// A payload carrying both shapes must not lose the nested one.
    #[test]
    fn network_info_prefers_the_nested_shape_over_the_flat_mirrors() {
        let network: NetworkInfo = serde_json::from_str(
            r#"{"outbound":{"mode":"disabled","allow_net":[]},
                "inbound":{"mode":"enabled","allow_net":[]},
                "mode":"enabled","allow_net":["stale.example.com"]}"#,
        )
        .unwrap();

        assert_eq!(network.outbound.mode, NetworkMode::Disabled);
        assert_eq!(network.inbound.mode, NetworkMode::Enabled);
        // Mirrors are re-derived from outbound, never trusted from the payload.
        assert_eq!(network.mode, NetworkMode::Disabled);
        assert!(network.allow_net.is_empty());
    }

    #[test]
    fn lifecycle_policy_enforces_public_sentinels_and_ordering() {
        assert!(
            BoxLifecyclePolicy {
                auto_stop: 0,
                auto_delete: 0,
                auto_resume: true,
            }
            .validate()
            .is_ok()
        );
        assert!(
            BoxLifecyclePolicy {
                auto_stop: 900,
                auto_delete: 0,
                auto_resume: true,
            }
            .validate()
            .is_ok()
        );
        assert!(
            BoxLifecyclePolicy {
                auto_stop: 900,
                auto_delete: 900,
                auto_resume: true,
            }
            .validate()
            .is_err()
        );
        assert!(
            BoxLifecyclePolicy {
                auto_stop: 900,
                auto_delete: 901,
                auto_resume: true,
            }
            .validate()
            .is_ok()
        );
    }
    #[test]
    fn test_config_state_to_info() {
        let now = Utc::now();
        let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9R5").unwrap();
        let config = BoxConfig {
            network_policy: None,
            id: box_id,
            name: None,
            created_at: now,
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                rootfs: RootfsSpec::Image("python:3.11".to_string()),
                cpus: Some(4.0),
                memory_mib: Some(1024),
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: PathBuf::from("/tmp/box"),
        };

        let mut state = BoxState::new();
        state.set_pid(Some(12345));
        let _ = state.transition_to(BoxStatus::Running);

        let info = BoxInfo::new(&config, &state);

        assert_eq!(info.id, config.id);
        assert_eq!(info.status, state.status);
        assert_eq!(info.created_at, config.created_at);
        assert_eq!(info.pid, state.pid);
        assert_eq!(info.image, "python:3.11");
        assert_eq!(info.cpus, 4.0);
        assert_eq!(info.memory_mib, 1024);
        assert!(
            published_ports(&info).is_some_and(<[PublishedPort]>::is_empty),
            "a box with no requested mappings is known-empty"
        );
    }

    #[test]
    fn privileged_reuse_metadata_reports_persisted_local_mode() {
        for privileged in [false, true] {
            let mut options = BoxOptions::default();
            options.advanced.set_privileged(privileged);
            let config = BoxConfig {
                id: BoxID::parse("privilege-metadata").unwrap(),
                name: None,
                created_at: Utc::now(),
                container: ContainerRuntimeConfig {
                    id: ContainerID::new(),
                },
                options,
                network_policy: None,
                engine_kind: crate::vmm::VmmKind::Libkrun,
                box_home: PathBuf::from("/tmp/privilege-metadata"),
            };
            let persisted = serde_json::to_vec(&config).unwrap();
            let restored: BoxConfig = serde_json::from_slice(&persisted).unwrap();
            let info = BoxInfo::new(&restored, &BoxState::new());
            assert_eq!(
                serde_json::to_value(info).unwrap()["privileged"].as_bool(),
                Some(privileged)
            );
        }
    }

    /// `info()` and `list_info()` both build through `BoxInfo::new`, so this is
    /// the one place the record reaches either of them.
    #[test]
    fn box_info_reports_what_the_disk_was_built_from() {
        let config = BoxConfig {
            id: BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9R5").unwrap(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            network_policy: None,
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: PathBuf::from("/tmp/box"),
        };
        let mut state = BoxState::new();
        state.resolved_image = Some(crate::images::ResolvedImage {
            manifest_digest:
                "sha256:0a7ed0d449b9318548e66674610d757de19b7645759f74b587b610b59d6b43fd"
                    .to_string(),
            total_layer_size: 3_974_501,
        });

        assert_eq!(
            BoxInfo::new(&config, &state).resolved_image,
            state.resolved_image
        );
        assert_eq!(BoxInfo::new(&config, &BoxState::new()).resolved_image, None);
    }

    #[test]
    fn box_info_reports_network_configuration_and_resolved_empty_publications() {
        let config = BoxConfig {
            network_policy: None,
            id: BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9R5").unwrap(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                network: crate::runtime::options::NetworkSpec::Enabled {
                    allow_net: vec!["api.example.com".to_string()],
                },
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: PathBuf::from("/tmp/box"),
        };

        let info = BoxInfo::new(&config, &BoxState::new());
        let network = info.network.as_ref().expect("local network metadata");

        assert_eq!(
            network.outbound.mode,
            crate::runtime::options::NetworkMode::Enabled
        );
        assert_eq!(
            network.outbound.allow_net,
            vec!["api.example.com".to_string()]
        );
        assert_eq!(
            network.inbound.mode,
            crate::runtime::options::NetworkMode::Disabled
        );
        assert_eq!(network.published_ports, Some(Vec::new()));

        let serialized = serde_json::to_value(&info).unwrap();
        assert_eq!(serialized["network"]["outbound"]["mode"], "enabled");
        assert_eq!(serialized["network"]["inbound"]["mode"], "disabled");
        assert_eq!(
            serialized["network"]["published_ports"],
            serde_json::json!([])
        );
        assert!(serialized.get("ports").is_none());
        assert!(serialized.get("ports_resolved").is_none());

        let mut legacy = serialized;
        legacy.as_object_mut().unwrap().remove("network");
        let legacy: BoxInfo = serde_json::from_value(legacy).unwrap();
        assert!(legacy.network.is_none());
    }

    #[test]
    fn box_info_port_resolution_tracks_lifecycle_certainty() {
        let temp_dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let start_time = crate::util::process_start_time(pid).expect("current process start time");
        std::fs::write(
            temp_dir.path().join("shim.pid"),
            format!("{pid}\n{start_time}\nservices-mux-v1\n"),
        )
        .unwrap();

        let config = BoxConfig {
            network_policy: None,
            id: BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9R5").unwrap(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions {
                ports: vec![crate::runtime::options::PortSpec {
                    host_port: None,
                    guest_port: 3000,
                    protocol: crate::runtime::options::PortProtocol::Tcp,
                    host_ip: Some("0.0.0.0".to_string()),
                }],
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: temp_dir.path().to_path_buf(),
        };
        let mut state = BoxState::new();
        state.set_pid(Some(pid));
        state.transition_to(BoxStatus::Running).unwrap();

        let info = BoxInfo::new(&config, &state);
        assert!(published_ports(&info).is_none());
        assert_eq!(
            serde_json::to_value(&info).unwrap()["network"]["published_ports"],
            serde_json::Value::Null,
            "BoxInfo must distinguish unresolved bindings from confirmed-empty bindings"
        );

        state.transition_to(BoxStatus::Stopping).unwrap();
        let stopping = BoxInfo::new(&config, &state);
        assert!(
            published_ports(&stopping).is_none(),
            "a stopping lifecycle may still own active mappings"
        );
        state.transition_to(BoxStatus::Stopped).unwrap();
        let stopped_with_live_shim = BoxInfo::new(&config, &state);
        assert!(published_ports(&stopped_with_live_shim).is_none());

        std::fs::write(temp_dir.path().join("shim.pid"), format!("{pid}\n")).unwrap();
        let stopped_with_legacy_shim = BoxInfo::new(&config, &state);
        assert!(
            published_ports(&stopped_with_legacy_shim).is_none(),
            "an alive legacy shim is uncertain, never confirmed-empty"
        );

        std::fs::remove_file(temp_dir.path().join("shim.pid")).unwrap();
        let stopped = BoxInfo::new(&config, &state);
        assert!(
            published_ports(&stopped).is_some_and(<[PublishedPort]>::is_empty),
            "a stopped box is known-empty"
        );

        state.status = BoxStatus::Unknown;
        let unknown = BoxInfo::new(&config, &state);
        assert!(
            published_ports(&unknown).is_none(),
            "unknown lifecycle state cannot prove that mappings are absent"
        );
    }

    #[test]
    fn test_container_id_new() {
        let id1 = ContainerID::new();
        let id2 = ContainerID::new();

        // IDs should be 64 characters
        assert_eq!(id1.as_str().len(), ContainerID::FULL_LENGTH);
        assert_eq!(id2.as_str().len(), ContainerID::FULL_LENGTH);

        // IDs should be unique
        assert_ne!(id1, id2);

        // IDs should be lowercase hex
        assert!(
            id1.as_str()
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
        );
    }

    #[test]
    fn test_container_id_short() {
        let id = ContainerID::new();

        // Short form should be 12 characters
        assert_eq!(id.short().len(), ContainerID::SHORT_LENGTH);

        // Short form should be prefix of full ID
        assert!(id.as_str().starts_with(id.short()));
    }

    #[test]
    fn test_container_id_from_str() {
        // Valid ID
        let valid = "a".repeat(64);
        assert!(ContainerID::parse(&valid).is_some());

        // Invalid: too short
        assert!(ContainerID::parse("abc123").is_none());

        // Invalid: uppercase
        let uppercase = "A".repeat(64);
        assert!(ContainerID::parse(&uppercase).is_none());

        // Invalid: non-hex
        let non_hex = "g".repeat(64);
        assert!(ContainerID::parse(&non_hex).is_none());
    }

    #[test]
    fn test_container_id_display() {
        let id = ContainerID::new();
        let display = format!("{}", id);
        assert_eq!(display, id.as_str());
    }

    #[test]
    fn test_container_id_debug() {
        let id = ContainerID::new();
        let debug = format!("{:?}", id);
        assert!(debug.contains(id.short()));
        assert!(debug.starts_with("ContainerID("));
    }

    // ========================================================================
    // Bytes tests
    // ========================================================================

    #[test]
    fn test_bytes_constructors() {
        assert_eq!(Bytes::from_bytes(1000).as_bytes(), 1000);
        assert_eq!(Bytes::from_kib(1).as_bytes(), 1024);
        assert_eq!(Bytes::from_mib(1).as_bytes(), 1024 * 1024);
        assert_eq!(Bytes::from_gib(1).as_bytes(), 1024 * 1024 * 1024);
    }

    #[test]
    fn test_bytes_conversions() {
        let size = Bytes::from_mib(512);
        assert_eq!(size.as_kib(), 512 * 1024);
        assert_eq!(size.as_mib(), 512);

        // Truncating division
        let odd_size = Bytes::from_bytes(1500);
        assert_eq!(odd_size.as_kib(), 1); // 1500 / 1024 = 1
    }

    #[test]
    fn test_bytes_from_u64() {
        let b: Bytes = 1024u64.into();
        assert_eq!(b.as_bytes(), 1024);

        let raw: u64 = Bytes::from_mib(1).into();
        assert_eq!(raw, 1024 * 1024);
    }

    #[test]
    fn test_bytes_display() {
        assert_eq!(format!("{}", Bytes::from_gib(2)), "2 GiB");
        assert_eq!(format!("{}", Bytes::from_mib(512)), "512 MiB");
        assert_eq!(format!("{}", Bytes::from_kib(64)), "64 KiB");
        assert_eq!(format!("{}", Bytes::from_bytes(500)), "500 bytes");

        // Non-even values show in smaller unit
        assert_eq!(format!("{}", Bytes::from_bytes(1500)), "1500 bytes");
    }

    #[test]
    fn test_bytes_ordering() {
        assert!(Bytes::from_mib(1) < Bytes::from_mib(2));
        assert!(Bytes::from_gib(1) > Bytes::from_mib(512));
    }

    #[test]
    fn test_bytes_default() {
        assert_eq!(Bytes::default().as_bytes(), 0);
    }

    // ========================================================================
    // Seconds tests
    // ========================================================================

    #[test]
    fn test_seconds_constructors() {
        assert_eq!(Seconds::from_seconds(30).as_seconds(), 30);
        assert_eq!(Seconds::from_minutes(5).as_seconds(), 300);
        assert_eq!(Seconds::from_hours(1).as_seconds(), 3600);
    }

    #[test]
    fn test_seconds_conversions() {
        let duration = Seconds::from_hours(2);
        assert_eq!(duration.as_minutes(), 120);
        assert_eq!(duration.as_seconds(), 7200);

        // Truncating division
        let odd_duration = Seconds::from_seconds(90);
        assert_eq!(odd_duration.as_minutes(), 1); // 90 / 60 = 1
    }

    #[test]
    fn test_seconds_from_u64() {
        let s: Seconds = 300u64.into();
        assert_eq!(s.as_seconds(), 300);

        let raw: u64 = Seconds::from_minutes(5).into();
        assert_eq!(raw, 300);
    }

    #[test]
    fn test_seconds_display() {
        assert_eq!(format!("{}", Seconds::from_hours(2)), "2 hours");
        assert_eq!(format!("{}", Seconds::from_minutes(30)), "30 minutes");
        assert_eq!(format!("{}", Seconds::from_seconds(45)), "45 seconds");

        // Non-even values show in seconds
        assert_eq!(format!("{}", Seconds::from_seconds(90)), "90 seconds");
    }

    #[test]
    fn test_seconds_ordering() {
        assert!(Seconds::from_seconds(30) < Seconds::from_minutes(1));
        assert!(Seconds::from_hours(1) > Seconds::from_minutes(30));
    }

    #[test]
    fn test_seconds_default() {
        assert_eq!(Seconds::default().as_seconds(), 0);
    }
}
