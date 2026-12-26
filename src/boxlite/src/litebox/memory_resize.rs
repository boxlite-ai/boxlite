//! Online memory targets and durable reconciliation for a native Box.

use std::io;
use std::path::Path;
use std::time::Duration;

use boxlite_shared::{BoxliteError, BoxliteResult};

use super::BoxManager;
use super::box_impl::BoxImpl;
use super::config::BoxConfig;
use super::state::{BoxResources, MemoryResizeState};
use crate::portal::GuestSession;
use crate::runtime::constants::vm_defaults::DEFAULT_MEMORY_MIB;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{
    DEFAULT_MEMORY_CEILING_CAP_MIB, MEMORY_RESIZE_INCREMENT_MIB, default_hotplug_mib,
};
use crate::util::{PidFileReader, PidRecord};
use crate::vmm::{VmHandle, VmmError, VmmKind};

const MIB: u64 = 1 << 20;
const RESIZE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct MemorySample {
    requested_mib: u32,
    plugged_hotplug_mib: u32,
    retained_empty_mib: u32,
    guest_managed_bytes: u64,
}

impl MemorySample {
    fn populate(self, state: MemoryResizeState, resources: &mut BoxResources) {
        resources.memory_mib = Some(state.completed_mib);
        resources.requested_memory_mib = Some(self.requested_mib);
        resources.plugged_hotplug_memory_mib = Some(self.plugged_hotplug_mib);
        resources.pending_memory_mib = state.pending_mib;
    }
}

struct MemoryResize<'a> {
    manager: &'a BoxManager,
    config: &'a BoxConfig,
    container_id: &'a str,
    vm: &'a VmHandle,
    guest: &'a GuestSession,
    boot_mib: u32,
    ceiling_mib: u32,
    startup: bool,
}

impl<'a> MemoryResize<'a> {
    fn new(
        manager: &'a BoxManager,
        config: &'a BoxConfig,
        container_id: &'a str,
        vm: &'a VmHandle,
        guest: &'a GuestSession,
        startup: bool,
    ) -> Option<Self> {
        if config.engine_kind != VmmKind::Native {
            return None;
        }
        let boot_mib = config.options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
        let hotplug_mib = default_hotplug_mib(boot_mib);
        if hotplug_mib == 0 {
            return None;
        }
        Some(Self {
            manager,
            config,
            container_id,
            vm,
            guest,
            boot_mib,
            ceiling_mib: boot_mib + hotplug_mib,
            startup,
        })
    }

    fn added_mib(&self, target: u32) -> BoxliteResult<u32> {
        target
            .checked_sub(self.boot_mib)
            .filter(|added| {
                target <= self.ceiling_mib && added.is_multiple_of(MEMORY_RESIZE_INCREMENT_MIB)
            })
            .ok_or_else(|| {
                BoxliteError::InvalidArgument(format!(
                    "memory target {target} MiB must be between {} and {} MiB in {MEMORY_RESIZE_INCREMENT_MIB} MiB increments from boot RAM (default online resize ceiling: {} MiB)",
                    self.boot_mib, self.ceiling_mib, self.ceiling_mib
                ))
            })
    }

    async fn observe_vmm(&self) -> BoxliteResult<(u32, u32, u32)> {
        let vmm = self
            .vm
            .memory_status(RESIZE_TIMEOUT)
            .await
            .map_err(|error| memory_control_error(error, "unexpected VMM memory status"))?;
        let requested_mib = self
            .boot_mib
            .checked_add(vmm.requested_mib)
            .filter(|&total| total <= self.ceiling_mib)
            .ok_or_else(|| BoxliteError::Engine("invalid VMM memory target".into()))?;
        Ok((requested_mib, vmm.plugged_mib, vmm.retained_empty_mib))
    }

    async fn observe_with_guest_bytes(
        &self,
        guest_managed_bytes: u64,
    ) -> BoxliteResult<MemorySample> {
        let (requested_mib, plugged_hotplug_mib, retained_empty_mib) = self.observe_vmm().await?;
        Ok(MemorySample {
            requested_mib,
            plugged_hotplug_mib,
            retained_empty_mib,
            guest_managed_bytes,
        })
    }

    async fn observe(&self) -> BoxliteResult<MemorySample> {
        let (requested_mib, plugged_hotplug_mib, retained_empty_mib) = self.observe_vmm().await?;
        Ok(MemorySample {
            requested_mib,
            plugged_hotplug_mib,
            retained_empty_mib,
            guest_managed_bytes: self
                .guest
                .guest()
                .await?
                .managed_memory_bytes(false)
                .await?,
        })
    }

