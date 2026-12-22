// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Hotplug memory above the boot RAM.
//!
//! [`HotplugMemory`] owns a guest-physical window that a virtio-mem driver
//! plugs and unplugs in [`BLOCK_SIZE`] blocks. The VMM backs and registers it
//! in [`SLOT_SIZE`] slots: a slot gains its own anonymous mapping and KVM
//! registration when its first block is plugged, and loses both when its last
//! block is unplugged and unregistration succeeds. An unplugged block inside a
//! slot that still contains plugged blocks is
//! discarded with `MADV_DONTNEED`. The host memory bound is therefore the
//! mapped slots, not the plugged blocks.
//!
//! Every change publishes a new [`GuestMemoryView`], so devices see a slot from
//! their next snapshot on. Removal runs KVM unregistration, then the view
//! update, then drops the mapping, which a snapshot still in use keeps alive.

use std::{
    convert::Infallible,
    io,
    ops::Range,
    ptr::NonNull,
    sync::{Arc, PoisonError},
};

use boxlite_hypervisor::{MemoryRegion, Vm};
use serde::{Deserialize, Serialize};
use vm_memory::{
    Bytes, GuestAddress, GuestAddressSpace, GuestMemoryBackend, GuestMemoryRegion, GuestRegionMmap,
    MemoryRegionAddress,
};

use crate::memory::{GuestMemoryMmap, GuestMemoryView};

const MIB: u64 = 1 << 20;

/// The virtio-mem device block: the unit the guest plugs and unplugs.
pub(crate) const BLOCK_SIZE: u64 = 2 * MIB;

/// The unit of host mapping and KVM registration; also the capacity step.
pub(crate) const SLOT_SIZE: u64 = 128 * MIB;

const BLOCKS_PER_SLOT: usize = (SLOT_SIZE / BLOCK_SIZE) as usize;

/// The lowest window address, immediately above the x86_64 MMIO hole.
const HOTPLUG_MIN_ADDR: u64 = 1 << 32;
/// Exclusive pluggable limit of the bundled guest's four-level direct map.
const GUEST_PLUGGABLE_END: u64 = 1 << 46;
/// Maximum number of 128 MiB hotplug slots accepted in a snapshot (4 TiB).
pub(crate) const MAX_HOTPLUG_SLOTS: usize = 32_768;

/// Snapshot metadata for the hotplug window, target size, and plugged 2 MiB blocks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HotplugSnapshot {
    pub(crate) base: u64,
    pub(crate) requested: u64,
    /// One bitmask per 128 MiB slot (`BLOCKS_PER_SLOT == 64`; bit `b` is block `b`).
    #[serde(deserialize_with = "deserialize_slot_bitmaps")]
    pub(crate) slot_bitmaps: Vec<u64>,
}

fn deserialize_slot_bitmaps<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedBitmaps;

    impl<'de> serde::de::Visitor<'de> for BoundedBitmaps {
        type Value = Vec<u64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "at most {MAX_HOTPLUG_SLOTS} hotplug slot bitmaps with an exact declared length"
            )
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let len = seq
                .size_hint()
                .filter(|&len| len <= MAX_HOTPLUG_SLOTS)
                .ok_or_else(|| serde::de::Error::custom("hotplug slot bitmap sequence too long"))?;
            let mut values = Vec::with_capacity(len);
            for i in 0..len {
                values.push(
                    seq.next_element()?
                        .ok_or_else(|| serde::de::Error::invalid_length(i, &self))?,
                );
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::invalid_length(len + 1, &self));
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(BoundedBitmaps)
}

