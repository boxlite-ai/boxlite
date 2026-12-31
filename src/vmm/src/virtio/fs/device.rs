// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::sync::Arc;

use super::{
    AggregateFs, RestoreExport, Share, descriptor::request_buffers, server::Server, state,
};
use crate::memory::GuestMemoryMmap;
use crate::virtio::{
    ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, DeviceSpec, FeatureError,
    RestoreContext, SnapshotError, SnapshotSupport, VirtioDevice, VirtioDeviceSnapshot,
    queue::{Completion, QueueSnapshot, VIRTIO_F_EVENT_IDX},
};

const TAG_LEN: usize = 36;
const CONFIG_LEN: usize = TAG_LEN + size_of::<u32>();
const QUEUE_MAX: &[u16] = &[1024, 1024];
const SPEC: DeviceSpec = DeviceSpec {
    device_id: 26,
    name: "virtio-fs",
    features: VIRTIO_F_EVENT_IDX,
    config_len: CONFIG_LEN,
    queue_max: QUEUE_MAX,
    snapshot: SnapshotSupport::Stopped,
};

/// One dynamic share registry and one FUSE session, independent of transport.
///
/// Reset releases the session's file handles and lookup references before the
/// transport can replace guest RAM. It retains the export configuration.
/// Quiescing keeps the whole session for a snapshot; only the mount registry
/// stays frozen until resume.
pub(crate) struct Fs {
    config: [u8; CONFIG_LEN],
    features: u64,
    server: Server<AggregateFs>,
    activation: Option<ActivationContext>,
    /// The export roots a cold restore reopens; empty for a device with
    /// configured exports.
    restore_directories: Vec<RestoreExport>,
    /// Whether cold restore rebinds export roots and live children to the
    /// supplied directories' current host `(dev, ino)` identities.
    rebind_root: bool,
}

impl Fs {
    pub(crate) fn new(tag: &str, shares: Vec<Share>) -> io::Result<Self> {
        Self::with_exports(tag, shares, Vec::new(), false)
    }

    /// Builds a device with no configured exports that restores a saved
    /// session over `directories`. When `rebind_root` is true, export roots and
    /// live children rebind to the supplied directories' current host
    /// `(dev, ino)` identities and extra directories are appended as new
    /// exports.
    pub(crate) fn restoring(
        tag: &str,
        directories: Vec<RestoreExport>,
        rebind_root: bool,
    ) -> io::Result<Self> {
        Self::with_exports(tag, Vec::new(), directories, rebind_root)
    }

    fn with_exports(
        tag: &str,
        shares: Vec<Share>,
        restore_directories: Vec<RestoreExport>,
        rebind_root: bool,
    ) -> io::Result<Self> {
        if tag.is_empty() || tag.len() > TAG_LEN || tag.as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "virtio-fs tag must contain 1..=36 UTF-8 bytes without NUL",
            ));
        }
        let mut config = [0; CONFIG_LEN];
        config[..tag.len()].copy_from_slice(tag.as_bytes());
        config[TAG_LEN..].copy_from_slice(&1u32.to_le_bytes());
        Ok(Self {
            config,
            features: 0,
            server: Server::new(AggregateFs::new(shares)?),
            activation: None,
            restore_directories,
            rebind_root,
        })
    }

    /// The aggregate filesystem this device serves, shared with the
    /// process-wide mount registry for the control socket.
    pub(crate) fn filesystem(&self) -> Arc<AggregateFs> {
        self.server.filesystem()
    }

    /// The tag this device was built with. It is also the key of its entry in
    /// the process mount registry and the name a saved state is checked against.
    fn tag(&self) -> &str {
        let bytes = &self.config[..TAG_LEN];
        let len = bytes.iter().position(|byte| *byte == 0).unwrap_or(TAG_LEN);
        // `new` admits only valid UTF-8 without NUL, so the tag cannot fail to decode.
        std::str::from_utf8(&bytes[..len]).expect("the tag was validated at construction")
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        // Unpublish only this device's registration, then close its session
        // even when a control operation still holds a filesystem reference.
        super::remove_aggregate(self.tag(), &self.server.filesystem());
        self.server.filesystem().close();
    }
}

