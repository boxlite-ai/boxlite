// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Backing-memory ownership and guest address layout.
//!
//! [`GuestRam`] allocates the RAM a VM uses and registers it with the host
//! hypervisor. It releases the backing once every registration is removed or
//! the VM and its vCPUs are closed. A `GuestRam` dropped while a registration may
//! still exist leaks the backing, so the host VM never references freed memory.
//! Devices hold clones of the shared [`GuestMemoryView`] and load snapshots
//! for guest access through vm-memory's volatile API.

use std::{fs::File, io, ptr::NonNull, sync::Arc};

use boxlite_hypervisor::{MemoryRegion, Vm};
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
use vm_memory::Bytes;
use vm_memory::{
    FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryRegion, GuestRegionMmap,
    VolatileSlice, mmap::MmapRegionBuilder,
};

use crate::error::{Error, Result};

/// The guest memory type every host-side user shares. Dirty-page tracking
/// (M8) changes this alias rather than every holder.
pub(crate) type GuestMemoryMmap = vm_memory::GuestMemoryMmap<()>;

/// The replaceable guest memory map host-side users share.
///
/// [`GuestAddressSpace::memory`] loads the current snapshot. A caller loads it
/// once per unit of work, such as one worker event, and drops it before
/// returning, so a later replacement of the map becomes visible to the next
/// unit. A held snapshot keeps every region it names mapped until it drops.
pub(crate) type GuestMemoryView = vm_memory::GuestMemoryAtomic<GuestMemoryMmap>;

/// Bytes per MiB.
const MIB: u64 = 1 << 20;

/// Alignment of guest RAM ranges, independent of the host page size.
const GUEST_PAGE_SIZE: u64 = 4 << 10;

/// Where the x86_64 32-bit MMIO hole begins: the VMM design and Firecracker
/// both reserve the gigabyte below 4 GiB for devices.
pub(crate) const MMIO_HOLE_START: u64 = 0xC000_0000;
/// End of the x86_64 32-bit MMIO hole and starting GPA of high RAM.
const MMIO_HOLE_END: u64 = 0x1_0000_0000;

/// Guest RAM starts at `start` and skips the optional half-open MMIO hole.
#[derive(Debug)]
pub(crate) struct RamLayout {
    start: u64,
    hole: Option<(u64, u64)>,
}

impl RamLayout {
    /// Compute the nonempty RAM ranges without allocating guest backing.
    /// The RAM start, size and any hole endpoints must be guest-page aligned.
    pub(crate) fn ranges(&self, size: u64) -> io::Result<Vec<(GuestAddress, usize)>> {
        assert!(self.start.is_multiple_of(GUEST_PAGE_SIZE));
        if !size.is_multiple_of(GUEST_PAGE_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "guest RAM size is not page-aligned",
            ));
        }
        let (low_len, high) = if let Some((hole_start, hole_end)) = self.hole {
            assert!(hole_start.is_multiple_of(GUEST_PAGE_SIZE));
            assert!(hole_end.is_multiple_of(GUEST_PAGE_SIZE));
            let low_capacity = hole_start
                .checked_sub(self.start)
                .filter(|_| hole_start < hole_end)
                .ok_or_else(|| io::Error::other("invalid guest RAM hole"))?;
            let high = size.checked_sub(low_capacity).map(|len| (hole_end, len));
            (size.min(low_capacity), high)
        } else {
            (size, None)
        };

        std::iter::once((self.start, low_len))
            .chain(high)
            .filter(|&(_, len)| len != 0)
            .map(|(start, len)| {
                start
                    .checked_add(len)
                    .ok_or_else(|| io::Error::other("guest RAM end GPA overflows"))?;
                Ok((
                    GuestAddress(start),
                    usize::try_from(len).map_err(io::Error::other)?,
                ))
            })
            .collect()
    }
}