impl HotplugSnapshot {
    pub(crate) fn validate_static(&self) -> io::Result<()> {
        let invalid = |msg| io::Error::new(io::ErrorKind::InvalidData, msg);
        if self.slot_bitmaps.is_empty() || self.slot_bitmaps.len() > MAX_HOTPLUG_SLOTS {
            return Err(invalid("invalid hotplug slot count in snapshot"));
        }
        if self.base < HOTPLUG_MIN_ADDR || !self.base.is_multiple_of(SLOT_SIZE) {
            return Err(invalid("misaligned or low hotplug base in snapshot"));
        }
        let size = (self.slot_bitmaps.len() as u64)
            .checked_mul(SLOT_SIZE)
            .ok_or_else(|| invalid("hotplug snapshot size overflow"))?;
        let end = self
            .base
            .checked_add(size)
            .ok_or_else(|| invalid("hotplug snapshot end overflow"))?;
        if end > GUEST_PLUGGABLE_END {
            return Err(invalid("hotplug snapshot exceeds guest physical limit"));
        }
        if !self.requested.is_multiple_of(SLOT_SIZE) || self.requested > size {
            return Err(invalid("invalid hotplug requested size in snapshot"));
        }
        Ok(())
    }

    pub(crate) fn plugged_bytes(&self) -> u64 {
        self.slot_bitmaps
            .iter()
            .map(|bits| u64::from(bits.count_ones()))
            .sum::<u64>()
            * BLOCK_SIZE
    }
}

/// Restored hotplug slot mappings loaded from a snapshot before KVM registration.
pub(crate) struct RestoredHotplug {
    window: HotplugWindow,
    requested: u64,
    slots: Vec<Option<Arc<GuestRegionMmap>>>,
    plugged: Vec<bool>,
}

impl RestoredHotplug {
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        expect(dead_code, reason = "Only Linux x86_64 cold restore reads the window.")
    )]
    pub(crate) fn window(&self) -> HotplugWindow {
        self.window
    }

    pub(crate) fn requested(&self) -> u64 {
        self.requested
    }

    pub(crate) fn read_image(
        snapshot: HotplugSnapshot,
        reader: &mut impl io::Read,
    ) -> io::Result<Self> {
        snapshot.validate_static()?;
        let requested = snapshot.requested;
        let window = HotplugWindow {
            base: snapshot.base,
            slots: snapshot.slot_bitmaps.len(),
        };
        let mut slots = vec![None; window.slots];
        let mut plugged = vec![false; window.slots * BLOCKS_PER_SLOT];
        let mut buffer = vec![0u8; MIB as usize];
        for (slot_idx, &bitmap) in snapshot.slot_bitmaps.iter().enumerate() {
            if bitmap == 0 {
                continue;
            }
            let addr = GuestAddress(window.base + slot_idx as u64 * SLOT_SIZE);
            let region = Arc::new(
                GuestRegionMmap::from_range(addr, SLOT_SIZE as usize, None)
                    .map_err(io::Error::other)?,
            );
            let mut bits = bitmap;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                plugged[slot_idx * BLOCKS_PER_SLOT + bit] = true;
                let block_offset = bit as u64 * BLOCK_SIZE;
                for chunk_offset in (0..BLOCK_SIZE).step_by(buffer.len()) {
                    reader.read_exact(&mut buffer)?;
                    region
                        .write_slice(&buffer, MemoryRegionAddress(block_offset + chunk_offset))
                        .map_err(io::Error::other)?;
                }
            }
            slots[slot_idx] = Some(region);
        }
        Ok(Self {
            window,
            requested,
            slots,
            plugged,
        })
    }
}

/// An x86_64 virtio-mem window checked against boot RAM, Linux and KVM.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HotplugWindow {
    base: u64,
    slots: usize,
}

fn boot_end_and_alignment(boot_ranges: &[(GuestAddress, usize)]) -> io::Result<(u64, u64)> {
    let overflow = || io::Error::new(io::ErrorKind::InvalidInput, "hotplug address overflow");
    let boot_end = boot_ranges
        .iter()
        .try_fold(0u64, |highest, (start, size)| {
            let end = start.0.checked_add(*size as u64).ok_or_else(overflow)?;
            Ok::<_, io::Error>(highest.max(end))
        })?;
    // The bundled Linux x86_64 guest uses probe_memory_block_size() with
    // the hypervisor bit set. At 64 GiB it scales up to a divisor of boot_end.
    let alignment = if boot_end < 1 << 36 {
        SLOT_SIZE
    } else {
        (1u64 << boot_end.trailing_zeros().min(31)).max(SLOT_SIZE)
    };
    Ok((boot_end, alignment))
}