    fn save(&self, state: MemoryResizeState) -> BoxliteResult<()> {
        if self.startup {
            self.manager
                .save_memory_resize_for_startup(&self.config.id, state)
        } else {
            self.manager.save_memory_resize(&self.config.id, state)
        }
    }

    async fn complete(
        &self,
        state: &mut MemoryResizeState,
        target_mib: u32,
        observed: &MemorySample,
        update_container_limit: bool,
    ) -> BoxliteResult<bool> {
        if !converged(
            observed,
            target_mib,
            self.added_mib(target_mib)?,
            state.baseline_bytes,
        ) {
            return Ok(false);
        }
        if update_container_limit {
            self.guest
                .guest()
                .await?
                .set_container_memory_limit(self.container_id, u64::from(target_mib) << 20)
                .await?;
        }
        let completed = MemoryResizeState {
            completed_mib: target_mib,
            pending_mib: None,
            ..*state
        };
        self.save(completed).map_err(|error| {
            BoxliteError::Database(format!(
                "memory converged to {target_mib} MiB but completion could not be saved: {error}; retry the same target"
            ))
        })?;
        *state = completed;
        Ok(true)
    }

    async fn apply(
        &self,
        mut state: MemoryResizeState,
        target_mib: u32,
        update_container_limit: bool,
    ) -> BoxliteResult<(MemorySample, MemoryResizeState)> {
        let added = self.added_mib(target_mib)?;
        let mut observed = self.observe().await?;
        if let Some(pending) = state.pending_mib
            && pending != target_mib
            && !self
                .complete(&mut state, pending, &observed, update_container_limit)
                .await?
        {
            return Err(BoxliteError::InvalidState(format!(
                "memory resize to {pending} MiB remains pending; retry that target or stop the Box"
            )));
        }
        state.pending_mib = Some(target_mib);
        self.save(state)?;
        // A status read is ordered after earlier commands on the shim and VMM queues.
        // Reissue only if the requested target is absent or retained empty slots
        // still need VMM reclamation after that read.
        if observed.requested_mib != target_mib || observed.retained_empty_mib > 0 {
            self.publish_target(added).await?;
            observed = self.observe().await?;
        }
        while !self
            .complete(&mut state, target_mib, &observed, update_container_limit)
            .await?
        {
            tokio::time::sleep(POLL_INTERVAL).await;
            if observed.requested_mib == target_mib
                && observed.plugged_hotplug_mib == added
                && observed.retained_empty_mib > 0
            {
                self.publish_target(added).await?;
            }
            observed = self.observe().await?;
        }
        Ok((observed, state))
    }

    async fn publish_target(&self, added: u32) -> BoxliteResult<()> {
        self.vm
            .set_memory_target_mib(added, RESIZE_TIMEOUT)
            .await
            .map_err(|error| memory_control_error(error, "unexpected VMM memory resize reply"))
    }
}

fn memory_control_error(error: VmmError, unexpected_msg: &str) -> BoxliteError {
    match error {
        VmmError::Unsupported(reason) => BoxliteError::Unsupported(reason.into()),
        VmmError::Runtime(error) => error,
        VmmError::Io(error) if error.kind() == io::ErrorKind::TimedOut => {
            BoxliteError::Engine("shim memory control reply timed out".into())
        }
        VmmError::Io(error) if error.kind() == io::ErrorKind::InvalidData => {
            BoxliteError::Engine(format!("{unexpected_msg}: {error}"))
        }
        other => BoxliteError::Engine(format!("shim memory control failed: {other}")),
    }
}

fn converged(
    observed: &MemorySample,
    target_mib: u32,
    added_mib: u32,
    baseline_bytes: u64,
) -> bool {
    observed.requested_mib == target_mib
        && observed.plugged_hotplug_mib == added_mib
        && observed.retained_empty_mib == 0
        && observed.guest_managed_bytes.checked_sub(baseline_bytes)
            == Some(u64::from(added_mib) * MIB)
}

fn verified_shim(path: &Path) -> BoxliteResult<PidRecord> {
    PidFileReader::at(path)
        .verified_shim()
        .map(|record| record.identity())
        .ok_or_else(|| {
            BoxliteError::InvalidState("online memory resize requires a verified live shim".into())
        })
}

fn incomplete(target_mib: u32) -> BoxliteError {
    BoxliteError::Engine(format!(
        "memory resize to {target_mib} MiB is incomplete after 60 seconds; query resources or retry the target"
    ))
}