#[cfg_attr(
    not(any(test, target_arch = "x86_64")),
    expect(dead_code, reason = "Cross-architecture RAM layout test input.")
)]
pub(crate) const X86_LAYOUT: RamLayout = RamLayout {
    start: 0,
    hole: Some((MMIO_HOLE_START, MMIO_HOLE_END)),
};
#[cfg_attr(
    not(any(test, target_arch = "aarch64")),
    expect(dead_code, reason = "Cross-architecture RAM layout test input.")
)]
// The interrupt controller, UART, RTC and device windows sit below RAM.
pub(crate) const ARM64_LAYOUT: RamLayout = RamLayout {
    start: 0x8000_0000,
    hole: None,
};

#[cfg(target_arch = "x86_64")]
const LAYOUT: RamLayout = X86_LAYOUT;
#[cfg(target_arch = "aarch64")]
const LAYOUT: RamLayout = ARM64_LAYOUT;

/// Guest physical address of the first RAM byte, for layout assertions.
#[cfg(test)]
pub(crate) const RAM_START: u64 = LAYOUT.start;

/// The guest RAM ranges for `memory_mib` on the target architecture.
pub(crate) fn ram_ranges(memory_mib: u32) -> Vec<(GuestAddress, usize)> {
    // Every u32 MiB count fits in usize on supported 64-bit hosts, and adding
    // either layout's start or hole cannot overflow the GPA space.
    LAYOUT
        .ranges(u64::from(memory_mib) * MIB)
        .expect("u32 MiB fits the target RAM layout")
}

/// Checks each nonempty RAM range against an exclusive GPA limit.
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
    expect(dead_code, reason = "Only Linux x86_64 preflights the RAM layout yet.")
)]
pub(crate) fn check_ram_end(
    memory_mib: u32,
    ranges: &[(GuestAddress, usize)],
    limit_end: u64,
    limit_name: &'static str,
) -> Result<()> {
    for &(start, len) in ranges.iter().filter(|(_, len)| *len != 0) {
        let end = start.0.checked_add(len as u64);
        if end.is_none_or(|end| end > limit_end) {
            return Err(Error::GuestMemoryAddressLimit {
                memory_mib,
                // An overflowing end cannot be represented in the error.
                end: end.unwrap_or(u64::MAX),
                limit_end,
                limit: limit_name,
            });
        }
    }
    Ok(())
}

/// Query once per reporting device; a failed query must not guess granularity.
pub(crate) fn host_page_size() -> io::Result<usize> {
    // SAFETY: sysconf only queries a numeric host setting.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size <= 0 {
        return Err(io::Error::other(
            "sysconf(_SC_PAGESIZE) did not return a positive size",
        ));
    }
    Ok(size as usize)
}

/// How the VMM returns guest-reported free pages to the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReclaimPolicy {
    /// Discard the pages now with `MADV_DONTNEED`. On private anonymous
    /// mappings a later guest access faults in a fresh zero page; on private
    /// file-backed mappings it discards private COW pages and reverts to the
    /// read-only backing file without modifying it.
    #[default]
    Immediate,
    /// Mark private anonymous pages reclaimable with `MADV_FREE` (Linux). The
    /// kernel discards them only under memory pressure, so a guest that reuses
    /// them first does not fault. Linux may skip a range that covers only part
    /// of a large folio; guest pageblock-order reports normally cover whole
    /// blocks. Private file-backed mappings and non-Linux hosts use
    /// `MADV_DONTNEED` (`Self::Immediate`).
    Lazy,
}

/// Validated metadata borrowing a live mapping, never its contents.
#[derive(Clone, Copy)]
pub(crate) struct ReclaimRange<'a> {
    slice: VolatileSlice<'a>,
    pub(crate) offset: usize,
    pub(crate) len: usize,
    pub(crate) host_start: usize,
    file_backed: bool,
}