impl VirtioDevice for Fs {
    fn spec(&self) -> &DeviceSpec {
        &SPEC
    }

    fn set_features(&mut self, negotiated: u64) -> Result<(), FeatureError> {
        let unsupported = negotiated & !SPEC.features;
        if unsupported != 0 {
            return Err(FeatureError { unsupported });
        }
        self.features = negotiated;
        Ok(())
    }

    fn read_config(&mut self, offset: u64, data: &mut [u8]) -> Result<(), DeviceError> {
        let offset = usize::try_from(offset)
            .map_err(|_| DeviceError::NeedsReset("virtio-fs configuration offset"))?;
        let end = offset
            .checked_add(data.len())
            .ok_or(DeviceError::NeedsReset("virtio-fs configuration range"))?;
        let config = self
            .config
            .get(offset..end)
            .ok_or(DeviceError::NeedsReset("virtio-fs configuration range"))?;
        data.copy_from_slice(config);
        Ok(())
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) -> Result<(), DeviceError> {
        // The virtio-fs configuration is entirely device-owned.
        Ok(())
    }

    fn activate(&mut self, ctx: ActivationContext) -> Result<(), DeviceError> {
        if self.activation.is_some() {
            return Err(DeviceError::NeedsReset("virtio-fs already active"));
        }
        if ctx.queues.len() != QUEUE_MAX.len()
            || QUEUE_MAX.iter().enumerate().any(|(index, max)| {
                !ctx.queues.is_ready(index) || ctx.queues.max_size(index) != Some(*max)
            })
        {
            return Err(DeviceError::NeedsReset("virtio-fs requires both queues"));
        }
        self.activation = Some(ctx);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), DeviceError> {
        self.server.reset();
        self.activation = None;
        self.features = 0;
        Ok(())
    }

    fn quiesce(&mut self) -> Result<(), DeviceError> {
        // A snapshot needs the session exactly as it is. Reset and drop close it.
        self.server.filesystem().freeze();
        Ok(())
    }

    fn max_snapshot_payload_bytes(&self) -> usize {
        state::MAX_PAYLOAD_BYTES
    }

    fn snapshot_requires_activation(&self) -> bool {
        true
    }

    fn save_state(&self) -> Result<VirtioDeviceSnapshot, SnapshotError> {
        let active = self
            .activation
            .as_ref()
            .ok_or(SnapshotError::InvalidState("virtio-fs is inactive"))?;
        let states = active.queues.save()?;
        if states.len() != QUEUE_MAX.len() {
            return Err(SnapshotError::InvalidState(
                "virtio-fs queue count mismatch",
            ));
        }
        if states.iter().any(|q| q.next_avail != q.next_used) {
            return Err(SnapshotError::InvalidState(
                "virtio-fs snapshot queue indices diverge",
            ));
        }
        let queues: Vec<QueueSnapshot> = states.into_iter().map(QueueSnapshot::from).collect();
        let device = self
            .server
            .filesystem()
            .export_state(self.tag(), self.server.handshake())
            .and_then(|session| state::encode(&session))
            .inspect_err(|error| tracing::warn!(%error, "virtio-fs snapshot refused"))?;
        Ok(VirtioDeviceSnapshot { queues, device })
    }

