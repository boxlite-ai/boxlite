// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Runtime controls for a VM.

use std::{collections::HashMap, io, path::Path, sync::Arc, time::Duration};

use crate::{
    MemoryStatus,
    error::Result,
    lifecycle::{Lifecycle, VmStatus},
    virtio::blk::control::{self, Controls, DiskSender},
};

#[cfg(target_arch = "x86_64")]
use crate::Error;
#[cfg(target_arch = "x86_64")]
use std::sync::mpsc;

mod memory;
pub(crate) use memory::{MemoryRequest, MemoryRequests};

/// Pre-opened disk backend validated outside device restore.
pub struct OpenedDisk {
    #[cfg_attr(
        not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
        expect(
            dead_code,
            reason = "Only Linux x86_64 injects pre-opened disks on restore yet."
        )
    )]
    backend: std::sync::Mutex<Box<dyn crate::virtio::blk::backend::DiskBackend>>,
}

impl std::fmt::Debug for OpenedDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedDisk").finish_non_exhaustive()
    }
}

impl OpenedDisk {
    /// Opens `path` as `format`, writable unless `read_only`, using the same
    /// backend path loader as cold boot so restore can open disks separately
    /// from device restoration.
    pub fn open(path: &Path, format: crate::DiskFormat, read_only: bool) -> io::Result<Self> {
        let backend = crate::virtio::blk::imago::ImagoBackend::open(path, format, read_only)?;
        Ok(Self {
            backend: std::sync::Mutex::new(Box::new(backend)),
        })
    }

    #[cfg_attr(
        not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
        expect(
            dead_code,
            reason = "Only Linux x86_64 injects pre-opened disks on restore yet."
        )
    )]
    pub(crate) fn into_backend(self) -> Box<dyn crate::virtio::blk::backend::DiskBackend> {
        self.backend
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug)]
pub(crate) enum CpuOperation {
    Query,
    Resize(u8),
}

#[cfg(target_arch = "x86_64")]
#[derive(Debug)]
pub(crate) struct CpuRequest {
    pub(crate) operation: CpuOperation,
    pub(crate) reply: mpsc::SyncSender<Result<u8>>,
}

#[cfg(target_arch = "x86_64")]
pub(crate) const CPU_RESIZE: &str = "set_online_vcpus";

/// Controls a VM from any thread without exposing its devices.
/// Dropping a control handle has no effect on execution.
#[derive(Clone, Debug)]
pub struct VmControl {
    disks: Arc<HashMap<String, DiskSender>>,
    memory: Option<memory::MemorySender>,
    lifecycle: Arc<Lifecycle>,
    #[cfg(target_arch = "x86_64")]
    pub(crate) max_vcpus: u8,
}

impl VmControl {
    /// Returns the current lifecycle state.
    pub fn status(&self) -> VmStatus {
        self.lifecycle.status()
    }

    /// Requests a stop, including before execution starts, without waiting for exit.
    ///
    /// A stop request does not interrupt an in-flight platform `save_state` or
    /// snapshot file writeout. The driver handles the stop after that work
    /// finishes. If stop is requested during a vCPU's `save_state`, the driver
    /// abandons the capture request so [`Self::export`] returns `TerminalOutcome`
    /// without waiting, but `Vm::run()` still waits for the vCPU thread to exit.
    pub fn stop(&self) {
        self.lifecycle.stop();
    }

    /// Reserves an initial pause in `Created`, or posts a pause request for a
    /// running snapshot-capable VM and wakes the run driver without waiting.
    /// A pending vCPU resize occupies the command slot and returns `InvalidState`
    /// to a pause request. Observe an accepted pause with [`Self::wait_paused`].
    pub fn request_pause(&self) -> Result<()> {
        self.lifecycle.request_pause()
    }

    /// Reopens guest entry for a paused VM after the run driver accepts it.
    pub fn resume(&self) -> Result<()> {
        self.lifecycle.resume()
    }

