// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The devices behind the buses, and the platform code that adds them.

pub(crate) mod balloon;
#[cfg(target_arch = "x86_64")]
pub(crate) mod cmos;
pub(crate) mod console;
#[cfg(target_arch = "x86_64")]
pub(crate) mod i8042;
pub(crate) mod mem;
#[cfg(unix)]
pub(crate) mod net;
#[cfg(target_arch = "x86_64")]
pub(crate) mod serial;
pub(crate) mod virtio_console;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x86_64;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use self::{console::ConsoleWriter, x86_64::add_legacy_devices};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::{
    chipset::ChipsetBuilder,
    config::{DiskConfig, FsConfig, NetConfig, VmConfig, VsockConfig},
    control::OpenedDisk,
    error::Result,
    hotplug::{HotplugMemory, HotplugWindow},
    memory::ReclaimPolicy,
    virtio::{
        DeviceContext, blk, fs,
        mmio::{self, Slot, Slots},
    },
};

/// Defaults for automatically onlining hotplugged memory in removable zones.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const HOTPLUG_CMDLINE: &str =
    "memhp_default_state=online memory_hotplug.online_policy=auto-movable";

/// How a cold rebuild obtains the virtio-fs device: from the boot
/// configuration or from the configuration a saved session restores into.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) enum Filesystem<'a> {
    Configured(&'a FsConfig),
    Restored {
        config: &'a FsConfig,
        rebind_root: bool,
    },
}

/// Adds the snapshot-capable devices in fixed slot order: the legacy platform
/// devices, disks, reporting balloon, optional virtio-fs, vsock and virtio-net.
/// Boot and cold restore share this order so MMIO base addresses and GSIs match.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[expect(
    clippy::too_many_arguments,
    reason = "Explicitly passes device configs and pre-opened disks for restore slot ordering."
)]
pub(crate) fn add_restorable_devices(
    chipset: &mut ChipsetBuilder,
    ctx: &mut DeviceContext<'_>,
    disks: &[DiskConfig],
    filesystem: Option<Filesystem<'_>>,
    console: ConsoleWriter,
    vsock: Option<&VsockConfig>,
    network: Option<&NetConfig>,
    opened_disks: &mut HashMap<String, OpenedDisk>,
) -> Result<(Slots, Vec<Slot>)> {
    add_legacy_devices(chipset, console, Box::new(cmos::host_clock))?;

    let mut slots = Slots::new();
    let mut used = Vec::new();
    for (index, disk) in disks.iter().enumerate() {
        let opened = opened_disks.remove(&disk.block_id);
        add_slot_device(&mut slots, &mut used, |slot| {
            blk::add_disk_with_opened(chipset, ctx, disk, index, slot, opened)
        })?;
    }
    // The balloon follows the disks so it never renumbers them: the guest
    // names virtio devices by slot order, so adding it ahead of storage would
    // move every disk to a higher index.
    add_slot_device(&mut slots, &mut used, |slot| {
        crate::devices::balloon::add(chipset, ctx, slot, ReclaimPolicy::default())
    })?;
    if let Some(filesystem) = filesystem {
        add_slot_device(&mut slots, &mut used, |slot| match filesystem {
            Filesystem::Configured(config) => fs::add_filesystem(chipset, ctx, config, slot),
            Filesystem::Restored {
                config,
                rebind_root,
            } => fs::restore_filesystem(chipset, ctx, config, rebind_root, slot),
        })?;
    }
    if let Some(vsock) = vsock {
        let device = crate::virtio::vsock::Vsock::bind(vsock).map_err(crate::Error::Vsock)?;
        add_slot_device(&mut slots, &mut used, |slot| {
            mmio::add_device(chipset, ctx, "vsock", slot, Arc::new(Mutex::new(device)))
        })?;
    }
    if let Some(network) = network {
        let device = net::Net::new(network.path.clone(), network.mac);
        add_slot_device(&mut slots, &mut used, |slot| {
            mmio::add_device(
                chipset,
                ctx,
                "virtio-net",
                slot,
                Arc::new(Mutex::new(device)),
            )
        })?;
    }
    Ok((slots, used))
}