/// Initialize the baseline and restore the last complete target on a fresh boot.
///
/// Returns `Ok(Some(active_mib))` when online memory resize is active for this
/// boot (either `boot_mib` on first start or the restored `completed_mib` after
/// restart), or `Ok(None)` when online memory resize is not enabled or the
/// guest kernel does not support it and no prior resize needs restoration.
pub(super) async fn restore(
    manager: &BoxManager,
    config: &BoxConfig,
    layout: &BoxFilesystemLayout,
    vm: &VmHandle,
    guest: &GuestSession,
) -> BoxliteResult<Option<u32>> {
    let Some(resize) = MemoryResize::new(
        manager,
        config,
        config.container.id.as_str(),
        vm,
        guest,
        true,
    ) else {
        if config.engine_kind == VmmKind::Native {
            let boot_mib = config.options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
            if let Some(state) = manager.memory_resize_for_startup(&config.id)?
                && state.completed_mib != boot_mib
            {
                return Err(BoxliteError::InvalidState(format!(
                    "cannot restore persisted memory target {} MiB: boot RAM ({boot_mib} MiB) has no default hotplug headroom below the {DEFAULT_MEMORY_CEILING_CAP_MIB} MiB resize ceiling",
                    state.completed_mib
                )));
            }
        }
        return Ok(None);
    };
    let shim = verified_shim(&layout.pid_file_path())?;
    let old = manager.memory_resize_for_startup(&config.id)?;
    let completed_mib = old.map_or(resize.boot_mib, |state| state.completed_mib);
    if completed_mib != resize.boot_mib {
        resize.added_mib(completed_mib)?;
    }
    tokio::time::timeout(RESIZE_TIMEOUT, async {
        let baseline_bytes = match guest.guest().await?.managed_memory_bytes(true).await {
            Ok(bytes) => bytes,
            Err(BoxliteError::Unsupported(reason)) if completed_mib == resize.boot_mib => {
                tracing::debug!(
                    box_id = %config.id,
                    reason,
                    "online memory resize unavailable for guest kernel; skipping baseline capture"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let state = MemoryResizeState {
            shim,
            completed_mib,
            baseline_bytes,
            pending_mib: None,
        };
        // Check the shim and device even when there is no completed resize to restore.
        // Reuse the freshly captured baseline bytes instead of repeating the guest RPC.
        let observed = resize.observe_with_guest_bytes(baseline_bytes).await?;
        if !converged(&observed, resize.boot_mib, 0, baseline_bytes) {
            return Err(BoxliteError::Engine(
                "hotplug window is not empty on fresh boot".into(),
            ));
        }
        resize.save(state)?;
        if completed_mib != resize.boot_mib {
            resize.apply(state, completed_mib, false).await?;
        }
        Ok(Some(completed_mib))
    })
    .await
    .map_err(|_| incomplete(completed_mib))?
}

/// Adopt the live hotplug baseline after restoring a full memory checkpoint.
///
/// Returns `Ok(Some(active_mib))` when online memory resize is active on the
/// restored VM (where `active_mib` matches the VMM's requested total), or
/// `Ok(None)` when online memory resize is disabled or unsupported by the
/// restored guest kernel or VMM.
pub(super) async fn adopt_restored(
    manager: &BoxManager,
    config: &BoxConfig,
    layout: &BoxFilesystemLayout,
    vm: &VmHandle,
    guest: &GuestSession,
) -> BoxliteResult<Option<u32>> {
    let Some(resize) = MemoryResize::new(
        manager,
        config,
        config.container.id.as_str(),
        vm,
        guest,
        true,
    ) else {
        return Ok(None);
    };
    let shim = verified_shim(&layout.pid_file_path())?;
    tokio::time::timeout(RESIZE_TIMEOUT, async {
        if let Err(err) = guest.guest().await?.managed_memory_bytes(true).await {
            return match err {
                BoxliteError::Unsupported(reason) => {
                    tracing::debug!(
                        box_id = %config.id,
                        reason,
                        "online memory resize unavailable for restored guest kernel; skipping baseline adoption"
                    );
                    Ok(None)
                }
                err => Err(err),
            };
        }
        let observed = match resize.observe().await {
            Ok(observed) => observed,
            Err(BoxliteError::Unsupported(reason)) => {
                tracing::debug!(
                    box_id = %config.id,
                    reason,
                    "online memory resize unavailable for restored VMM; skipping baseline adoption"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let added_mib = resize.added_mib(observed.requested_mib)?;
        if observed.plugged_hotplug_mib != added_mib || observed.retained_empty_mib != 0 {
            return Err(BoxliteError::Engine(format!(
                "restored hotplug memory state is not converged (requested {} MiB, plugged {} MiB, retained empty {} MiB)",
                observed.requested_mib,
                observed.plugged_hotplug_mib,
                observed.retained_empty_mib
            )));
        }
        let added_bytes = u64::from(added_mib)
            .checked_mul(MIB)
            .ok_or_else(|| BoxliteError::Engine("invalid VMM hotplug memory size".into()))?;
        let baseline_bytes = observed
            .guest_managed_bytes
            .checked_sub(added_bytes)
            .ok_or_else(|| {
                BoxliteError::Engine(format!(
                    "restored guest managed memory ({} bytes) is smaller than plugged hotplug memory ({added_bytes} bytes)",
                    observed.guest_managed_bytes
                ))
            })?;
        let state = MemoryResizeState {
            shim,
            completed_mib: observed.requested_mib,
            baseline_bytes,
            pending_mib: None,
        };
        resize.save(state)?;
        Ok(Some(observed.requested_mib))
    })
    .await
    .map_err(|_| BoxliteError::Engine("memory status query timed out".into()))?
}

/// Reject full checkpoint export when online memory resize is pending or unconverged.
pub(super) async fn ensure_checkpoint_ready(
    manager: &BoxManager,
    config: &BoxConfig,
    vm: &VmHandle,
) -> BoxliteResult<()> {
    let state = manager.memory_resize(&config.id)?;
    if let Some(state) = &state
        && let Some(pending_mib) = state.pending_mib
    {
        return Err(BoxliteError::InvalidState(format!(
            "cannot export full checkpoint while memory resize to {pending_mib} MiB is pending; retry that target or stop the Box"
        )));
    }
    if config.engine_kind != VmmKind::Native {
        return Ok(());
    }
    let boot_mib = config.options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
    let hotplug_mib = default_hotplug_mib(boot_mib);
    if hotplug_mib == 0 {
        return Ok(());
    }
    let has_persisted_resize = state
        .as_ref()
        .is_some_and(|state| state.completed_mib != boot_mib);
    let ceiling_mib = boot_mib + hotplug_mib;
    let vmm = match vm.memory_status(RESIZE_TIMEOUT).await {
        Ok(status) => status,
        Err(VmmError::Unsupported(reason)) if !has_persisted_resize => {
            tracing::debug!(
                box_id = %config.id,
                reason,
                "online memory resize unavailable for VMM; allowing full checkpoint export"
            );
            return Ok(());
        }
        Err(VmmError::Unsupported(reason)) => {
            let completed_mib = state
                .as_ref()
                .expect("has_persisted_resize implies state exists")
                .completed_mib;
            return Err(BoxliteError::InvalidState(format!(
                "cannot export full checkpoint: persisted memory target {completed_mib} MiB differs from boot RAM {boot_mib} MiB while VMM reports memory control unsupported ({reason})"
            )));
        }
        Err(error) => {
            return Err(memory_control_error(error, "unexpected VMM memory status"));
        }
    };
    let total_mib = boot_mib
        .checked_add(vmm.requested_mib)
        .filter(|&total| {
            total <= ceiling_mib && vmm.requested_mib.is_multiple_of(MEMORY_RESIZE_INCREMENT_MIB)
        })
        .ok_or_else(|| {
            BoxliteError::InvalidState(format!(
                "cannot export full checkpoint with invalid VMM hotplug memory target ({} MiB above {boot_mib} MiB boot RAM, ceiling {ceiling_mib} MiB)",
                vmm.requested_mib
            ))
        })?;
    if vmm.plugged_mib != vmm.requested_mib || vmm.retained_empty_mib != 0 {
        return Err(BoxliteError::InvalidState(format!(
            "cannot export full checkpoint while hotplug memory is not converged (requested {total_mib} MiB, plugged {} MiB, retained empty {} MiB)",
            vmm.plugged_mib, vmm.retained_empty_mib
        )));
    }
    Ok(())
}

impl BoxImpl {
    pub(super) async fn resize_memory(
        &self,
        vm: &VmHandle,
        guest: &GuestSession,
        target: Option<u32>,
        resources: &mut BoxResources,
    ) -> BoxliteResult<()> {
        let Some(resize) = MemoryResize::new(
            &self.runtime.box_manager,
            &self.config,
            self.container_id(),
            vm,
            guest,
            false,
        ) else {
            return if target.is_some() {
                let boot_mib = self.config.options.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
                let message = if boot_mib >= DEFAULT_MEMORY_CEILING_CAP_MIB {
                    format!(
                        "online memory resize is unavailable: boot RAM ({boot_mib} MiB) is already at or above the {DEFAULT_MEMORY_CEILING_CAP_MIB} MiB default resize ceiling"
                    )
                } else {
                    format!(
                        "online memory resize is unavailable: boot RAM ({boot_mib} MiB) leaves less than {MEMORY_RESIZE_INCREMENT_MIB} MiB headroom below the {DEFAULT_MEMORY_CEILING_CAP_MIB} MiB default resize ceiling"
                    )
                };
                Err(BoxliteError::InvalidArgument(message))
            } else {
                Ok(())
            };
        };
        if let Some(target) = target {
            resize.added_mib(target)?;
        }
        let shim = verified_shim(&self.layout.pid_file_path())?;
        let deadline = tokio::time::Instant::now() + RESIZE_TIMEOUT;
        let unsupported = |msg| {
            if target.is_some() {
                Err(BoxliteError::Unsupported(msg))
            } else {
                Ok(())
            }
        };
        let (observed, state) = match self.runtime.box_manager.memory_resize(&self.config.id)? {
            Some(state) if state.shim == shim => match target {
                Some(target) => {
                    tokio::time::timeout_at(deadline, resize.apply(state, target, true))
                        .await
                        .map_err(|_| incomplete(target))??
                }
                None => {
                    let observed = match tokio::time::timeout_at(deadline, resize.observe())
                        .await
                        .map_err(|_| {
                        BoxliteError::Engine("memory status query timed out".into())
                    })? {
                        Ok(observed) => observed,
                        Err(BoxliteError::Unsupported(_)) => return Ok(()),
                        Err(err) => return Err(err),
                    };
                    (observed, state)
                }
            },
            Some(_) => {
                // Stale shim identity: stay fail-closed instead of overwriting
                // persisted resize history from a different shim instance.
                match tokio::time::timeout_at(deadline, async {
                    guest.guest().await?.managed_memory_bytes(true).await
                })
                .await
                .map_err(|_| BoxliteError::Engine("memory status query timed out".into()))?
                {
                    Err(BoxliteError::Unsupported(msg)) => return unsupported(msg),
                    Ok(_) => {
                        return Err(BoxliteError::InvalidState(
                            "missing memory baseline for the live shim; restart the Box".into(),
                        ));
                    }
                    Err(err) => return Err(err),
                }
            }
            None => {
                // No persisted baseline (such as a warm app-snapshot boot that
                // skipped guest_init restore). Capture lazily only when the live
                // hotplug window is converged and empty.
                let guest_managed_bytes = match tokio::time::timeout_at(deadline, async {
                    guest.guest().await?.managed_memory_bytes(true).await
                })
                .await
                .map_err(|_| BoxliteError::Engine("memory status query timed out".into()))?
                {
                    Ok(bytes) => bytes,
                    Err(BoxliteError::Unsupported(msg)) => return unsupported(msg),
                    Err(err) => return Err(err),
                };
                let observed = match tokio::time::timeout_at(
                    deadline,
                    resize.observe_with_guest_bytes(guest_managed_bytes),
                )
                .await
                .map_err(|_| BoxliteError::Engine("memory status query timed out".into()))?
                {
                    Ok(observed) => observed,
                    Err(BoxliteError::Unsupported(msg)) => return unsupported(msg),
                    Err(err) => return Err(err),
                };
                if observed.requested_mib != resize.boot_mib
                    || observed.plugged_hotplug_mib != 0
                    || observed.retained_empty_mib != 0
                {
                    return Err(BoxliteError::InvalidState(
                        "missing memory baseline for the live shim; restart the Box".into(),
                    ));
                }
                let state = MemoryResizeState {
                    shim,
                    completed_mib: resize.boot_mib,
                    baseline_bytes: guest_managed_bytes,
                    pending_mib: None,
                };
                resize.save(state)?;
                match target {
                    Some(target) => {
                        tokio::time::timeout_at(deadline, resize.apply(state, target, true))
                            .await
                            .map_err(|_| incomplete(target))??
                    }
                    None => (observed, state),
                }
            }
        };
        observed.populate(state, resources);
        Ok(())
    }
}