impl<'a> ReclaimRange<'a> {
    pub(crate) fn new(
        memory: &'a GuestMemoryMmap,
        address: GuestAddress,
        len: usize,
        page_size: usize,
    ) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid report backing or range",
            )
        };
        if len == 0 || page_size == 0 || address.0.checked_add(len as u64).is_none() {
            return Err(invalid());
        }
        let (mapping, region_address) = memory.to_region_addr(address).ok_or_else(invalid)?;
        let flags = mapping.flags();
        let is_anon = mapping.file_offset().is_none() && flags & libc::MAP_ANONYMOUS != 0;
        let is_file = mapping.file_offset().is_some() && flags & libc::MAP_ANONYMOUS == 0;
        if !mapping.owned()
            || !(is_anon || is_file)
            || flags & libc::MAP_PRIVATE == 0
            || flags & libc::MAP_SHARED != 0
            || mapping.is_hugetlbfs() == Some(true)
        {
            return Err(invalid());
        }
        #[cfg(target_os = "linux")]
        if flags & libc::MAP_HUGETLB != 0 {
            return Err(invalid());
        }
        // get_slice proves the entire raw range belongs to one region, even
        // when a neighbouring region has an adjacent GPA.
        let slice = mapping
            .get_slice(region_address, len)
            .map_err(|_| invalid())?;
        let start = slice.ptr_guard().as_ptr() as usize;
        start.checked_add(len).ok_or_else(invalid)?;
        let (offset, aligned_len) = interior_pages(start, len, page_size);
        let host_start = start.checked_add(offset).ok_or_else(invalid)?;
        host_start.checked_add(aligned_len).ok_or_else(invalid)?;
        Ok(Self {
            slice,
            offset,
            len: aligned_len,
            host_start,
            file_backed: is_file,
        })
    }

    pub(crate) fn reclaim(self, policy: ReclaimPolicy) -> io::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        let guard = self.slice.ptr_guard_mut();
        #[cfg(target_os = "linux")]
        let advice = match (self.file_backed, policy) {
            (true, _) | (false, ReclaimPolicy::Immediate) => libc::MADV_DONTNEED,
            (false, ReclaimPolicy::Lazy) => libc::MADV_FREE,
        };
        #[cfg(not(target_os = "linux"))]
        let advice = {
            let _ = (self.file_backed, policy);
            libc::MADV_DONTNEED
        };
        // SAFETY: validation proved owned private backing (anonymous or
        // file-backed) and a checked inward-aligned subrange. The borrowed
        // volatile slice and guard keep the mapping alive; no references to
        // contents are formed. On Linux, `MADV_FREE` only marks anonymous
        // ranges reclaimable (the kernel drops them under pressure, and a write
        // before then cancels the marking), while `MADV_DONTNEED` on private
        // file-backed mappings discards COW dirty pages without modifying the
        // backing file.
        let result =
            unsafe { libc::madvise(guard.as_ptr().add(self.offset).cast(), self.len, advice) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn interior_pages(start: usize, len: usize, page_size: usize) -> (usize, usize) {
    let offset = (page_size - start % page_size) % page_size;
    let remaining = len.saturating_sub(offset);
    (offset.min(len), remaining / page_size * page_size)
}

/// Returns `true` if every byte in `bytes` is zero.
#[cfg_attr(
    not(any(test, all(target_os = "linux", target_arch = "x86_64"))),
    expect(dead_code, reason = "Only Linux x86_64 exports snapshots yet.")
)]
pub(crate) fn is_all_zero(bytes: &[u8]) -> bool {
    let (chunks, remainder) = bytes.as_chunks::<16>();
    chunks.iter().all(|c| u128::from_ne_bytes(*c) == 0) && remainder.iter().all(|&b| b == 0)
}

/// Environment variable opting cold anonymous guest RAM into `MADV_HUGEPAGE`.
#[cfg(target_os = "linux")]
const VMM_USE_THP_ENV: &str = "BOXLITE_VMM_USE_THP";

/// Returns `true` only when `BOXLITE_VMM_USE_THP` is explicitly set to `"1"`.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn parse_vmm_use_thp(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

#[cfg(target_os = "linux")]
fn advise_cold_ram_hugepage(memory: &GuestMemoryMmap) {
    if !parse_vmm_use_thp(std::env::var_os(VMM_USE_THP_ENV).as_deref()) {
        return;
    }
    for region in memory.iter() {
        let len = region.len() as usize;
        if len == 0 {
            continue;
        }
        // SAFETY: `region` is a freshly allocated, owned, private anonymous
        // mapping created by `GuestMemoryMmap::from_ranges` in `GuestRam::new`.
        // `MADV_HUGEPAGE` only hints the kernel on page backing for this live
        // mapping and forms no Rust references to guest bytes.
        let result = unsafe { libc::madvise(region.as_ptr().cast(), len, libc::MADV_HUGEPAGE) };
        if result != 0 {
            tracing::warn!(
                guest_addr = region.start_addr().0,
                len,
                error = %io::Error::last_os_error(),
                "failed to apply MADV_HUGEPAGE to cold guest RAM"
            );
        }
    }
}

