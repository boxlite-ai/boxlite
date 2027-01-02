//! Box lifecycle status and state machine.
//!
//! Defines the possible states of a box and valid transitions between them.

use crate::ContainerID;
use crate::lock::LockId;
use crate::runtime::cpu_count::CpuCount;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Lifecycle status of a box.
///
/// Represents the current operational state of a VM box.
/// Transitions between states are validated by the state machine.
///
/// State machine:
/// ```text
/// create()  → Configured (persisted to DB, no VM)
/// start()   → Running (VM initialized)
/// SIGSTOP   → Paused (VM frozen, used during export/snapshot)
/// SIGCONT   → Running (VM resumed)
/// stop()    → Stopped (VM terminated, can restart)
/// init err  → Failed (record preserved with error_reason)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoxStatus {
    /// Cannot determine box state (error recovery).
    Unknown,

    /// Box is created and persisted, but VM not yet started.
    /// No VM process allocated. Call start() or exec() to initialize.
    Configured,

    /// Box is running and guest server is accepting commands.
    Running,

    /// Box is shutting down gracefully (transient state).
    Stopping,

    /// Box is not running. VM process terminated.
    /// Rootfs is preserved, box can be restarted.
    Stopped,

    /// Box VM is frozen via SIGSTOP (all vCPUs and virtio backends paused).
    /// Used during export/snapshot for point-in-time consistency.
    /// Equivalent to Docker's cgroup freezer pause.
    Paused,

    /// Init pipeline failed (e.g., guest_connect timeout, vmm_spawn error).
    /// Record + rootfs preserved so the user/control-plane can retry or destroy.
    /// `BoxState::error_reason` carries the cause; mirrors Daytona `SandboxState::ERROR`.
    Failed,
}

impl BoxStatus {
    /// Check if this status represents an active VM (process is running or paused).
    pub fn is_active(&self) -> bool {
        matches!(self, BoxStatus::Running | BoxStatus::Paused)
    }

    pub fn is_running(&self) -> bool {
        matches!(self, BoxStatus::Running)
    }

    pub fn is_configured(&self) -> bool {
        matches!(self, BoxStatus::Configured)
    }

    pub fn is_stopped(&self) -> bool {
        matches!(self, BoxStatus::Stopped)
    }

    pub fn is_paused(&self) -> bool {
        matches!(self, BoxStatus::Paused)
    }

    /// Check if this status represents a transient state.
    pub fn is_transient(&self) -> bool {
        matches!(self, BoxStatus::Stopping)
    }

    /// Check if start() can be called from this state.
    /// Configured boxes need first start, Stopped and Failed boxes can be retried.
    pub fn can_start(&self) -> bool {
        matches!(
            self,
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed
        )
    }

    /// Check if stop() can be called from this state.
    /// Running and Paused boxes can be stopped.
    pub fn can_stop(&self) -> bool {
        matches!(self, BoxStatus::Running | BoxStatus::Paused)
    }

    /// Check if remove() can be called from this state.
    /// Configured, Stopped, Failed, and Unknown boxes can be removed.
    /// Failed is included so DESTROY_SANDBOX can clean up boxes whose init failed.
    pub fn can_remove(&self) -> bool {
        matches!(
            self,
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed | BoxStatus::Unknown
        )
    }

    /// Whether an operation that needs a live VM (`exec`, `attach`, `cp`,
    /// `metrics`) may run from this state, booting the box first if it is not up.
    ///
    /// `Configured` and `Stopped` both trigger an implicit start. Two models
    /// depend on that and neither is optional: the SDK's create-then-exec, and
    /// the cloud's auto-stop — an idle box is stopped by a reaper and revived by
    /// the next SDK call, which goes straight to `/exec` and never calls start.
    ///
    /// This is a *status* question only. Whether the implicit start is safe also
    /// depends on what init is: restarting a box whose init is the user's own
    /// command re-runs that command. `BoxImpl::ensure_usable_without_rerunning_main`
    /// owns that half, because only it can see the box's config.
    pub fn can_exec(&self) -> bool {
        matches!(
            self,
            BoxStatus::Configured | BoxStatus::Running | BoxStatus::Stopped
        )
    }

    /// Check if transition to target state is valid.
    pub fn can_transition_to(&self, target: BoxStatus) -> bool {
        use BoxStatus::*;
        matches!(
            (self, target),
            // Unknown can transition to any state (recovery)
            (Unknown, _) |
            // Configured → Running (start success), Stopped (clean stop), or Failed (init err)
            (Configured, Running) |
            (Configured, Stopped) |
            (Configured, Failed) |
            (Configured, Unknown) |
            // Running → Stopping (graceful), Stopped (crash), Paused (SIGSTOP), or Failed (runtime crash)
            (Running, Stopping) |
            (Running, Stopped) |
            (Running, Paused) |
            (Running, Failed) |
            (Running, Unknown) |
            // Stopping → Stopped (complete), Failed (shutdown error), or Unknown (error)
            (Stopping, Stopped) |
            (Stopping, Failed) |
            (Stopping, Unknown) |
            // Stopped → Running (restart) or Failed (restart attempt failed)
            (Stopped, Running) |
            (Stopped, Failed) |
            (Stopped, Unknown) |
            // Paused → Running (SIGCONT resume) or Stopped (killed while paused)
            (Paused, Running) |
            (Paused, Stopped) |
            (Paused, Unknown) |
            // Failed → Running (control-plane retry), Stopped (manual reset), or Unknown (recovery)
            (Failed, Running) |
            (Failed, Stopped) |
            (Failed, Unknown)
        )
    }

    /// Convert to string for database storage.
    pub fn as_str(&self) -> &'static str {
        match self {
            BoxStatus::Unknown => "unknown",
            BoxStatus::Configured => "configured",
            BoxStatus::Running => "running",
            BoxStatus::Stopping => "stopping",
            BoxStatus::Stopped => "stopped",
            BoxStatus::Paused => "paused",
            BoxStatus::Failed => "failed",
        }
    }
}