impl HotplugWindow {
    fn checked(
        base: u64,
        size: u64,
        physical_end: u64,
        available_slots: usize,
        kind: io::ErrorKind,
    ) -> io::Result<Self> {
        let end = base
            .checked_add(size)
            .ok_or_else(|| io::Error::new(kind, "hotplug address overflow"))?;
        if end > physical_end.min(GUEST_PLUGGABLE_END) {
            return Err(io::Error::new(
                kind,
                "hotplug window exceeds the guest physical address limit",
            ));
        }
        let slots = (size / SLOT_SIZE) as usize;
        if slots > available_slots {
            return Err(io::Error::new(
                kind,
                "hotplug capacity exceeds the available KVM memory slots",
            ));
        }
        Ok(Self { base, slots })
    }

    pub(crate) fn plan(
        boot_ranges: &[(GuestAddress, usize)],
        capacity_mib: u32,
        physical_end: u64,
        available_slots: usize,
    ) -> io::Result<Self> {
        let (boot_end, alignment) = boot_end_and_alignment(boot_ranges)?;
        let size = u64::from(capacity_mib) * MIB;
        if size == 0 || !size.is_multiple_of(alignment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "hotplug capacity must be a positive multiple of {} MiB",
                    alignment / MIB
                ),
            ));
        }
        let base = boot_end
            .max(HOTPLUG_MIN_ADDR)
            .checked_next_multiple_of(alignment)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "hotplug address overflow")
            })?;
        Self::checked(
            base,
            size,
            physical_end,
            available_slots,
            io::ErrorKind::InvalidInput,
        )
    }

    pub(crate) fn validate_restored(
        snapshot: &HotplugSnapshot,
        boot_ranges: &[(GuestAddress, usize)],
        physical_end: u64,
        available_slots: usize,
    ) -> io::Result<Self> {
        snapshot.validate_static()?;
        let (boot_end, alignment) = boot_end_and_alignment(boot_ranges)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let size = snapshot.slot_bitmaps.len() as u64 * SLOT_SIZE;
        if snapshot.base < boot_end.max(HOTPLUG_MIN_ADDR)
            || !snapshot.base.is_multiple_of(alignment)
            || !size.is_multiple_of(alignment)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hotplug snapshot window is misaligned or overlaps boot RAM",
            ));
        }
        Self::checked(
            snapshot.base,
            size,
            physical_end,
            available_slots,
            io::ErrorKind::InvalidData,
        )
    }
}

/// Whether a block range is plugged, unplugged or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockState {
    Plugged,
    Unplugged,
    Mixed,
}

/// The hotplug window, its mapped slots and its plugged blocks.
pub(crate) struct HotplugMemory<V: Vm + ?Sized> {
    vm: Arc<V>,
    view: GuestMemoryView,
    base: u64,
    slots: Vec<Option<Arc<GuestRegionMmap>>>,
    plugged: Vec<bool>,
}

impl<V: Vm + ?Sized> HotplugMemory<V> {
    /// Nothing is mapped or registered in the window until a plug.
    pub(crate) fn new(vm: Arc<V>, view: GuestMemoryView, window: HotplugWindow) -> Self {
        Self {
            vm,
            view,
            base: window.base,
            slots: vec![None; window.slots],
            plugged: vec![false; window.slots * BLOCKS_PER_SLOT],
        }
    }

    /// The first guest address of the window.
    pub(crate) fn base(&self) -> u64 {
        self.base
    }

    /// The window size in bytes.
    pub(crate) fn size(&self) -> u64 {
        self.slots.len() as u64 * SLOT_SIZE
    }

