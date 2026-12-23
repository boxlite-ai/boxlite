//! Vmm trait for engine-specific Box implementations.

use super::InstanceSpec;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use boxlite_shared::errors::BoxliteResult;

/// Build-time guest boot assets embedded in the VMM host binary (`boxlite-shim`).
///
/// Use [`Self::new`] for arbitrary `'static` byte slices (for example test
/// fixtures or heap-leaked buffers). Only [`Self::from_embedded_rodata`] marks
/// the slices as eligible for `madvise(MADV_DONTNEED)` after `Native` copies
/// them into guest RAM inside `Vm::new()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinBootAssets {
    kernel: Option<&'static [u8]>,
    initramfs: Option<&'static [u8]>,
    rodata_backed: bool,
}

impl BuiltinBootAssets {
    /// Creates boot assets from arbitrary `'static` slices without allowing
    /// `madvise(MADV_DONTNEED)` page release.
    pub const fn new(kernel: Option<&'static [u8]>, initramfs: Option<&'static [u8]>) -> Self {
        Self {
            kernel,
            initramfs,
            rodata_backed: false,
        }
    }

    /// Creates boot assets backed by read-only, file-backed `.rodata` slices
    /// so `Native` may release their clean page-table entries with
    /// `madvise(MADV_DONTNEED)` after copying them into guest RAM.
    ///
    /// # Safety
    /// Every `Some(bytes)` slice must point into an immutable, read-only,
    /// file-backed mapping that stays valid for the lifetime of the process
    /// (for example `include_bytes!` embedded in a `pub static` item). Passing
    /// anonymous heap memory (such as `Box::leak`) is forbidden because
    /// `MADV_DONTNEED` discards its contents and zero-fills on re-fault.
    pub const unsafe fn from_embedded_rodata(
        kernel: Option<&'static [u8]>,
        initramfs: Option<&'static [u8]>,
    ) -> Self {
        Self {
            kernel,
            initramfs,
            rodata_backed: true,
        }
    }

    /// Returns the embedded ELF64 guest kernel bytes, when present.
    pub const fn kernel(&self) -> Option<&'static [u8]> {
        self.kernel
    }

    /// Returns the embedded uncompressed `newc` cpio initramfs bytes, when present.
    pub const fn initramfs(&self) -> Option<&'static [u8]> {
        self.initramfs
    }

    /// Whether the slices were asserted to live in immutable file-backed
    /// `.rodata` via [`Self::from_embedded_rodata`].
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) const fn is_rodata_backed(&self) -> bool {
        self.rodata_backed
    }
}

/// Computes the strictly interior page-aligned `(start, len)` subrange inside
/// `[ptr, ptr + len)`.
///
/// Returns `None` when `page_size` is zero or not a power of two, `len` is
/// zero, integer arithmetic overflows, or no full page fits inside the range.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) fn interior_page_aligned_range(
    ptr: usize,
    len: usize,
    page_size: usize,
) -> Option<(usize, usize)> {
    if page_size == 0 || !page_size.is_power_of_two() || len == 0 {
        return None;
    }
    let end = ptr.checked_add(len)?;
    let mask = page_size - 1;
    let aligned_start = ptr.checked_add(mask)? & !mask;
    let aligned_end = end & !mask;
    if aligned_end <= aligned_start {
        return None;
    }
    Some((aligned_start, aligned_end - aligned_start))
}

/// Configuration options for creating VMM engines.
///
/// This struct contains engine-specific configuration that is needed
/// to create and initialize a VMM engine instance. Unlike BoxliteOptions
/// (which manages runtime-level paths and state), VmmConfig focuses
/// on Box-specific settings like resource limits and library locations.
#[derive(Clone, Debug)]
pub struct VmmConfig {
    /// Number of CPUs to allocate to Boxes (see vm_defaults::DEFAULT_CPUS)
    pub cpus: Option<u8>,

    /// Memory in MiB to allocate to Boxes (see vm_defaults::DEFAULT_MEMORY_MIB)
    pub memory_mib: Option<u32>,

    /// Built-in boot assets embedded in the host shim binary.
    pub builtin_boot_assets: BuiltinBootAssets,
}

impl Default for VmmConfig {
    fn default() -> Self {
        Self {
            cpus: Some(DEFAULT_CPUS),
            memory_mib: Some(DEFAULT_MEMORY_MIB),
            builtin_boot_assets: BuiltinBootAssets::default(),
        }
    }
}

impl VmmConfig {
    /// Create new VmmConfig with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the number of CPUs
    pub fn with_cpus(mut self, cpus: u8) -> Self {
        self.cpus = Some(cpus);
        self
    }

    /// Set the memory in MiB
    pub fn with_memory_mib(mut self, memory_mib: u32) -> Self {
        self.memory_mib = Some(memory_mib);
        self
    }

    /// Set the built-in boot assets embedded in the shim binary.
    pub fn with_builtin_boot_assets(mut self, assets: BuiltinBootAssets) -> Self {
        self.builtin_boot_assets = assets;
        self
    }
}

/// A configured VMM instance ready to be executed.
///
/// `VmmInstance` represents a fully configured Box that has been created
/// but not yet started. Call `enter()` to transfer control to the Box.
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
pub struct VmmInstance {
    run: super::lifecycle::VmRun,
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
impl VmmInstance {
    /// Create a new VmmInstance from its prepared run.
    pub(crate) fn new(run: super::lifecycle::VmRun) -> Self {
        Self { run }
    }