    /// Exports a paused snapshot-capable VM on Linux x86_64 to new state and
    /// raw RAM files. Pausing stops vCPUs and quiesces devices, but not KVM's
    /// in-kernel timers, so platform capture is non-atomic; PIT restore loses
    /// sub-tick phase and can re-arm one-shot modes (0, 1, and 4).
    ///
    /// Export saves all vCPUs and preserves the current worker grant. The
    /// granted workers must be paused and every other slot must be parked.
    /// A lost slot or failed retirement returns `InvalidState` before capture.
    ///
    /// While export is pending or active, `request_pause`, `resume`, and another
    /// `export` are rejected. File writeout is synchronous and is not interrupted
    /// by a stop request. If the VM is terminal at the final lifecycle check,
    /// export returns `TerminalOutcome`.
    ///
    /// Both files are created exclusively with `create_new` and mode `0600`
    /// (subject to the process `umask`). An existing target returns `AlreadyExists`
    /// without changing its contents.
    /// Export skips `fsync`, and dropping the files ignores delayed `close(2)` errors.
    /// `Ok(())` provides no guarantee of power-loss durability.
    ///
    /// Callers must snapshot or copy any attached disk images (including qcow2
    /// overlays) while the VM remains paused, before resuming it, so the disk
    /// contents match the exported machine state. Callers must have exclusive use
    /// of both target paths during export. If export fails after creating a file,
    /// `boxlite-vmm` leaves it in place, even if partially written. The caller
    /// (runtime or runner) is responsible for cleanup, for example by exporting
    /// into a temporary directory and atomically renaming it on success.
    /// Relative paths are resolved against the current working directory when
    /// the export is admitted.
    pub fn export(
        &self,
        state_path: impl AsRef<Path>,
        memory_path: impl AsRef<Path>,
    ) -> Result<()> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.lifecycle
                .submit_export(state_path.as_ref(), memory_path.as_ref())?
                .recv()
                .unwrap_or_else(|_| Err(crate::lifecycle::export_terminated()))
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (state_path, memory_path);
            Err(crate::Error::Control {
                operation: "export",
                reason: crate::ControlReason::Unsupported,
            })
        }
    }

    /// Requests a pause and waits up to `timeout` for every vCPU to park.
    ///
    /// Only if `Park` is still unconsumed when timeout handling reacquires the
    /// lifecycle lock does it cancel that request and advance the lifecycle
    /// epoch so later requests cannot reuse the cancelled epoch. Concurrent
    /// [`Self::wait_paused`] waiters observing that cancelled epoch return
    /// `InvalidState` even if a later epoch completes before they reacquire
    /// the lock. An already accepted `Pausing` transition is left intact.
    pub fn pause(&self, timeout: Duration) -> Result<()> {
        self.lifecycle.pause(timeout)
    }

    /// Waits for the current pause epoch, including a reserved or queued pause.
    /// A zero timeout checks the current condition while holding the lock.
    ///
    /// `Ok(())` confirms that the target pause epoch completed; callers that
    /// need the VM to stay quiescent must serialize against concurrent
    /// [`Self::resume`] calls on cloned handles.
    pub fn wait_paused(&self, timeout: Duration) -> Result<()> {
        self.lifecycle.wait_paused(timeout)
    }

    /// Read the running VM's worker count. The guest controls its own online CPUs.
    /// Queries share the command slot and busy errors with `set_online_vcpus`.
    #[cfg(target_arch = "x86_64")]
    pub fn granted_vcpus(&self) -> Result<u8> {
        self.enqueue_cpu(CpuOperation::Query)?
            .recv()
            .map_err(|_| Error::VmNotRunning)?
    }

    /// Grants exactly the lowest `count` vCPUs of a running VM.
    ///
    /// Grant before the guest onlines CPUs, and revoke after it offlines them.
    /// A granted vCPU can process startup events queued while it had no worker.
    /// Startup, a concurrent resize and a reserved pause return a retryable busy error.
    /// Binding and retirement wait without a deadline. A terminal event
    /// interrupts the wait. A non-retryable retirement kick error stops the VM.
    /// A failed retirement join, detach or state check closes further resizing.
    #[cfg(target_arch = "x86_64")]
    pub fn set_online_vcpus(&self, count: u8) -> Result<u8> {
        self.enqueue_vcpu_resize(count)?
            .recv()
            .map_err(|_| Error::VmNotRunning)?
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn enqueue_vcpu_resize(&self, count: u8) -> Result<mpsc::Receiver<Result<u8>>> {
        if !(1..=self.max_vcpus).contains(&count) {
            return Err(Error::InvalidVcpuCount(count));
        }
        self.enqueue_cpu(CpuOperation::Resize(count))
    }

    #[cfg(target_arch = "x86_64")]
    fn enqueue_cpu(&self, operation: CpuOperation) -> Result<mpsc::Receiver<Result<u8>>> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.lifecycle.submit_cpu(CpuRequest { operation, reply })?;
        Ok(answer)
    }

    /// Grows the named writable disk to `bytes`, returning its capacity.
    /// The target must be sector aligned and no smaller than its current
    /// capacity. Actual growth notifies the guest; the current size is a no-op.
    ///
    /// Unknown IDs return `InvalidInput`. A request before device activation
    /// waits for activation. A timeout does not cancel an enqueued request;
    /// retrying the same absolute target is safe. A dropped device returns
    /// `BrokenPipe`.
    pub fn resize_disk(&self, block_id: &str, bytes: u64, timeout: Duration) -> io::Result<u64> {
        self.disks
            .get(block_id)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("no disk {block_id:?}"))
            })?
            .grow(bytes, timeout)
    }

    /// Sets the hotplug target above boot RAM, in MiB. Success means the
    /// effective target was published; the guest plugs or unplugs afterward.
    /// Returns `WouldBlock` immediately while the VM is `Paused`, while a
    /// cold-restored VM is in `Created` or reserved-pause before resume, or
    /// when the device is inactive or the control queue is full. A timeout
    /// does not cancel an admitted command.
    pub fn set_memory_target_mib(&self, added_mib: u32, timeout: Duration) -> io::Result<()> {
        self.memory()?
            .request(timeout, |reply| MemoryRequest::SetTarget {
                added_mib,
                reply,
            })
    }

    /// Reads hotplug capacity, target, and actual sizes from the active device.
    /// Returns `WouldBlock` immediately while the VM is `Paused`, while a
    /// cold-restored VM is in `Created` or reserved-pause before resume, or
    /// when the device is inactive or the control queue is full.
    pub fn memory_status(&self, timeout: Duration) -> io::Result<MemoryStatus> {
        self.memory_status_with_retained_mappings(timeout)
            .map(|(status, _)| status)
    }

    /// Reads memory status and the MiB in empty slots still registered with KVM.
    /// Both values are sampled in the same device control operation.
    /// Returns `WouldBlock` immediately while the VM is `Paused`, while a
    /// cold-restored VM is in `Created` or reserved-pause before resume, or
    /// when the device is inactive or the control queue is full.
    pub fn memory_status_with_retained_mappings(
        &self,
        timeout: Duration,
    ) -> io::Result<(MemoryStatus, u32)> {
        self.memory()?.request(timeout, MemoryRequest::Status)
    }

    /// Reads memory status and retained empty slot MiB when the device is active.
    /// Returns `Ok(None)` only when the device is neither closed nor paused, is
    /// inactive, and has zero requested, plugged, and retained-empty mapped memory.
    /// Otherwise returns `WouldBlock` while paused, while cold-restored before
    /// resume, while inactive with non-zero hotplug state, or when the control
    /// queue is full.
    pub fn memory_status_if_active(
        &self,
        timeout: Duration,
    ) -> io::Result<Option<(MemoryStatus, u32)>> {
        self.memory()?.request_status_if_active(timeout)
    }

    fn memory(&self) -> io::Result<&memory::MemorySender> {
        self.memory.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "the VM has no virtio-mem device",
            )
        })
    }

    pub(crate) fn close_memory(&self) {
        if let Some(memory) = &self.memory {
            memory.close();
        }
    }
}