/// Guest RAM owned by the VMM.
#[derive(Debug)]
pub(crate) struct GuestRam {
    memory: GuestMemoryView,
    /// The boot RAM map. `GuestRam` registers and releases exactly these
    /// regions, whatever later views add or remove.
    boot_memory: Arc<GuestMemoryMmap>,
    /// Regions `0..mapped`, in ascending address order, may still have
    /// mappings with the host VM.
    mapped: usize,
}

impl GuestRam {
    /// Allocates zero-filled anonymous memory for `ranges`, which must be
    /// ascending and non-overlapping. Nothing is registered yet.
    /// `GuestMemoryMmap::from_ranges` calls `MmapRegion::new` separately for
    /// each region: fresh owned `MAP_PRIVATE | MAP_ANONYMOUS` mappings, without
    /// files, raw pointers or hugetlb. On Linux, when `BOXLITE_VMM_USE_THP=1`,
    /// this applies best-effort `MADV_HUGEPAGE` to each newly allocated
    /// anonymous region. Distinct live allocations have disjoint
    /// host virtual ranges; this constructor creates no second GPA/HVA view of
    /// one allocation. Snapshots retain the same mapping. Kernel zero-page
    /// sharing or COW does not create another VMM mapping. Reporting accepts
    /// owned private mappings (anonymous or file-backed) and rejects shared,
    /// non-owned, or hugetlb backings.
    pub(crate) fn new(ranges: &[(GuestAddress, usize)]) -> Result<Self> {
        let bytes = ranges.iter().map(|(_, size)| *size as u64).sum();
        let memory =
            GuestMemoryMmap::from_ranges(ranges).map_err(|source| Error::AllocateMemory {
                bytes,
                source: io::Error::other(source),
            })?;
        #[cfg(target_os = "linux")]
        advise_cold_ram_hugepage(&memory);
        let boot_memory = Arc::new(memory);
        Ok(Self {
            memory: GuestMemoryView::from(Arc::clone(&boot_memory)),
            boot_memory,
            mapped: 0,
        })
    }

