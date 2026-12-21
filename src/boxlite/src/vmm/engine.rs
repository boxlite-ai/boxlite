//! Vmm trait for engine-specific Box implementations.

use super::InstanceSpec;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use boxlite_shared::errors::BoxliteResult;

/// Build-time guest boot assets embedded in the VMM host binary (`boxlite-shim`).
#[derive(Clone, Copy, Debug, Default)]
pub struct BuiltinBootAssets {
    /// Embedded ELF64 guest kernel bytes, when built into the shim.
    pub kernel: Option<&'static [u8]>,
    /// Embedded uncompressed `newc` cpio initramfs bytes, when built into the shim.
    pub initramfs: Option<&'static [u8]>,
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