/// Mutable only while the VM's devices are being built.
#[derive(Default)]
pub(crate) struct ControlRegistry {
    disks: HashMap<String, DiskSender>,
    memory: Option<memory::MemorySender>,
}

impl ControlRegistry {
    pub(crate) fn register_disk(&mut self, block_id: &str) -> io::Result<Controls> {
        use std::collections::hash_map::Entry;

        let Entry::Vacant(entry) = self.disks.entry(block_id.to_owned()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate disk ID {block_id:?}"),
            ));
        };
        let (sender, controls) = control::channel()?;
        entry.insert(sender);
        Ok(controls)
    }

    pub(crate) fn finish(self, lifecycle: Arc<Lifecycle>) -> VmControl {
        VmControl {
            disks: Arc::new(self.disks),
            memory: self.memory,
            lifecycle,
            #[cfg(target_arch = "x86_64")]
            max_vcpus: 0,
        }
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    pub(crate) fn register_memory(&mut self) -> io::Result<MemoryRequests> {
        if self.memory.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the VM already has a memory control endpoint",
            ));
        }
        let (sender, requests) = memory::channel();
        self.memory = Some(sender);
        Ok(requests)
    }
}

#[cfg(all(test, not(all(target_os = "linux", target_arch = "x86_64"))))]
#[path = "../tests/snapshot/image.rs"]
mod snapshot_tests;

#[cfg(test)]
mod tests {
    use super::OpenedDisk;

    #[test]
    fn opened_disk_is_send_sync_and_implements_debug() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OpenedDisk>();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.raw");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let opened = OpenedDisk::open(&path, crate::DiskFormat::Raw, true).unwrap();
        let debug = format!("{opened:?}");
        assert!(debug.contains("OpenedDisk"), "unexpected debug: {debug}");
    }
}