    /// Bytes in plugged blocks.
    pub(crate) fn plugged_bytes(&self) -> u64 {
        self.plugged.iter().filter(|&&plugged| plugged).count() as u64 * BLOCK_SIZE
    }

    /// Bytes in mapped slots: the host memory the guest can reach.
    pub(crate) fn mapped_bytes(&self) -> u64 {
        self.slots.iter().flatten().count() as u64 * SLOT_SIZE
    }

    pub(crate) fn retained_empty_mapped_bytes(&self) -> u64 {
        self.slots
            .iter()
            .zip(self.plugged.as_chunks::<BLOCKS_PER_SLOT>().0)
            .filter(|(mapping, blocks)| mapping.is_some() && !blocks.iter().any(|&plugged| plugged))
            .count() as u64
            * SLOT_SIZE
    }

    /// The block indexes of `count` blocks at `addr`, or `None` when the range
    /// is empty, misaligned or outside the window.
    pub(crate) fn blocks(&self, addr: u64, count: u16) -> Option<Range<usize>> {
        let offset = addr.checked_sub(self.base)?;
        let end = offset.checked_add(u64::from(count) * BLOCK_SIZE)?;
        if count == 0 || !offset.is_multiple_of(BLOCK_SIZE) || end > self.size() {
            return None;
        }
        Some((offset / BLOCK_SIZE) as usize..(end / BLOCK_SIZE) as usize)
    }

    /// The state of `blocks`, which [`Self::blocks`] produced.
    pub(crate) fn state(&self, blocks: Range<usize>) -> BlockState {
        let plugged = self.plugged[blocks.clone()].iter().filter(|&&p| p).count();
        match plugged {
            0 => BlockState::Unplugged,
            n if n == blocks.len() => BlockState::Plugged,
            _ => BlockState::Mixed,
        }
    }

    /// Plugs `blocks`, mapping and registering every slot they need. If mapping
    /// fails, rollback retains backing for any slot KVM cannot unregister.
    /// The block state is unchanged on failure.
    pub(crate) fn plug(&mut self, blocks: Range<usize>) -> io::Result<()> {
        let slots = slots_of(&blocks);
        // A failed rollback may leave an unpublished but registered slot.
        // Reusing it as a published slot would expose RAM through an incomplete view.
        let touches_unpublished_slot = {
            let view = self.view.memory();
            slots
                .clone()
                .filter_map(|slot| self.slots[slot].as_ref())
                .any(|region| !view.address_in_range(region.start_addr()))
        };
        if touches_unpublished_slot {
            return Err(io::Error::other(
                "a failed hotplug rollback retained an unpublished KVM mapping",
            ));
        }
        let mut added = Vec::new();
        for slot in slots {
            if self.slots[slot].is_some() {
                continue;
            }
            match self.map_slot(slot) {
                Ok(region) => added.push((slot, region)),
                Err(error) => {
                    self.release_added(added);
                    return Err(error);
                }
            }
        }
        self.publish_added(added)?;
        self.plugged[blocks].fill(true);
        Ok(())
    }

    /// Captures the window base, target size, and per-slot plugged block bitmaps.
    /// Retained empty slots have no plugged blocks, so their bitmap is zero.
    pub(crate) fn snapshot(&self, requested: u64) -> HotplugSnapshot {
        let slot_bitmaps = self
            .plugged
            .as_chunks::<BLOCKS_PER_SLOT>()
            .0
            .iter()
            .map(|chunk| {
                chunk
                    .iter()
                    .enumerate()
                    .fold(0u64, |mask, (bit, &is_plugged)| {
                        mask | (u64::from(is_plugged) << bit)
                    })
            })
            .collect();
        HotplugSnapshot {
            base: self.base,
            requested,
            slot_bitmaps,
        }
    }