    /// Maps `ranges` from a packed regular `file` using `MAP_PRIVATE` with
    /// `PROT_READ | PROT_WRITE`, allowing read-only file pages to be demand-paged
    /// and shared across VMs while guest writes remain isolated via COW.
    ///
    /// `ranges` must be non-empty, ascending, non-overlapping, with nonzero
    /// host-page-aligned sizes whose sum equals `file`'s exact byte length.
    /// The backing file must remain unmodified and untruncated while the
    /// mapping is live. Nothing is registered with the hypervisor yet.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Production snapshot restore uses from_file_with_len; kept for RAM mapping tests."
        )
    )]
    pub(crate) fn from_file(ranges: &[(GuestAddress, usize)], file: File) -> Result<Self> {
        Self::from_file_inner(ranges, file, None)
    }

    /// Maps the boot RAM prefix `[0..sum(ranges))` with `MAP_PRIVATE` after
    /// verifying that `file` is a regular file of length `expected_file_len`.
    /// Callers read any snapshot tail (for example, v3 hotplug blocks) at or
    /// after `sum(ranges)`.
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        expect(dead_code, reason = "Only Linux x86_64 restores snapshots yet.")
    )]
    pub(crate) fn from_file_with_len(
        ranges: &[(GuestAddress, usize)],
        file: File,
        expected_file_len: u64,
    ) -> Result<Self> {
        Self::from_file_inner(ranges, file, Some(expected_file_len))
    }

    fn from_file_inner(
        ranges: &[(GuestAddress, usize)],
        file: File,
        expected_file_len: Option<u64>,
    ) -> Result<Self> {
        if ranges.is_empty() {
            return Err(Error::AllocateMemory {
                bytes: 0,
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "guest RAM ranges must not be empty",
                ),
            });
        }

        let mut total_bytes = 0u64;
        let mut prev_end: Option<u64> = None;
        for &(guest_addr, size) in ranges {
            if size == 0 {
                return Err(Error::AllocateMemory {
                    bytes: 0,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "guest RAM range size must be nonzero",
                    ),
                });
            }
            let end =
                guest_addr
                    .0
                    .checked_add(size as u64)
                    .ok_or_else(|| Error::AllocateMemory {
                        bytes: total_bytes,
                        source: io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "guest RAM range end GPA overflows",
                        ),
                    })?;
            if prev_end.is_some_and(|prev| guest_addr.0 < prev) {
                return Err(Error::AllocateMemory {
                    bytes: total_bytes,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "guest RAM ranges must be ascending and non-overlapping",
                    ),
                });
            }
            prev_end = Some(end);
            total_bytes =
                total_bytes
                    .checked_add(size as u64)
                    .ok_or_else(|| Error::AllocateMemory {
                        bytes: u64::MAX,
                        source: io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "guest RAM total length overflows",
                        ),
                    })?;
        }

        let page_size = host_page_size().map_err(|source| Error::AllocateMemory {
            bytes: total_bytes,
            source,
        })?;
        let mut check_offset = 0u64;
        for &(_, size) in ranges {
            if !size.is_multiple_of(page_size) || !check_offset.is_multiple_of(page_size as u64) {
                return Err(Error::AllocateMemory {
                    bytes: total_bytes,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "guest RAM range is not host-page aligned",
                    ),
                });
            }
            check_offset += size as u64;
        }

        let meta = file.metadata().map_err(|source| Error::AllocateMemory {
            bytes: total_bytes,
            source,
        })?;
        if !meta.is_file() {
            return Err(Error::AllocateMemory {
                bytes: total_bytes,
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "snapshot memory backing must be a regular file",
                ),
            });
        }
        let expected_len = match expected_file_len {
            Some(expected) if expected < total_bytes => {
                return Err(Error::AllocateMemory {
                    bytes: total_bytes,
                    source: io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "snapshot memory expected length {expected} is smaller than RAM size {total_bytes}"
                        ),
                    ),
                });
            }
            Some(expected) => expected,
            None => total_bytes,
        };
        if meta.len() != expected_len {
            return Err(Error::AllocateMemory {
                bytes: total_bytes,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "snapshot memory file length {} does not match expected size {expected_len}",
                        meta.len()
                    ),
                ),
            });
        }

        let file = Arc::new(file);
        let mut regions = Vec::with_capacity(ranges.len());
        let mut file_offset = 0u64;
        for &(guest_addr, size) in ranges {
            let region = MmapRegionBuilder::<()>::new(size)
                .with_file_offset(FileOffset::from_arc(Arc::clone(&file), file_offset))
                .with_mmap_prot(libc::PROT_READ | libc::PROT_WRITE)
                .with_mmap_flags(libc::MAP_PRIVATE)
                .build()
                .map_err(|source| Error::AllocateMemory {
                    bytes: total_bytes,
                    source: io::Error::other(source),
                })?;
            let region =
                GuestRegionMmap::new(region, guest_addr).ok_or_else(|| Error::AllocateMemory {
                    bytes: total_bytes,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "guest RAM region end GPA overflows",
                    ),
                })?;
            regions.push(region);
            file_offset += size as u64;
        }

        let memory =
            GuestMemoryMmap::from_regions(regions).map_err(|source| Error::AllocateMemory {
                bytes: total_bytes,
                source: io::Error::other(source),
            })?;
        let boot_memory = Arc::new(memory);
        Ok(Self {
            memory: GuestMemoryView::from(Arc::clone(&boot_memory)),
            boot_memory,
            mapped: 0,
        })
    }

    /// The shared guest memory view every host-side user clones.
    pub(crate) fn memory(&self) -> &GuestMemoryView {
        &self.memory
    }

    /// The map used by the boot loader and host VM registrations.
    pub(crate) fn boot_memory(&self) -> &Arc<GuestMemoryMmap> {
        &self.boot_memory
    }

    /// The guest RAM ranges this instance backs, in ascending guest order.
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64")),
        expect(dead_code, reason = "Only Linux x86_64 prepares boot data yet.")
    )]
    pub(crate) fn ranges(&self) -> impl Iterator<Item = (GuestAddress, usize)> + '_ {
        self.boot_memory()
            .iter()
            .map(|region| (region.start_addr(), region.len() as usize))
    }

    /// Fills fresh RAM in ascending GPA order from the packed image.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn read_image(&self, source: &mut impl io::Read) -> Result<()> {
        const CHUNK: usize = MIB as usize;
        let mut buffer = vec![0; CHUNK];
        for (start, size) in self.ranges() {
            for offset in (0..size).step_by(CHUNK) {
                let chunk = &mut buffer[..CHUNK.min(size - offset)];
                source.read_exact(chunk).map_err(Error::Snapshot)?;
                self.boot_memory()
                    .write_slice(chunk, GuestAddress(start.0 + offset as u64))
                    .map_err(|error| Error::Snapshot(io::Error::other(error)))?;
            }
        }
        Ok(())
    }

    /// Each RAM range as the hypervisor registers it, in ascending guest order.
    pub(crate) fn regions(&self) -> impl Iterator<Item = MemoryRegion> + '_ {
        self.boot_memory().iter().map(|region| MemoryRegion {
            guest_addr: region.start_addr().0,
            // vm-memory rejects a failed mmap, so a region pointer is never null.
            host_addr: NonNull::new(region.as_ptr()).expect("mmap returned a null mapping"),
            size: region.len() as usize,
        })
    }

    /// Registers every region with `vm`, lowest address first. On failure,
    /// attempts to remove any registrations and returns the original error.
    ///
    /// # Panics
    ///
    /// Panics if regions are already registered: one backing may back only
    /// one guest range in one VM.
    pub(crate) fn map<V: Vm + ?Sized>(&mut self, vm: &V) -> Result<()> {
        assert!(self.mapped == 0, "guest RAM is already mapped");
        let regions: Vec<MemoryRegion> = self.regions().collect();
        for region in &regions {
            // SAFETY: the region is an owned private mapping (anonymous or
            // file-backed) this `GuestRam` owns, and it backs only this guest
            // range. The backing stays mapped until all registrations are
            // removed or the VM and its vCPUs close. `Drop` leaks it if a
            // registration may still exist. Host-side access goes through
            // vm-memory's volatile API on `memory`, never through Rust
            // references.
            if let Err(error) = unsafe { vm.map_memory(region) } {
                // The backend may keep slices it registered before the failure. Count this
                // region so the rollback below attempts it too; a failed removal keeps the
                // backing alive.
                self.mapped += 1;
                if let Err(rollback) = self.unmap(vm) {
                    tracing::warn!(?rollback, "failed to roll back guest RAM mappings");
                }
                return Err(error.into());
            }
            self.mapped += 1;
        }
        Ok(())
    }

    /// Removes the registered regions, highest address first. A failure keeps
    /// that region and the ones below it registered; calling again retries.
    pub(crate) fn unmap<V: Vm + ?Sized>(&mut self, vm: &V) -> Result<()> {
        while self.mapped > 0 {
            let region = self
                .regions()
                .nth(self.mapped - 1)
                .expect("registered region");
            vm.unmap_memory(&region)?;
            self.mapped -= 1;
        }
        Ok(())
    }

    /// Allows the backing to be freed on drop after its host VM has closed.
    ///
    /// # Safety
    ///
    /// The VM that registered this RAM and all its vCPUs must have been
    /// dropped, and all host-side users must have stopped accessing the RAM.
    pub(crate) unsafe fn release_after_vm_close(&mut self) {
        self.mapped = 0;
    }
}

impl Drop for GuestRam {
    fn drop(&mut self) {
        if self.mapped > 0 {
            // The host VM may still reference the range; leaking beats freeing
            // memory the guest can still write.
            std::mem::forget(Arc::clone(&self.boot_memory));
        }
    }
}

// The file lives under `tests/` so the suite stays out of the crate's counted
// source; it is still a unit-test module with access to crate-private items.
#[cfg(test)]
#[path = "../tests/memory/mod.rs"]
mod tests;
