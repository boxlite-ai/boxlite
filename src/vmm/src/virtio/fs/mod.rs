// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! In-process virtio-fs: a FUSE session over one priority and one request queue.
//!
//! The aggregate root exposes independently registered shares through one device.
//! Host file I/O is synchronous. Under the shared executor a slow request also
//! stalls other device callbacks. The VM registers this device through the common
//! MMIO transport and worker runtime.

use std::{
    fs::File,
    sync::{Arc, LazyLock, Mutex},
};

use self::{device::Fs, linux::passthrough::open_root};
use super::{
    DeviceContext, VirtioDevice,
    mmio::{self, Slot},
};
use crate::{
    chipset::ChipsetBuilder,
    config::FsConfig,
    error::{Error, Result},
};

pub(crate) mod aggregate;
pub(crate) mod descriptor;
pub(crate) mod device;
pub(crate) mod filesystem;
pub(crate) mod fuse;
pub(crate) mod linux;
mod multikey;
pub(crate) mod server;
pub(crate) mod state;

pub use aggregate::{AggregateFs, ExportPhase, Share};

use std::collections::BTreeMap;

/// Live aggregate filesystems keyed by device tag. The shim process hosts
/// one VM; the mount-control server reaches the device through this registry
/// instead of threading device internals through the transport. The entry
/// appears when the device is built and is removed when the device stops or
/// drops. Lookups after teardown answer `ENODEV`.
static MOUNT_DEVICES: LazyLock<Mutex<BTreeMap<String, Arc<AggregateFs>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn mount_devices() -> &'static Mutex<BTreeMap<String, Arc<AggregateFs>>> {
    &MOUNT_DEVICES
}

/// The live aggregate filesystem for `tag`, or `ENODEV` if the tag is absent.
pub fn lookup_aggregate(tag: &str) -> std::io::Result<Arc<AggregateFs>> {
    mount_devices()
        .lock()
        .unwrap()
        .get(tag)
        .cloned()
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENODEV))
}

/// Publishes `filesystem` as the live device for `tag`. The VMM build path
/// calls this when the device enters the transport; tests use it to stand up
/// a control server against a real filesystem.
pub fn insert_aggregate(tag: &str, filesystem: Arc<AggregateFs>) {
    mount_devices()
        .lock()
        .unwrap()
        .insert(tag.to_string(), filesystem);
}

/// Removes the registration for `tag` when it still points at `filesystem`
/// and reports whether it did. Tearing down an older device must not
/// unregister a newer rebuild published under the same tag.
pub fn remove_aggregate(tag: &str, filesystem: &AggregateFs) -> bool {
    let mut devices = mount_devices().lock().unwrap();
    match devices.get(tag) {
        Some(live) if std::ptr::eq(live.as_ref(), filesystem) => {
            devices.remove(tag);
            true
        }
        _ => false,
    }
}

/// Re-registers `tag` with `replacement` when the entry still points at
/// `previous`, or when nothing is registered, and reports whether it did. A
/// restore must not take over the registration of another device published
/// under the same tag in the meantime.
pub fn replace_aggregate(tag: &str, previous: &AggregateFs, replacement: Arc<AggregateFs>) -> bool {
    let mut devices = mount_devices().lock().unwrap();
    match devices.get(tag) {
        Some(live) if !std::ptr::eq(live.as_ref(), previous) => false,
        _ => {
            devices.insert(tag.to_string(), replacement);
            true
        }
    }
}

/// Adds the configured exports behind a virtio-mmio transport in `slot`,
/// run by the VM's workers.
pub(crate) fn add_filesystem(
    chipset: &mut ChipsetBuilder,
    ctx: &DeviceContext<'_>,
    config: &FsConfig,
    slot: Slot,
) -> Result<()> {
    let shares = config
        .shares
        .iter()
        .map(|share| Share {
            name: share.name.clone(),
            path: share.path.clone(),
            read_only: share.read_only,
        })
        .collect();
    let filesystem = Fs::new(&config.tag, shares).map_err(Error::Filesystem)?;
    insert_aggregate(&config.tag, filesystem.filesystem());
    let device: Arc<Mutex<dyn VirtioDevice>> = Arc::new(Mutex::new(filesystem));
    mmio::add_device(chipset, ctx, "virtio-fs", slot, device)
}

/// A directory the caller supplies for one export of a restored device.
#[derive(Debug)]
pub(crate) struct RestoreExport {
    /// The export name the saved state lists.
    pub(crate) name: String,
    /// The exported directory.
    pub(crate) directory: File,
    /// Whether the export was saved read-only.
    pub(crate) read_only: bool,
}

/// Adds the exports a cold restore reopens behind a virtio-mmio transport in
/// `slot`: the share roots are opened with the boot flags and the device
/// keeps them until the saved session names its exports.
pub(crate) fn restore_filesystem(
    chipset: &mut ChipsetBuilder,
    ctx: &DeviceContext<'_>,
    config: &FsConfig,
    slot: Slot,
) -> Result<()> {
    let directories = config
        .shares
        .iter()
        .map(|share| {
            open_root(&share.path)
                .map(|directory| RestoreExport {
                    name: share.name.clone(),
                    directory,
                    read_only: share.read_only,
                })
                .map_err(Error::Filesystem)
        })
        .collect::<Result<Vec<_>>>()?;
    let filesystem = Fs::restoring(&config.tag, directories).map_err(Error::Filesystem)?;
    insert_aggregate(&config.tag, filesystem.filesystem());
    let device: Arc<Mutex<dyn VirtioDevice>> = Arc::new(Mutex::new(filesystem));
    mmio::add_device(chipset, ctx, "virtio-fs", slot, device)
}

mod bindings {
    pub(crate) use libc::{ino64_t, stat64, statvfs64};
}

mod fs_utils {
    pub(crate) fn einval() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EINVAL)
    }
}

#[cfg(test)]
#[path = "../../../tests/virtio/fs_device.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/virtio/fs_protocol.rs"]
mod protocol_tests;

#[cfg(test)]
#[path = "../../../tests/virtio/fs_backend.rs"]
mod backend_tests;

#[cfg(test)]
#[path = "../../../tests/virtio/fs_linux.rs"]
mod linux_tests;

#[cfg(test)]
#[path = "../../../tests/virtio/fs_snapshot.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "../../../tests/virtio/fs_worker.rs"]
pub(crate) mod worker_tests;