    /// Registers restored slot mappings with KVM and publishes them into the view.
    pub(crate) fn restore_slots(&mut self, restored: RestoredHotplug) -> io::Result<()> {
        if self.base != restored.window.base
            || self.slots.len() != restored.window.slots
            || self.slots.iter().any(Option::is_some)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hotplug memory does not match restored window",
            ));
        }
        let mut added = Vec::new();
        for (slot, region) in restored.slots.into_iter().enumerate() {
            let Some(region) = region else {
                continue;
            };
            // SAFETY: `region` is a private anonymous mapping owned by this
            // struct until unmapped or dropped.
            if let Err(error) = unsafe { self.vm.map_memory(&kvm_region(&region)) } {
                self.release_added(added);
                return Err(io::Error::other(error));
            }
            added.push((slot, region));
        }
        self.publish_added(added)?;
        self.plugged = restored.plugged;
        Ok(())
    }

    fn publish_added(&mut self, added: Vec<(usize, Arc<GuestRegionMmap>)>) -> io::Result<()> {
        if !added.is_empty() {
            let mut regions = added.iter().map(|(_, region)| Arc::clone(region));
            let published = self.publish(|map| {
                regions.try_fold(map, |map, region| {
                    map.insert_region(region).map_err(io::Error::other)
                })
            });
            if let Err(error) = published {
                self.release_added(added);
                return Err(error);
            }
        }
        for (slot, region) in added {
            self.slots[slot] = Some(region);
        }
        Ok(())
    }

    fn release_added(&mut self, added: Vec<(usize, Arc<GuestRegionMmap>)>) {
        for (slot, region) in added.into_iter().rev() {
            self.release(slot, region);
        }
    }

    /// Unplugs `blocks`. A slot left empty is unregistered, removed from the
    /// view and dropped; blocks in a slot that stays mapped are discarded.
    /// A failed unregistration keeps that slot mapped.
    pub(crate) fn unplug(&mut self, blocks: Range<usize>) -> io::Result<()> {
        self.plugged[blocks.clone()].fill(false);
        let mut emptied = Vec::new();
        let mut result = Ok(());
        for slot in slots_of(&blocks) {
            let Some(region) = self.slots[slot].clone() else {
                continue;
            };
            let whole = slot * BLOCKS_PER_SLOT..(slot + 1) * BLOCKS_PER_SLOT;
            if self.plugged[whole.clone()].iter().any(|&p| p) {
                let start = blocks.start.max(whole.start);
                let end = blocks.end.min(whole.end);
                if let Err(error) = discard(&region, start - whole.start, end - start) {
                    result = Err(error);
                }
            } else if let Err(error) = self.vm.unmap_memory(&kvm_region(&region)) {
                result = Err(io::Error::other(error));
            } else {
                emptied.push((slot, region));
            }
        }
        self.remove_empty_slots(emptied);
        result
    }

    /// Unregisters and removes any mapped slot whose blocks are all unplugged.
    pub(crate) fn reclaim_empty_slots(&mut self) -> io::Result<()> {
        let mut emptied = Vec::new();
        let mut result = Ok(());
        for slot in 0..self.slots.len() {
            let Some(region) = self.slots[slot].clone() else {
                continue;
            };
            let whole = slot * BLOCKS_PER_SLOT..(slot + 1) * BLOCKS_PER_SLOT;
            if self.plugged[whole].iter().any(|&p| p) {
                continue;
            }
            if let Err(error) = self.vm.unmap_memory(&kvm_region(&region)) {
                result = Err(io::Error::other(error));
            } else {
                emptied.push((slot, region));
            }
        }
        self.remove_empty_slots(emptied);
        result
    }

    /// Unplugs every block.
    pub(crate) fn unplug_all(&mut self) -> io::Result<()> {
        self.unplug(0..self.plugged.len())
    }

    fn remove_empty_slots(&mut self, emptied: Vec<(usize, Arc<GuestRegionMmap>)>) {
        if emptied.is_empty() {
            return;
        }
        let removed: Vec<_> = emptied.iter().map(|(_, r)| r.start_addr()).collect();
        // Removal cannot fail: KVM no longer maps these slots, so the view
        // and the slot records must follow. A region already missing from
        // the view counts as removed.
        let Ok(()) = self.publish::<Infallible>(|map| {
            Ok(removed.iter().fold(map, |map, &start| {
                map.remove_region(start, SLOT_SIZE)
                    .map(|(map, _)| map)
                    .unwrap_or(map)
            }))
        });
        for (slot, _) in emptied {
            self.slots[slot] = None;
        }
    }

    fn map_slot(&self, slot: usize) -> io::Result<Arc<GuestRegionMmap>> {
        let addr = GuestAddress(self.base + slot as u64 * SLOT_SIZE);
        let region = GuestRegionMmap::from_range(addr, SLOT_SIZE as usize, None)
            .map_err(io::Error::other)?;
        let region = Arc::new(region);
        // SAFETY: the mapping is private anonymous memory this owner keeps
        // alive until the registration is removed; `Drop` leaks it otherwise.
        // Host access goes through vm-memory's volatile API.
        unsafe { self.vm.map_memory(&kvm_region(&region)) }.map_err(io::Error::other)?;
        Ok(region)
    }

    /// Unregisters an unpublished slot, retaining ownership if KVM still maps it.
    fn release(&mut self, slot: usize, region: Arc<GuestRegionMmap>) {
        if self.vm.unmap_memory(&kvm_region(&region)).is_err() {
            tracing::warn!(slot, "retaining a hotplug slot KVM may still map");
            self.slots[slot] = Some(region);
        }
    }

    /// Replaces the view with `update` applied to the current map. Only
    /// `update` can fail.
    fn publish<E>(
        &self,
        update: impl FnOnce(GuestMemoryMmap) -> Result<GuestMemoryMmap, E>,
    ) -> Result<(), E> {
        // The lock only orders writers; a writer that panicked left the view
        // whole, so a poisoned lock is still safe to use.
        let guard = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        let current = GuestMemoryMmap::clone(&self.view.memory());
        guard.replace(update(current)?);
        Ok(())
    }
}