impl std::str::FromStr for BoxStatus {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "unknown" => Ok(BoxStatus::Unknown),
            "configured" => Ok(BoxStatus::Configured),
            // Legacy: support "starting" for backward compatibility with existing databases
            "starting" => Ok(BoxStatus::Configured),
            "running" => Ok(BoxStatus::Running),
            "stopping" => Ok(BoxStatus::Stopping),
            "stopped" => Ok(BoxStatus::Stopped),
            "paused" => Ok(BoxStatus::Paused),
            "failed" => Ok(BoxStatus::Failed),
            // Legacy: old transient statuses map to Stopped (DB backward compat)
            "snapshotting" | "restoring" | "exporting" | "cloning" => Ok(BoxStatus::Stopped),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for BoxStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

fn is_zero_capacity(value: &u8) -> bool {
    *value == 0
}

/// Current resources of a running native Box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxResources {
    /// Current virtual root disk capacity in binary GiB.
    pub disk_size_gb: u64,
    /// Last completed VM memory total in MiB when online memory resize is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// Target VM memory total in MiB currently requested from the VMM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_memory_mib: Option<u32>,
    /// Hotplug memory currently plugged in MiB above boot RAM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugged_hotplug_memory_mib: Option<u32>,
    /// Target VM memory total in MiB recorded before sending to the VMM while completion is still pending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_memory_mib: Option<u32>,
    /// Last committed CPU allocation, absent in disk-only responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<CpuCount>,
    /// Fixed vCPU capacity. Zero indicates a legacy disk-only response.
    #[serde(default, skip_serializing_if = "is_zero_capacity")]
    pub max_cpus: u8,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct MemoryResizeState {
    pub(crate) shim: crate::util::PidRecord,
    pub(crate) baseline_bytes: u64,
    pub(crate) completed_mib: u32,
    pub(crate) pending_mib: Option<u32>,
}

/// Read-only projection of `$.memory_resize` deserialized onto `BoxState` so
/// `BoxInfo::new` reflects online memory resize without an extra DB query.
/// Never serialized back from `BoxState` (`BoxStore::write_state` preserves
/// the full `$.memory_resize` blob in SQLite).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct MemoryResizeSummary {
    pub(crate) completed_mib: u32,
}

#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
impl BoxResources {
    pub(crate) fn disk_only(disk_size_gb: u64) -> Self {
        Self {
            disk_size_gb,
            cpus: None,
            max_cpus: 0,
            memory_mib: None,
            requested_memory_mib: None,
            plugged_hotplug_memory_mib: None,
            pending_memory_mib: None,
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn from_disk(
        path: &std::path::Path,
        options: &crate::BoxOptions,
        state: &BoxState,
        engine: crate::vmm::VmmKind,
    ) -> boxlite_shared::BoxliteResult<Self> {
        let disk_size_gb = if path.exists() {
            crate::disk::Qcow2Helper::qcow2_virtual_size(path)?.div_ceil(1 << 30)
        } else {
            state
                .disk_size_gb
                .or(options.disk_size_gb)
                .unwrap_or(crate::runtime::constants::vm_defaults::DEFAULT_DISK_SIZE_GB)
        };
        Ok(Self {
            cpus: Some(state.cpu_allocation.unwrap_or(options.allocation()?)),
            max_cpus: options.native_cpu_ceiling(engine)?,
            ..Self::disk_only(disk_size_gb)
        })
    }
}

/// Dynamic box state (changes during lifecycle).
///
/// This is updated frequently and persisted to database.
/// State transitions are validated before applying.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoxState {
    /// Last applied runtime outbound policy. Creation options still determine
    /// whether the VM has a NIC; an override never adds or removes the device.
    #[serde(default)]
    pub outbound_policy: Option<crate::runtime::options::OutboundNetworkConfig>,
    /// Last completed resize disk target in GiB.
    #[serde(default)]
    pub disk_size_gb: Option<u64>,
    /// Last completed offline memory target in MiB (overrides boot RAM on next start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// Read-only projection of `$.memory_resize` for `BoxInfo` reporting.
    #[serde(default, skip_serializing)]
    pub(crate) memory_resize: Option<MemoryResizeSummary>,
    /// Fixed for the lifetime of the VM, including Runner reattachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_limits: Option<BootLimits>,
    /// Last completed CPU target.
    #[serde(default)]
    pub cpu_allocation: Option<CpuCount>,
    /// Current lifecycle status.
    pub status: BoxStatus,
    pub pid: Option<u32>,
    pub container_id: Option<ContainerID>,
    /// Last state change timestamp (UTC).
    pub last_updated: DateTime<Utc>,
    /// Lock ID for multiprocess-safe locking.
    ///
    /// Allocated when the box is first initialized (not at creation time).
    /// Used to retrieve the lock across process restarts.
    pub lock_id: Option<LockId>,
    /// Health status.
    #[serde(default)]
    pub health_status: HealthStatus,
    /// Human-readable reason the box entered `Failed` (or other terminal state).
    /// Set by `mark_failed`; cleared by `mark_stop` and successful transitions.
    /// Serde default keeps existing DB rows readable without migration.
    #[serde(default)]
    pub error_reason: Option<String>,
    /// How the container's init process ended (docker semantics), set once
    /// the runtime recorded it — its own code, or `128 + n` when a signal
    /// ended it, as stopping a box does. Serde default keeps existing DB rows
    /// readable without migration.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// When the box most recently entered [`BoxStatus::Running`] (docker's
    /// `State.StartedAt`).
    ///
    /// This is BoxLite's service-level start timestamp. It does not describe
    /// when the configured user task becomes ready, exits, or completes. The
    /// value survives stop the way docker keeps `StartedAt` on an exited
    /// container.
    ///
    /// **Invariant — a live PID in this row is always the one this timestamp
    /// describes.** A fresh lifecycle publishes its PID, `Running` state, and
    /// new timestamp atomically in `BoxImpl::init_live_state`. Recovery may also
    /// adopt a PID this row never published ([`Self::adopt_recovered_shim`]);
    /// that path clears the timestamp because its start time is unknown. The
    /// lifecycle-ending writes ([`Self::mark_stop`], [`Self::mark_failed`],
    /// [`Self::reset_for_reboot`]) instead clear only the PID and preserve
    /// `Some(t)` — read that as "the run that just ended entered Running at t",
    /// never as "something is running". Readers therefore interpret the
    /// timestamp together with the lifecycle state from the same snapshot.
    ///
    /// Serde default keeps existing DB rows readable without migration.
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    /// What the box's image reference resolved to when its disk was built.
    /// `None` for a box booted from a local rootfs path, for one imported from
    /// an archive (which does not carry it), and for one whose disk was built
    /// before this was recorded. A clone inherits its source's.
    ///
    /// Written by the start that builds the disk and by no other. A restart
    /// keeps the disk but reads the image again by reference, and a moving tag
    /// may by then resolve to a different build than the disk was made from.
    ///
    /// Serde default keeps existing DB rows readable without migration.
    #[serde(default)]
    pub resolved_image: Option<crate::images::ResolvedImage>,
    /// Whether the next start should restore staged VM checkpoint state.
    /// Cleared atomically by `BoxStore::consume_memory_restore` before the
    /// shim reads its launch configuration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_memory_restore: bool,
    /// Expected presence of `checkpoint/guest-rootfs.ext4` for a pending
    /// full memory restore (`Some(true)` for disk-backed archives, `Some(false)`
    /// for diskless initramfs archives). `None` indicates legacy rows created
    /// before this field existed, which default to expecting `guest-rootfs.ext4`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_memory_restore_guest_rootfs: Option<bool>,
    /// Persisted before launching an app-snapshot restore shim so crash recovery
    /// stops and fences an uncommitted shim instead of adopting it as `Running`
    /// if the process crashes before `commit_built_box` saves `Running + started_at`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_app_restore: bool,
    /// Whether the container disk has been initialized in this box or supplied
    /// by clone or import. `None` indicates legacy rows created before this
    /// flag existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rootfs_initialized: Option<bool>,
    /// Active VM guest-rootfs (`vdb`) topology for the current `Running` run:
    /// `Some(true)` when mounted as a disk, `Some(false)` for diskless initramfs.
    /// `None` when not running or on legacy rows without recorded topology.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_guest_rootfs: Option<bool>,
}

/// Health status of a box.
///
/// Tracks the current health state and consecutive failure count.
/// Similar to Docker's health check status.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    /// Current health state.
    pub state: HealthState,
    /// Consecutive health check failures.
    pub failures: u32,
    /// Last health check timestamp.
    pub last_check: Option<DateTime<Utc>>,
}