/// Adds the restorable devices in slot order, then optional console and virtio-mem.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn add_all<H: boxlite_hypervisor::Vm + Send + Sync + 'static>(
    chipset: &mut ChipsetBuilder,
    mut ctx: DeviceContext<'_>,
    config: &mut VmConfig,
    console: ConsoleWriter,
    host_vm: &Arc<H>,
    hotplug_window: Option<HotplugWindow>,
) -> Result<()> {
    let mut no_opened_disks = HashMap::new();
    let (mut slots, mut used) = add_restorable_devices(
        chipset,
        &mut ctx,
        &config.disks,
        config.filesystem.as_ref().map(Filesystem::Configured),
        console.clone(),
        config.vsock.as_ref(),
        config.network.as_ref(),
        &mut no_opened_disks,
    )?;
    if config.virtio_console {
        add_slot_device(&mut slots, &mut used, |slot| {
            virtio_console::add(chipset, &ctx, slot, console)
        })?;
    }
    if let Some(window) = hotplug_window {
        add_hotplug_device(chipset, &mut ctx, &mut slots, &mut used, host_vm, window)?;
        // Keep the defaults before the caller's kernel and init arguments.
        config.cmdline = match config.cmdline.as_str() {
            "" => HOTPLUG_CMDLINE.to_owned(),
            caller => format!("{HOTPLUG_CMDLINE} {caller}"),
        };
    }
    // The next device is one more `add_slot_device` line here. A device that
    // must keep slot 0 goes before the disk loop.
    mmio::announce(&mut config.cmdline, &used)
}

/// Adds `virtio-mem` on the next slot after the restorable devices and
/// optional console so existing snapshot slot assignments stay unchanged.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn add_hotplug_device<H: boxlite_hypervisor::Vm + Send + Sync + 'static>(
    chipset: &mut ChipsetBuilder,
    ctx: &mut DeviceContext<'_>,
    slots: &mut Slots,
    used: &mut Vec<Slot>,
    host_vm: &Arc<H>,
    window: HotplugWindow,
) -> Result<mem::VirtioMemHandle<H>> {
    let hotplug = HotplugMemory::new(Arc::clone(host_vm), ctx.memory.clone(), window);
    let mut handle = None;
    add_slot_device(slots, used, |slot| {
        handle = Some(mem::add(chipset, ctx, slot, hotplug)?);
        Ok(())
    })?;
    Ok(handle.expect("virtio-mem attached"))
}

/// Takes the next slot, runs `attach` with it, and records it for
/// [`mmio::announce`]; a failed attach fails the build.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn add_slot_device(
    slots: &mut Slots,
    used: &mut Vec<Slot>,
    attach: impl FnOnce(Slot) -> Result<()>,
) -> Result<()> {
    let slot = slots.take()?;
    attach(slot)?;
    used.push(slot);
    Ok(())
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::add_slot_device;
    use crate::{
        error::Error,
        virtio::mmio::{Slot, Slots},
    };

    #[test]
    fn slot_devices_are_recorded_in_order_and_stop_at_capacity() {
        let mut slots = Slots::new();
        let mut used = Vec::new();
        add_slot_device(&mut slots, &mut used, |slot| {
            assert_eq!(
                slot,
                Slot {
                    base: 0xd000_0000,
                    gsi: 5
                }
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(
            used,
            vec![Slot {
                base: 0xd000_0000,
                gsi: 5
            }]
        );

        for _ in 1..Slots::CAPACITY {
            add_slot_device(&mut slots, &mut used, |_| Ok(())).unwrap();
        }
        assert_eq!(used.len() as u32, Slots::CAPACITY);
        let error = add_slot_device(&mut slots, &mut used, |_| Ok(())).unwrap_err();
        assert!(matches!(error, Error::VirtioSlotsExhausted));
    }
}