impl<V: Vm + ?Sized> Drop for HotplugMemory<V> {
    fn drop(&mut self) {
        for slot in self.slots.iter_mut() {
            if let Some(region) = slot.take()
                && self.vm.unmap_memory(&kvm_region(&region)).is_err()
            {
                // KVM may still map it; leaking beats freeing guest memory.
                std::mem::forget(region);
            }
        }
    }
}

fn slots_of(blocks: &Range<usize>) -> Range<usize> {
    blocks.start / BLOCKS_PER_SLOT..blocks.end.div_ceil(BLOCKS_PER_SLOT)
}

fn kvm_region(region: &GuestRegionMmap) -> MemoryRegion {
    MemoryRegion {
        guest_addr: region.start_addr().0,
        // vm-memory rejects a failed mmap, so a region pointer is never null.
        host_addr: NonNull::new(region.as_ptr()).expect("mmap returned a null mapping"),
        size: region.len() as usize,
    }
}

/// Returns `count` blocks starting at block `first` of `region` to the host.
fn discard(region: &GuestRegionMmap, first: usize, count: usize) -> io::Result<()> {
    let offset = first as u64 * BLOCK_SIZE;
    let len = count as u64 * BLOCK_SIZE;
    // SAFETY: the range lies inside the private anonymous mapping `region`
    // owns. The guest unplugged these blocks, so dropping their contents is
    // the requested effect; a later access faults in zero pages.
    let result = unsafe {
        libc::madvise(
            region.as_ptr().add(offset as usize).cast(),
            len as usize,
            libc::MADV_DONTNEED,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// The file lives under `tests/` so the suite stays out of the crate's counted
// source; it is still a unit-test module with access to crate-private items.
#[cfg(test)]
#[path = "../tests/hotplug/mod.rs"]
mod tests;
