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

#[cfg(target_arch = "x86_64")]
#[derive(Debug)]
pub(crate) struct CpuRequest {
    pub(crate) target: u8,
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
    /// The pause must include every possible vCPU. If a worker is absent,
    /// export returns `InvalidState` before capture or file creation.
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

    /// Waits for the current pause epoch, including a reserved or queued pause.
    /// A zero timeout checks the current condition while holding the lock.
    ///
    /// `Ok(())` confirms that the target pause epoch completed; callers that
    /// need the VM to stay quiescent must serialize against concurrent
    /// [`Self::resume`] calls on cloned handles.
    pub fn wait_paused(&self, timeout: Duration) -> Result<()> {
        self.lifecycle.wait_paused(timeout)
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
        let (reply, answer) = mpsc::sync_channel(1);
        self.lifecycle.submit_cpu(CpuRequest {
            target: count,
            reply,
        })?;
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

    /// Binds pre-opened disk image layers to a deferred placeholder disk,
    /// returning its capacity in bytes.
    ///
    /// `layers` is ordered top-to-bottom: `layers[0]` is the top overlay (or
    /// standalone image) and each subsequent entry is its backing layer. Each
    /// layer must be a regular file (never `O_PATH` or `O_DIRECT` on Linux).
    /// All backing layers (`layers[1..]`) must be opened `O_RDONLY`. When
    /// `!read_only`, `layers[0]` must be opened `O_RDWR` without `O_APPEND`.
    /// `read_only` must match the deferred placeholder's configured policy.
    /// Image opening runs on the caller's thread with implicit file opening
    /// disabled before handing the backend to the block worker.
    ///
    /// Unknown IDs return `InvalidInput`. Read-only preflight validation runs
    /// first without writing to disk or claiming the slot, so invalid layer
    /// chains fail with `InvalidInput`, `InvalidData`, or `PermissionDenied`.
    /// Preflight checks reject invalid flags, truncated headers or metadata
    /// tables, unsupported incompatible features, missing/extra backing
    /// references, and external data files without writing to disk.
    ///
    /// Before opening any image through `imago`, the caller atomically acquires
    /// an exclusive attach lease for the slot: an already-bound slot returns
    /// `AlreadyExists`, a slot with an attach already in flight returns
    /// `WouldBlock`, and a `read_only` mismatch returns `InvalidInput`, all
    /// without opening the image for writing or modifying qcow2 headers.
    ///
    /// A request sent before device activation or while workers are paused (for
    /// example, after [`Vm::from_state`](crate::Vm::from_state) before
    /// [`Vm::run`](crate::Vm::run)) queues until the worker resumes or
    /// `timeout` expires (`TimedOut`). A timeout leaves the request and its
    /// lease queued, preventing concurrent opens or FD accumulation on that
    /// slot. If opening, sending, or worker binding fails, or if the device
    /// drops a queued request, the lease releases the slot so a later attach
    /// can retry. A dropped device returns `BrokenPipe`.
    pub fn attach_disk(
        &self,
        block_id: &str,
        layers: Vec<(std::fs::File, crate::DiskFormat)>,
        read_only: bool,
        timeout: Duration,
    ) -> io::Result<u64> {
        let sender = self.disks.get(block_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("no disk {block_id:?}"))
        })?;
        let validated =
            crate::virtio::blk::imago::ImagoBackend::preflight_fd_chain(layers, read_only)?;
        let lease = sender.acquire_attach_lease(read_only)?;
        let backend = crate::virtio::blk::imago::ImagoBackend::open_validated_fd_chain(validated)?;
        sender.attach_with_lease(Box::new(backend), lease, timeout)
    }

    /// Sets the hotplug target above boot RAM, in MiB. Success means the
    /// effective target was published; the guest plugs or unplugs afterward.
    /// An inactive device or full queue returns `WouldBlock`. A timeout
    /// does not cancel an admitted command.
    pub fn set_memory_target_mib(&self, added_mib: u32, timeout: Duration) -> io::Result<()> {
        self.memory()?
            .request(timeout, |reply| MemoryRequest::SetTarget {
                added_mib,
                reply,
            })
    }

    /// Reads hotplug capacity, target, and actual sizes from the active device.
    pub fn memory_status(&self, timeout: Duration) -> io::Result<MemoryStatus> {
        self.memory()?.request(timeout, MemoryRequest::Status)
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
    pub(crate) fn register_disk(
        &mut self,
        block_id: &str,
        deferred: bool,
        read_only: bool,
    ) -> io::Result<Controls> {
        use std::collections::hash_map::Entry;

        let Entry::Vacant(entry) = self.disks.entry(block_id.to_owned()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate disk ID {block_id:?}"),
            ));
        };
        let (sender, controls) = control::channel(deferred, read_only)?;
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