    fn restore_state(
        &mut self,
        snapshot: DeviceSnapshot,
        ctx: RestoreContext,
    ) -> Result<(), DeviceError> {
        if self.activation.is_some() {
            return Err(DeviceError::Unsupported(
                "restoring an active virtio-fs device",
            ));
        }
        let saved = state::decode(&snapshot, self.tag()).map_err(|error| {
            tracing::warn!(%error, "virtio-fs state refused");
            DeviceError::Unsupported("virtio-fs restore_state")
        })?;
        if ctx.queues.len() != QUEUE_MAX.len() {
            return Err(DeviceError::NeedsReset("virtio-fs queue count mismatch"));
        }
        for (index, max) in QUEUE_MAX.iter().enumerate() {
            if !ctx.queues.is_ready(index) || ctx.queues.max_size(index) != Some(*max) {
                return Err(DeviceError::NeedsReset("virtio-fs requires both queues"));
            }
            let queue_state = ctx
                .queues
                .state(index)
                .ok_or(DeviceError::NeedsReset("virtio-fs queue count mismatch"))?;
            if queue_state.next_avail != queue_state.next_used {
                return Err(DeviceError::NeedsReset(
                    "virtio-fs snapshot queue indices diverge",
                ));
            }
        }
        let previous = self.server.filesystem();
        if previous.has_exports() {
            return Err(DeviceError::Unsupported(
                "restoring virtio-fs state over configured exports",
            ));
        }
        // Freeze the old aggregate before checking again so concurrent
        // mount-control calls fail with EBUSY instead of silently succeeding
        // into an instance about to be replaced.
        let was_frozen = previous.is_frozen();
        previous.freeze();
        if previous.has_exports() {
            if !was_frozen {
                previous.unfreeze();
            }
            return Err(DeviceError::Unsupported(
                "restoring virtio-fs state over configured exports",
            ));
        }
        // Build beside the current session so a refusal preserves it.
        let handshake = (saved.fuse_initialized, saved.fuse_options);
        let restored = AggregateFs::restore(
            &saved,
            std::mem::take(&mut self.restore_directories),
            self.rebind_root,
        )
        .map(|filesystem| Server::with_handshake(filesystem, handshake.0, handshake.1))
        .inspect_err(|error| tracing::warn!(%error, "virtio-fs state refused"));
        let restored = match restored {
            Ok(server) => server,
            Err(_) => {
                if !was_frozen {
                    previous.unfreeze();
                }
                return Err(DeviceError::Unsupported("virtio-fs restore_state"));
            }
        };
        // The freeze spans quiesce to resume; a session that replaces a frozen one stays frozen.
        if was_frozen {
            restored.filesystem().freeze();
        }
        self.server = restored;
        self.activation = Some(ctx.into_activation());
        // The control plane reaches the restored session through the same tag,
        // unless another device was published under it in the meantime.
        super::replace_aggregate(self.tag(), &previous, self.server.filesystem());
        Ok(())
    }

    fn on_event(&mut self, event: DeviceEvent) -> Result<(), DeviceError> {
        let DeviceEvent::QueueKick(index) = event else {
            return Err(DeviceError::NeedsReset(
                "virtio-fs unexpected backend event",
            ));
        };
        let ctx = self
            .activation
            .as_mut()
            .ok_or(DeviceError::NeedsReset("virtio-fs is inactive"))?;
        let server = &self.server;
        let snapshot = vm_memory::GuestAddressSpace::memory(&ctx.memory);
        let memory: &GuestMemoryMmap = &snapshot;
        let mut processed = false;
        let result = ctx.queues.drain(usize::from(index), |chain| {
            let (reader, writer) = request_buffers(memory, chain)
                .map_err(|_| DeviceError::NeedsReset("virtio-fs request descriptors"))?;
            let written = server.handle_message(reader, writer).map_err(|error| {
                tracing::warn!(%error, "virtio-fs request failed");
                DeviceError::NeedsReset("virtio-fs request buffers")
            })?;
            let written = u32::try_from(written)
                .map_err(|_| DeviceError::NeedsReset("virtio-fs reply size"))?;
            processed = true;
            Ok(Completion::Used(written))
        });
        // A later malformed chain must not strand earlier used entries. On
        // error, conservatively notify after processing a chain; drain may
        // have failed while publishing that chain's used entry. Successful
        // batches still honor the queue's normal notification suppression.
        if matches!(&result, Ok(true)) || (result.is_err() && processed) {
            ctx.interrupt.raise();
        }
        result.map(|_| ())
    }

    fn resume(&mut self) -> Result<(), DeviceError> {
        self.server.filesystem().unfreeze();
        Ok(())
    }
}