    /// Transfer control to the Box and run until it exits.
    ///
    /// This method may never return (process takeover), depending on the engine.
    /// For some engines, this will completely hijack the calling process
    /// and transform it into the Box process.
    ///
    /// # Returns
    /// * `Ok(())` - Box exited successfully (if process takeover allows return)
    /// * `Err(...)` - Box failed to start or encountered an error
    pub fn enter(self) -> BoxliteResult<()> {
        self.run.run().map(|_| ()).map_err(Into::into)
    }

    /// A stop request for this run, for the shim's signal thread.
    ///
    /// The returned function reports `true` only when the VM of this run has
    /// registered its control object and accepted the stop. It reports `false`
    /// while the VM is not built, after the run ended, for an engine that
    /// registers no control object, or when the stop fails; the caller then
    /// keeps its own signal path. The function owns its handle, so it may
    /// outlive the instance, and it never waits for the control listener or
    /// for the guest.
    pub fn stop_callback(&self) -> impl Fn() -> bool + Send + Sync + 'static + use<> {
        let stop = self.run.stop_handle();
        move || {
            stop.stop_if_ready().unwrap_or_else(|error| {
                tracing::warn!(%error, "VM stop failed, falling back to SIGTERM");
                false
            })
        }
    }
}

/// A build without an engine cannot create an instance.
#[cfg(not(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
)))]
pub enum VmmInstance {}

#[cfg(not(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
)))]
impl VmmInstance {
    pub fn enter(self) -> BoxliteResult<()> {
        match self {}
    }
}

/// Engine-specific VMM implementation that handles Box creation and configuration.
///
/// Vmm implementations are responsible for creating and configuring
/// Box instances with the provided configuration. This trait encapsulates
/// the engine-specific logic for Box initialization.
pub trait Vmm {
    /// Create and configure a Box instance with the given configuration.
    ///
    /// This method prepares the Box for execution but does not start it.
    /// Call `enter()` on the returned VmmInstance to transfer control.
    ///
    /// # Arguments
    /// * `config` - The Box configuration
    ///
    /// # Returns
    /// * `Ok(VmmInstance)` - Successfully created Box instance
    /// * `Err(...)` - Failed to create or configure the Box
    fn create(&mut self, config: InstanceSpec) -> BoxliteResult<VmmInstance>;
}

#[cfg(test)]
mod tests {
    use super::interior_page_aligned_range;

    const PAGE: usize = 4096;

    #[test]
    fn empty_slice_returns_none() {
        assert_eq!(interior_page_aligned_range(0x1000, 0, PAGE), None);
        assert_eq!(interior_page_aligned_range(0x1234, 0, PAGE), None);
    }

    #[test]
    fn smaller_than_page_returns_none() {
        assert_eq!(interior_page_aligned_range(0x1000, PAGE - 1, PAGE), None);
        assert_eq!(interior_page_aligned_range(0x1001, 128, PAGE), None);
    }

    #[test]
    fn crossing_two_pages_without_full_page_returns_none() {
        assert_eq!(
            interior_page_aligned_range(0x1001, 2 * PAGE - 2, PAGE),
            None
        );
    }

    #[test]
    fn exact_page_aligned_range_is_preserved() {
        assert_eq!(
            interior_page_aligned_range(0x2000, 3 * PAGE, PAGE),
            Some((0x2000, 3 * PAGE))
        );
    }

    #[test]
    fn unaligned_multi_page_shrinks_to_interior_pages() {
        assert_eq!(
            interior_page_aligned_range(0x1001, 2 * PAGE - 1, PAGE),
            Some((0x2000, PAGE))
        );
        assert_eq!(
            interior_page_aligned_range(0x1001, 3 * PAGE - 2, PAGE),
            Some((0x2000, PAGE))
        );
        assert_eq!(
            interior_page_aligned_range(0x1001, 4 * PAGE, PAGE),
            Some((0x2000, 3 * PAGE))
        );
    }

    #[test]
    fn overflow_and_invalid_page_size_return_none() {
        assert_eq!(interior_page_aligned_range(usize::MAX, 1, PAGE), None);
        assert_eq!(interior_page_aligned_range(usize::MAX - 10, 10, PAGE), None);
        assert_eq!(interior_page_aligned_range(0x1000, PAGE, 0), None);
        assert_eq!(interior_page_aligned_range(0x1000, PAGE, 3000), None);
    }

    #[test]
    fn builtin_boot_assets_tracks_rodata_backing() {
        static KERNEL: &[u8] = b"\x7fELF";
        static INITRAMFS: &[u8] = b"070701";

        let default_assets = super::BuiltinBootAssets::default();
        assert!(!default_assets.is_rodata_backed());
        assert_eq!(default_assets.kernel(), None);
        assert_eq!(default_assets.initramfs(), None);

        let safe_assets = super::BuiltinBootAssets::new(Some(KERNEL), Some(INITRAMFS));
        assert!(!safe_assets.is_rodata_backed());
        assert_eq!(safe_assets.kernel(), Some(KERNEL));
        assert_eq!(safe_assets.initramfs(), Some(INITRAMFS));

        // SAFETY: `KERNEL` and `INITRAMFS` are immutable static literals in `.rodata`.
        let rodata_assets = unsafe {
            super::BuiltinBootAssets::from_embedded_rodata(Some(KERNEL), Some(INITRAMFS))
        };
        assert!(rodata_assets.is_rodata_backed());
        assert_eq!(rodata_assets.kernel(), Some(KERNEL));
        assert_eq!(rodata_assets.initramfs(), Some(INITRAMFS));
    }
}