impl HealthStatus {
    /// Create a new health status with no health check configured.
    pub fn new() -> Self {
        Self {
            state: HealthState::None,
            failures: 0,
            last_check: None,
        }
    }

    /// Initialize health status (called when box starts with health check configured).
    pub fn init(&mut self) {
        self.state = HealthState::Starting;
        self.failures = 0;
        self.last_check = Some(Utc::now());
    }

    /// Update health status after a successful check.
    pub fn mark_success(&mut self) {
        self.state = HealthState::Healthy;
        self.failures = 0;
        self.last_check = Some(Utc::now());
    }

    /// Update health status after a failed check.
    /// Returns true if the box should be marked unhealthy.
    pub fn mark_failure(&mut self, retries: u32) -> bool {
        self.failures += 1;
        self.last_check = Some(Utc::now());

        if self.failures >= retries {
            self.state = HealthState::Unhealthy;
            return true;
        }
        false
    }

    /// Clear health status (called when box stops).
    pub fn clear(&mut self) {
        self.state = HealthState::None;
        self.failures = 0;
        self.last_check = None;
    }
}

impl Default for HealthStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// Health state of a box.
///
/// Docker-compatible health states:
/// - None: No health check configured
/// - Starting: Within start_period, not yet checked
/// - Healthy: Last health check passed
/// - Unhealthy: Failed `retries` consecutive checks
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HealthState {
    /// No health check configured.
    None,
    /// Within start_period, not yet checked.
    Starting,
    /// Last health check passed.
    Healthy,
    /// Failed retries consecutive checks.
    Unhealthy,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct BootLimits {
    pub cpus: u8,
    pub memory_mib: u32,
}

impl BootLimits {
    pub(crate) fn apply(
        self,
        options: &mut crate::BoxOptions,
        current_mib: u32,
    ) -> BoxliteResult<()> {
        if self.cpus > 0 {
            options.max_cpus = Some(self.cpus.min(64).max(options.allocation()?.vcpus()));
        }
        if self.memory_mib > 0 {
            options.advanced.boot_memory_limit_mib = Some(self.memory_mib.max(current_mib));
        }
        Ok(())
    }
}

impl BoxState {
    /// Resolve the effective memory allocation in MiB (online resize > offline override > config > default).
    pub(crate) fn effective_memory_mib(&self, configured: Option<u32>) -> u32 {
        self.memory_resize
            .map(|m| m.completed_mib)
            .or(self.memory_mib)
            .or(configured)
            .unwrap_or(crate::runtime::constants::vm_defaults::DEFAULT_MEMORY_MIB)
    }

    /// Apply any persisted offline memory override to boot options.
    pub(crate) fn apply_memory_override(&self, options: &mut crate::BoxOptions) {
        if let Some(memory_mib) = self.memory_mib {
            options.memory_mib = Some(memory_mib);
        }
    }

    /// Resolve the ceiling before replacing the initial allocation.
    pub(crate) fn apply_cpu_allocation(
        &self,
        options: &mut crate::BoxOptions,
        engine: crate::vmm::VmmKind,
    ) -> BoxliteResult<()> {
        if let Some(cpu) = self.cpu_allocation {
            let ceiling = options.native_cpu_ceiling(engine)?;
            options.max_cpus = Some(ceiling.max(cpu.vcpus()).min(64));
            options.cpus = Some(cpu.cores());
        }
        Ok(())
    }

    /// Create initial state for a new box.
    /// Box starts in Configured status (persisted, no VM yet).
    pub fn new() -> Self {
        Self {
            status: BoxStatus::Configured,
            outbound_policy: None,
            disk_size_gb: None,
            memory_mib: None,
            memory_resize: None,
            boot_limits: None,
            cpu_allocation: None,
            pid: None,
            container_id: None,
            last_updated: Utc::now(),
            lock_id: None,
            health_status: HealthStatus::new(),
            error_reason: None,
            exit_code: None,
            started_at: None,
            resolved_image: None,
            pending_memory_restore: false,
            pending_memory_restore_guest_rootfs: None,
            pending_app_restore: false,
            rootfs_initialized: Some(false),
            active_guest_rootfs: None,
        }
    }

    /// Record what the box's disk was built from, as reported by the start that
    /// built it. `None` — a start that reused the disk — leaves the record alone;
    /// a rebuilt disk replaces it.
    pub(crate) fn record_resolved_image(
        &mut self,
        built_from: Option<crate::images::ResolvedImage>,
    ) {
        if let Some(resolved) = built_from {
            self.resolved_image = Some(resolved);
        }
    }

    /// Record when this box enters [`BoxStatus::Running`].
    pub fn mark_started(&mut self) {
        let now = Utc::now();
        self.started_at = Some(now);
        self.rootfs_initialized = Some(true);
        self.last_updated = now;
    }

    /// Adopt a live shim that recovery found on disk.
    ///
    /// Recovery can find a live PID that this row did not publish with its
    /// matching Running transition—for example, when a crash occurs between the
    /// shim writing its PID file and this row being saved. A `started_at` written
    /// for the PID we are replacing cannot describe the adopted one, so recovery
    /// clears it, and clears `pending_memory_restore` because the restored shim
    /// is already running so later stop/start cold restarts normally.
    pub fn adopt_recovered_shim(&mut self, pid: u32) {
        if self.pid != Some(pid) {
            self.started_at = None;
            self.active_guest_rootfs = None;
        }
        self.pending_memory_restore = false;
        self.pending_memory_restore_guest_rootfs = None;
        self.pending_app_restore = false;
        self.set_pid(Some(pid));
        self.set_status(BoxStatus::Running);
    }

    /// Set lock ID and update timestamp.
    pub fn set_lock_id(&mut self, lock_id: LockId) {
        self.lock_id = Some(lock_id);
        self.last_updated = Utc::now();
    }

    /// Attempt state transition with validation.
    ///
    /// Returns error if the transition is not valid.
    pub fn transition_to(&mut self, new_status: BoxStatus) -> BoxliteResult<()> {
        if !self.status.can_transition_to(new_status) {
            return Err(BoxliteError::InvalidState(format!(
                "Cannot transition from {} to {}",
                self.status, new_status
            )));
        }

        self.force_status(new_status);
        Ok(())
    }

    /// Force set status without validation (for recovery/internal use).
    pub fn force_status(&mut self, status: BoxStatus) {
        self.status = status;
        if !status.is_active() {
            self.active_guest_rootfs = None;
        }
        self.last_updated = Utc::now();
    }

    /// Set status directly (alias for force_status, used by manager).
    pub fn set_status(&mut self, status: BoxStatus) {
        self.force_status(status);
    }

    /// Set PID and update timestamp.
    pub fn set_pid(&mut self, pid: Option<u32>) {
        if pid.is_none() || self.pid != pid {
            self.active_guest_rootfs = None;
        }
        self.pid = pid;
        self.last_updated = Utc::now();
    }

    /// Mark box as crashed (sets status to Stopped since VM is no longer running).
    ///
    /// In our simplified state model, crashed VMs become Stopped
    /// since the rootfs is preserved and can be restarted.
    /// PID is cleared since the process is no longer alive.
    pub fn mark_stop(&mut self) {
        self.status = BoxStatus::Stopped;
        self.pid = None;
        self.active_guest_rootfs = None;
        self.last_updated = Utc::now();
    }

    /// Mark the box as Failed with the captured init/runtime error.
    ///
    /// Called from `CleanupGuard::drop`, so this must not panic — using
    /// direct field assignment (mirrors `mark_stop`) instead of
    /// `transition_to` (which would fail-loud on an unexpected source state
    /// and panic during unwinding). `health_status` is preserved on purpose:
    /// the last health snapshot is forensic context for whoever investigates
    /// the failure.
    pub fn mark_failed(&mut self, reason: &str) {
        self.status = BoxStatus::Failed;
        self.error_reason = Some(reason.to_string());
        self.pid = None;
        self.active_guest_rootfs = None;
        self.last_updated = Utc::now();
    }

    /// Reset state after system reboot.
    ///
    /// Active boxes (Running or Paused) become Stopped since VM rootfs is preserved.
    /// PID is cleared since all processes are gone after reboot.
    pub fn reset_for_reboot(&mut self) {
        if self.status.is_active() {
            self.status = BoxStatus::Stopped;
        }
        self.pid = None;
        self.active_guest_rootfs = None;
        self.last_updated = Utc::now();
    }

    /// Initialize health status (called when box starts with health check configured).
    pub fn init_health_status(&mut self) {
        self.health_status.init();
        self.last_updated = Utc::now();
    }

    /// Update health status after a successful check.
    pub fn mark_health_check_success(&mut self) {
        self.health_status.mark_success();
        self.last_updated = Utc::now();
    }

    /// Update health status after a failed check.
    /// Returns true if the box should be marked unhealthy.
    pub fn mark_health_check_failure(&mut self, retries: u32) -> bool {
        let became_unhealthy = self.health_status.mark_failure(retries);
        self.last_updated = Utc::now();
        became_unhealthy
    }

    /// Clear health status (called when box stops).
    pub fn clear_health_status(&mut self) {
        self.health_status.clear();
        self.last_updated = Utc::now();
    }
}

impl Default for BoxState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn resize_boot_limits_preserve_allocation_and_align_hotplug() {
        let mut opts = crate::BoxOptions {
            cpus: Some(2.0),
            memory_mib: Some(512),
            ..Default::default()
        };
        for (cpus, memory_mib, expected) in [
            (16, 32768, (16, 32256)),
            (1, 1024, (2, 1536)),
            (4, 2112, (4, 1536)),
        ] {
            BootLimits { cpus, memory_mib }
                .apply(&mut opts, 2048)
                .unwrap();
            assert_eq!(
                (
                    opts.max_cpus.unwrap(),
                    opts.native_hotplug_mib(crate::vmm::VmmKind::Native)
                ),
                expected
            );
            assert_eq!((opts.cpus, opts.memory_mib), (Some(2.0), Some(512)));
        }
    }

    #[test]
    fn test_status_is_active() {
        assert!(!BoxStatus::Configured.is_active());
        assert!(BoxStatus::Running.is_active());
        assert!(!BoxStatus::Stopping.is_active());
        assert!(!BoxStatus::Stopped.is_active());
        assert!(BoxStatus::Paused.is_active());
        assert!(!BoxStatus::Unknown.is_active());
    }

    #[test]
    fn test_status_is_configured() {
        assert!(BoxStatus::Configured.is_configured());
        assert!(!BoxStatus::Running.is_configured());
        assert!(!BoxStatus::Stopped.is_configured());
    }

    #[test]
    fn test_status_is_paused() {
        assert!(BoxStatus::Paused.is_paused());
        assert!(!BoxStatus::Running.is_paused());
        assert!(!BoxStatus::Stopped.is_paused());
    }

    #[test]
    fn test_status_can_start() {
        assert!(BoxStatus::Configured.can_start());
        assert!(!BoxStatus::Running.can_start());
        assert!(!BoxStatus::Stopping.can_start());
        assert!(BoxStatus::Stopped.can_start());
        assert!(!BoxStatus::Paused.can_start());
        assert!(!BoxStatus::Unknown.can_start());
    }

    #[test]
    fn test_status_can_stop() {
        assert!(!BoxStatus::Configured.can_stop());
        assert!(BoxStatus::Running.can_stop());
        assert!(!BoxStatus::Stopping.can_stop());
        assert!(!BoxStatus::Stopped.can_stop());
        assert!(BoxStatus::Paused.can_stop());
        assert!(!BoxStatus::Unknown.can_stop());
    }

    #[test]
    fn test_status_can_exec() {
        assert!(BoxStatus::Configured.can_exec());
        assert!(BoxStatus::Running.can_exec());

        // Stopped stays exec-able at the *status* level: the cloud stops idle
        // boxes on a reaper and revives them on the next SDK call, which goes
        // straight to /exec and never calls start. Whether that implicit restart
        // is safe depends on what init is, which a status cannot know — see
        // BoxImpl::ensure_usable_without_rerunning_main.
        assert!(BoxStatus::Stopped.can_exec());

        assert!(!BoxStatus::Stopping.can_exec());
        assert!(!BoxStatus::Paused.can_exec());
        assert!(!BoxStatus::Unknown.can_exec());
    }

    #[test]
    fn test_valid_transitions() {
        // Configured transitions
        assert!(BoxStatus::Configured.can_transition_to(BoxStatus::Running));
        assert!(BoxStatus::Configured.can_transition_to(BoxStatus::Stopped));
        assert!(!BoxStatus::Configured.can_transition_to(BoxStatus::Stopping));

        // Running transitions
        assert!(BoxStatus::Running.can_transition_to(BoxStatus::Stopping));
        assert!(BoxStatus::Running.can_transition_to(BoxStatus::Stopped));
        assert!(BoxStatus::Running.can_transition_to(BoxStatus::Paused));
        assert!(!BoxStatus::Running.can_transition_to(BoxStatus::Configured));

        // Stopping transitions
        assert!(BoxStatus::Stopping.can_transition_to(BoxStatus::Stopped));
        assert!(!BoxStatus::Stopping.can_transition_to(BoxStatus::Running));

        // Stopped transitions
        assert!(BoxStatus::Stopped.can_transition_to(BoxStatus::Running));
        assert!(!BoxStatus::Stopped.can_transition_to(BoxStatus::Configured));
        assert!(!BoxStatus::Stopped.can_transition_to(BoxStatus::Stopping));
        assert!(!BoxStatus::Stopped.can_transition_to(BoxStatus::Paused));

        // Paused transitions
        assert!(BoxStatus::Paused.can_transition_to(BoxStatus::Running));
        assert!(BoxStatus::Paused.can_transition_to(BoxStatus::Stopped));
        assert!(!BoxStatus::Paused.can_transition_to(BoxStatus::Configured));

        // Unknown can go anywhere (recovery)
        assert!(BoxStatus::Unknown.can_transition_to(BoxStatus::Configured));
        assert!(BoxStatus::Unknown.can_transition_to(BoxStatus::Running));
        assert!(BoxStatus::Unknown.can_transition_to(BoxStatus::Stopped));
        assert!(BoxStatus::Unknown.can_transition_to(BoxStatus::Paused));
    }

    #[test]
    fn test_state_transition() {
        let mut state = BoxState::new();
        assert_eq!(state.status, BoxStatus::Configured);

        assert!(state.transition_to(BoxStatus::Running).is_ok());
        assert_eq!(state.status, BoxStatus::Running);

        // Running → Paused
        assert!(state.transition_to(BoxStatus::Paused).is_ok());
        assert_eq!(state.status, BoxStatus::Paused);

        // Paused → Running
        assert!(state.transition_to(BoxStatus::Running).is_ok());
        assert_eq!(state.status, BoxStatus::Running);

        assert!(state.transition_to(BoxStatus::Stopping).is_ok());
        assert!(state.transition_to(BoxStatus::Stopped).is_ok());
        assert!(state.transition_to(BoxStatus::Running).is_ok());
    }

    #[test]
    fn test_invalid_transition() {
        let mut state = BoxState::new();
        state.status = BoxStatus::Configured;

        let result = state.transition_to(BoxStatus::Stopping);
        assert!(result.is_err());
        assert_eq!(state.status, BoxStatus::Configured);
    }

    #[test]
    fn test_reset_for_reboot() {
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(12345);
        state.reset_for_reboot();
        assert_eq!(state.status, BoxStatus::Stopped);
        assert_eq!(state.pid, None);
    }

    #[test]
    fn active_guest_rootfs_clears_across_shim_and_status_transitions() {
        let mut state = BoxState::new();
        state.set_pid(Some(100));
        state.set_status(BoxStatus::Running);
        state.active_guest_rootfs = Some(true);

        // Same-PID adopt retains topology.
        state.adopt_recovered_shim(100);
        assert_eq!(state.active_guest_rootfs, Some(true));

        // Different-PID adopt clears stale topology.
        state.adopt_recovered_shim(200);
        assert_eq!(state.active_guest_rootfs, None);

        // Direct set_status(Stopped) clears topology.
        state.active_guest_rootfs = Some(true);
        state.set_status(BoxStatus::Stopped);
        assert_eq!(state.active_guest_rootfs, None);

        // transition_to(Stopped) also clears topology via force_status.
        state.set_status(BoxStatus::Running);
        state.active_guest_rootfs = Some(true);
        state.transition_to(BoxStatus::Stopped).unwrap();
        assert_eq!(state.active_guest_rootfs, None);

        // Direct set_pid(None) or set_pid(Some(other)) clears topology.
        state.set_status(BoxStatus::Running);
        state.set_pid(Some(300));
        state.active_guest_rootfs = Some(false);
        state.set_pid(Some(300));
        assert_eq!(state.active_guest_rootfs, Some(false));
        state.set_pid(Some(301));
        assert_eq!(state.active_guest_rootfs, None);
        state.active_guest_rootfs = Some(true);
        state.set_pid(None);
        assert_eq!(state.active_guest_rootfs, None);
    }

    #[test]
    fn test_reset_for_reboot_paused() {
        let mut state = BoxState::new();
        state.status = BoxStatus::Paused;
        state.pid = Some(12345);
        state.reset_for_reboot();
        assert_eq!(state.status, BoxStatus::Stopped);
        assert_eq!(state.pid, None);
    }

    #[test]
    fn test_reset_for_reboot_stopped() {
        let mut state = BoxState::new();
        state.status = BoxStatus::Stopped;
        state.reset_for_reboot();
        assert_eq!(state.status, BoxStatus::Stopped);
    }

    #[test]
    fn test_reset_for_reboot_configured() {
        let mut state = BoxState::new();
        assert_eq!(state.status, BoxStatus::Configured);
        state.reset_for_reboot();
        assert_eq!(state.status, BoxStatus::Configured);
    }

    #[test]
    fn test_status_as_str() {
        assert_eq!(BoxStatus::Unknown.as_str(), "unknown");
        assert_eq!(BoxStatus::Configured.as_str(), "configured");
        assert_eq!(BoxStatus::Running.as_str(), "running");
        assert_eq!(BoxStatus::Stopping.as_str(), "stopping");
        assert_eq!(BoxStatus::Stopped.as_str(), "stopped");
        assert_eq!(BoxStatus::Paused.as_str(), "paused");
        assert_eq!(BoxStatus::Failed.as_str(), "failed");
    }

    #[test]
    fn test_status_from_str() {
        assert_eq!("unknown".parse(), Ok(BoxStatus::Unknown));
        assert_eq!("configured".parse(), Ok(BoxStatus::Configured));
        assert_eq!("starting".parse(), Ok(BoxStatus::Configured));
        assert_eq!("running".parse(), Ok(BoxStatus::Running));
        assert_eq!("stopping".parse(), Ok(BoxStatus::Stopping));
        assert_eq!("stopped".parse(), Ok(BoxStatus::Stopped));
        assert_eq!("paused".parse(), Ok(BoxStatus::Paused));
        assert_eq!("failed".parse(), Ok(BoxStatus::Failed));
        // Legacy transient statuses map to Stopped
        assert_eq!("snapshotting".parse(), Ok(BoxStatus::Stopped));
        assert_eq!("restoring".parse(), Ok(BoxStatus::Stopped));
        assert_eq!("exporting".parse(), Ok(BoxStatus::Stopped));
        assert_eq!("cloning".parse(), Ok(BoxStatus::Stopped));
        assert!("invalid".parse::<BoxStatus>().is_err());
    }

    // ========================================================================
    // BoxStatus::Failed — added for "preserve record on init failure" feature
    // ========================================================================

    #[test]
    fn test_status_failed_can_start() {
        // Failed boxes are retryable by the control-plane.
        assert!(BoxStatus::Failed.can_start());
    }

    #[test]
    fn test_status_failed_can_remove() {
        // Failed boxes must be removable so DESTROY_SANDBOX can clean up.
        assert!(BoxStatus::Failed.can_remove());
    }

    #[test]
    fn test_status_failed_not_active() {
        assert!(!BoxStatus::Failed.is_active());
        assert!(!BoxStatus::Failed.is_running());
    }

    #[test]
    fn test_transitions_into_failed() {
        // The four canonical paths that land in Failed.
        assert!(BoxStatus::Configured.can_transition_to(BoxStatus::Failed));
        assert!(BoxStatus::Running.can_transition_to(BoxStatus::Failed));
        assert!(BoxStatus::Stopping.can_transition_to(BoxStatus::Failed));
        assert!(BoxStatus::Stopped.can_transition_to(BoxStatus::Failed));
    }

    #[test]
    fn test_transitions_out_of_failed() {
        // Retry, manual reset, recovery — all valid.
        assert!(BoxStatus::Failed.can_transition_to(BoxStatus::Running));
        assert!(BoxStatus::Failed.can_transition_to(BoxStatus::Stopped));
        assert!(BoxStatus::Failed.can_transition_to(BoxStatus::Unknown));
        // But Failed cannot bounce back into transient/active states by itself.
        assert!(!BoxStatus::Failed.can_transition_to(BoxStatus::Stopping));
        assert!(!BoxStatus::Failed.can_transition_to(BoxStatus::Paused));
        assert!(!BoxStatus::Failed.can_transition_to(BoxStatus::Configured));
    }

    #[test]
    fn test_box_state_new_has_no_error_reason() {
        let state = BoxState::new();
        assert!(state.error_reason.is_none());
    }

    #[test]
    fn test_box_state_serde_roundtrip_with_legacy_json_missing_error_reason() {
        // Old DB rows don't have `error_reason` — must still deserialize.
        let legacy = r#"{
            "status":"running",
            "pid":null,
            "container_id":null,
            "last_updated":"2026-05-13T23:37:57.965434066Z",
            "lock_id":null,
            "health_status":{"state":"None","failures":0,"last_check":null}
        }"#;
        let state: BoxState = serde_json::from_str(legacy).expect("legacy row deserializes");
        assert_eq!(state.status, BoxStatus::Running);
        assert!(state.error_reason.is_none());
    }

    /// The resolved image is a fact about the box's disk, so it has to come
    /// back when the box is reloaded — `list_info` builds from these rows — and
    /// a row written before the field existed has to load without it.
    #[test]
    fn box_state_persists_the_resolved_image() {
        let mut state = BoxState::new();
        state.resolved_image = Some(crate::images::ResolvedImage {
            manifest_digest:
                "sha256:0a7ed0d449b9318548e66674610d757de19b7645759f74b587b610b59d6b43fd"
                    .to_string(),
            total_layer_size: 3_974_501,
        });

        let json = serde_json::to_string(&state).unwrap();
        let reloaded: BoxState = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded.resolved_image, state.resolved_image);

        let legacy = r#"{
            "status":"stopped",
            "pid":null,
            "container_id":null,
            "last_updated":"2026-05-13T23:37:57.965434066Z",
            "lock_id":null
        }"#;
        let state: BoxState = serde_json::from_str(legacy).expect("legacy row deserializes");
        assert!(state.resolved_image.is_none());
    }

    #[test]
    fn a_start_that_reused_the_disk_keeps_the_record() {
        let built = |digest: &str| crate::images::ResolvedImage {
            manifest_digest: digest.to_string(),
            total_layer_size: 1,
        };
        let mut state = BoxState::new();

        state.record_resolved_image(Some(built("sha256:first")));
        state.record_resolved_image(None);
        assert_eq!(state.resolved_image, Some(built("sha256:first")));

        state.record_resolved_image(Some(built("sha256:rebuilt")));
        assert_eq!(state.resolved_image, Some(built("sha256:rebuilt")));
    }

    #[test]
    fn test_mark_failed_sets_status_reason_clears_pid() {
        let mut state = BoxState::new();
        state.status = BoxStatus::Running;
        state.pid = Some(42);
        state.mark_failed("timeout after 30s");
        assert_eq!(state.status, BoxStatus::Failed);
        assert_eq!(state.error_reason.as_deref(), Some("timeout after 30s"));
        assert_eq!(state.pid, None);
    }

    #[test]
    fn test_mark_failed_preserves_health_status_for_forensics() {
        // The last health snapshot is forensic context, not cleared by Failed.
        let mut state = BoxState::new();
        state.health_status.mark_success();
        state.mark_failed("vmm_spawn error");
        assert_eq!(state.health_status.state, HealthState::Healthy);
    }

    // ========================================================================
    // HealthStatus Tests
    // ========================================================================

    #[test]
    fn test_health_status_new() {
        let status = HealthStatus::new();
        assert_eq!(status.state, HealthState::None);
        assert_eq!(status.failures, 0);
        assert!(status.last_check.is_none());
    }

    #[test]
    fn test_health_status_init() {
        let mut status = HealthStatus::new();
        status.init();

        assert_eq!(status.state, HealthState::Starting);
        assert_eq!(status.failures, 0);
        assert!(status.last_check.is_some());

        // Verify timestamp is recent (within last second)
        let elapsed = Utc::now() - status.last_check.unwrap();
        assert!(elapsed.num_seconds() <= 1);
    }

    #[test]
    fn test_health_status_mark_success() {
        let mut status = HealthStatus::new();
        status.init();

        // After success, should be Healthy with zero failures
        status.mark_success();

        assert_eq!(status.state, HealthState::Healthy);
        assert_eq!(status.failures, 0);
        assert!(status.last_check.is_some());
    }

    #[test]
    fn test_health_status_mark_failure_within_retries() {
        let mut status = HealthStatus::new();
        status.init();
        status.mark_success(); // Transition to Healthy first

        // First failure (retries=3)
        let became_unhealthy = status.mark_failure(3);

        assert!(!became_unhealthy);
        assert_eq!(status.state, HealthState::Healthy); // Still healthy
        assert_eq!(status.failures, 1);
    }

    #[test]
    fn test_health_status_mark_failure_at_threshold() {
        let mut status = HealthStatus::new();
        status.mark_success(); // Start from Healthy state

        // Failures up to threshold (retries=3)
        assert!(!status.mark_failure(3)); // failure 1
        assert_eq!(status.failures, 1);

        assert!(!status.mark_failure(3)); // failure 2
        assert_eq!(status.failures, 2);

        let became_unhealthy = status.mark_failure(3); // failure 3
        assert!(became_unhealthy);
        assert_eq!(status.state, HealthState::Unhealthy);
        assert_eq!(status.failures, 3);
    }

    #[test]
    fn test_health_status_mark_failure_exceeds_threshold() {
        let mut status = HealthStatus::new();
        status.mark_success();

        // Exceed threshold (retries=3, but fail 4 times)
        status.mark_failure(3); // failure 1
        status.mark_failure(3); // failure 2
        status.mark_failure(3); // failure 3 → becomes unhealthy
        status.mark_failure(3); // failure 4 → already unhealthy

        assert_eq!(status.state, HealthState::Unhealthy);
        assert_eq!(status.failures, 4);
    }

    #[test]
    fn test_health_status_zero_retries() {
        let mut status = HealthStatus::new();
        status.init();

        // With retries=0, first failure should mark unhealthy immediately
        let became_unhealthy = status.mark_failure(0);
        assert!(became_unhealthy);
        assert_eq!(status.state, HealthState::Unhealthy);
        assert_eq!(status.failures, 1);
    }

    #[test]
    fn test_health_status_one_retry() {
        let mut status = HealthStatus::new();
        status.mark_success();

        // With retries=1, first failure marks unhealthy
        let became_unhealthy = status.mark_failure(1);
        assert!(became_unhealthy);
        assert_eq!(status.state, HealthState::Unhealthy);
        assert_eq!(status.failures, 1);
    }

    #[test]
    fn test_health_status_clear() {
        let mut status = HealthStatus::new();
        status.init();
        status.mark_success();

        // Clear should reset to initial state
        status.clear();

        assert_eq!(status.state, HealthState::None);
        assert_eq!(status.failures, 0);
        assert!(status.last_check.is_none());
    }

    #[test]
    fn test_health_status_recovery_after_failure() {
        let mut status = HealthStatus::new();
        status.mark_success();

        // Fail twice (below threshold of 3)
        status.mark_failure(3);
        status.mark_failure(3);
        assert_eq!(status.failures, 2);
        assert_eq!(status.state, HealthState::Healthy);

        // Successful check resets failures
        status.mark_success();
        assert_eq!(status.failures, 0);
        assert_eq!(status.state, HealthState::Healthy);

        // New failures start from 0 again
        status.mark_failure(3);
        assert_eq!(status.failures, 1);
        assert_eq!(status.state, HealthState::Healthy);
    }

    #[test]
    fn test_health_status_full_lifecycle() {
        let mut status = HealthStatus::new();

        // 1. Initial state
        assert_eq!(status.state, HealthState::None);

        // 2. Box starts with health check
        status.init();
        assert_eq!(status.state, HealthState::Starting);

        // 3. First successful check
        status.mark_success();
        assert_eq!(status.state, HealthState::Healthy);

        // 4. Health check fails (but within retries)
        status.mark_failure(3);
        assert_eq!(status.state, HealthState::Healthy);
        assert_eq!(status.failures, 1);

        // 5. More failures push it over threshold
        status.mark_failure(3);
        status.mark_failure(3);
        assert_eq!(status.state, HealthState::Unhealthy);
        assert_eq!(status.failures, 3);

        // 6. Box stops
        status.clear();
        assert_eq!(status.state, HealthState::None);
        assert_eq!(status.failures, 0);
    }

    #[test]
    fn test_health_status_default() {
        let status = HealthStatus::default();
        assert_eq!(status.state, HealthState::None);
        assert_eq!(status.failures, 0);
        assert!(status.last_check.is_none());
    }

    #[test]
    fn test_health_state_equality() {
        let status1 = HealthStatus::new();
        let status2 = HealthStatus::new();

        // Two new instances should be equal
        assert_eq!(status1, status2);

        // After different state changes, they should not be equal
        let mut status3 = HealthStatus::new();
        let mut status4 = HealthStatus::new();
        status3.init();
        status4.mark_success();

        assert_ne!(status3, status4);
        assert_eq!(status3.state, HealthState::Starting);
        assert_eq!(status4.state, HealthState::Healthy);
    }

    // ========================================================================
    // BoxState Health Check Integration Tests
    // ========================================================================

    #[test]
    fn test_box_state_init_health_status() {
        let mut state = BoxState::new();

        state.init_health_status();

        assert_eq!(state.health_status.state, HealthState::Starting);
        assert_eq!(state.health_status.failures, 0);
        assert!(state.health_status.last_check.is_some());
        assert!(state.last_updated > Utc::now() - chrono::Duration::seconds(1));
    }

    #[test]
    fn test_box_state_mark_health_check_success() {
        let mut state = BoxState::new();
        state.init_health_status();

        state.mark_health_check_success();

        assert_eq!(state.health_status.state, HealthState::Healthy);
        assert_eq!(state.health_status.failures, 0);
    }

    #[test]
    fn test_box_state_mark_health_check_failure() {
        let mut state = BoxState::new();
        state.init_health_status();
        state.mark_health_check_success(); // Start from healthy

        // First failure (within retries)
        let should_mark_unhealthy = state.mark_health_check_failure(3);
        assert!(!should_mark_unhealthy);
        assert_eq!(state.health_status.failures, 1);

        // More failures to cross threshold
        state.mark_health_check_failure(3);
        let should_mark_unhealthy = state.mark_health_check_failure(3);

        assert!(should_mark_unhealthy);
        assert_eq!(state.health_status.state, HealthState::Unhealthy);
        assert_eq!(state.health_status.failures, 3);
    }

    #[test]
    fn test_box_state_clear_health_status() {
        let mut state = BoxState::new();
        state.init_health_status();
        state.mark_health_check_success();

        state.clear_health_status();

        assert_eq!(state.health_status.state, HealthState::None);
        assert_eq!(state.health_status.failures, 0);
        assert!(state.health_status.last_check.is_none());
    }

    #[test]
    fn test_box_state_new_has_default_health_status() {
        let state = BoxState::new();
        assert_eq!(state.health_status.state, HealthState::None);
        assert_eq!(state.health_status.failures, 0);
    }

    #[test]
    fn deserialize_box_state_without_health_status() {
        // JSON from before PR #266 (no health_status field).
        // Old database rows lack this field; serde(default) must fill it in.
        let old_json = r#"{
            "status": "configured",
            "pid": null,
            "container_id": null,
            "last_updated": "2026-02-26T00:00:00Z",
            "lock_id": null
        }"#;
        let state: BoxState = serde_json::from_str(old_json).unwrap();
        assert_eq!(state.status, BoxStatus::Configured);
        assert_eq!(state.health_status.state, HealthState::None);
        assert_eq!(state.health_status.failures, 0);
        assert!(state.health_status.last_check.is_none());
        assert!(
            state.started_at.is_none(),
            "a row written before this field existed cannot claim a Running transition"
        );
    }

    #[test]
    fn adopting_the_recorded_shim_keeps_started_at() {
        let mut state = BoxState::new();
        state.set_pid(Some(4242));
        state.mark_started();
        let recorded = state.started_at;

        state.adopt_recovered_shim(4242);

        assert_eq!(
            state.started_at, recorded,
            "recovery re-attaching the same shim must preserve its Running timestamp"
        );
        assert_eq!(state.status, BoxStatus::Running);
    }

    #[test]
    fn adopting_a_different_shim_voids_started_at() {
        // A crash between the shim writing its PID file and this row being
        // saved leaves recovery adopting a PID the row never published. The
        // timestamp describes the PID it was written with, so it cannot
        // survive that swap — every consumer reads the two as one fact.
        let mut state = BoxState::new();
        state.set_pid(Some(4242));
        state.mark_started();

        state.adopt_recovered_shim(4243);

        assert_eq!(state.pid, Some(4243));
        assert!(
            state.started_at.is_none(),
            "started_at for pid 4242 must not be read as evidence about pid 4243"
        );
    }

    /// The three ways a lifecycle ends all keep the timestamp, like docker's
    /// `StartedAt` on an exited container. With the PID cleared,
    /// `Some(started_at)` describes when the run that ended entered `Running`;
    /// it cannot be read as a live box.
    #[test]
    fn ending_a_lifecycle_keeps_started_at_and_drops_the_pid() {
        let ended = |end: fn(&mut BoxState)| {
            let mut state = BoxState::new();
            state.set_pid(Some(4242));
            state.set_status(BoxStatus::Running);
            state.mark_started();
            end(&mut state);
            state
        };

        for (name, state) in [
            ("mark_stop", ended(BoxState::mark_stop)),
            ("mark_failed", ended(|s| s.mark_failed("boom"))),
            ("reset_for_reboot", ended(BoxState::reset_for_reboot)),
        ] {
            assert!(
                state.started_at.is_some(),
                "{name} must keep when the run that just ended entered Running"
            );
            assert_eq!(
                state.pid, None,
                "{name} must drop the PID, or kept started_at would read as a live box"
            );
            assert!(
                !state.status.is_active(),
                "{name} must leave the box inactive"
            );
        }
    }
}
