//! Native - VMM implementation on `boxlite-vmm`.
//!
//! `create` translates the `InstanceSpec` into a `VmConfig` for cold boot or a
//! `RestoreConfig` for snapshot restore; `run` builds or restores the VM,
//! registers its control object and runs it until the guest resets, powers off,
//! or a stop request ends it.

use std::{
    collections::HashMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::experimental::custom_kernel::KernelFormat;
use crate::rootfs::guest::Strategy;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::vmm::controller::mount_control::Registry;
pub(crate) use crate::vmm::native_cmdline::{build_cmdline, needs_vsock_bridge};
use crate::vmm::{
    BuiltinBootAssets, CheckpointFiles, CheckpointTarget, ControlMount, DiskFormat, InstanceSpec,
    MemoryStatus, MountRegistration, MountRequestId, RunContext, VmControl, VmExitReason,
    VmInstance, VmStatus, Vmm, VmmConfig, VmmError, VmmInstance, VmmKind, VmmResult,
    lifecycle::VmRun, registry::EngineFactoryRegistration,
};
use boxlite_shared::constants::mount_tags::AGGREGATE;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use boxlite_vmm::{
    BootBlob, DiskConfig, FsConfig, FsShareConfig, NetConfig, RestoreConfig, Vm, VmConfig, VmExit,
    VsockConfig,
};
use parking_lot::{Mutex, MutexGuard};

/// The native engine; carries built-in boot asset slices supplied by the shim.
#[derive(Debug)]
pub struct Native {
    builtin_boot_assets: BuiltinBootAssets,
}

impl Native {
    /// Create the engine; `boxlite-vmm` probes the host in `Vm::new`.
    pub fn new(options: VmmConfig) -> BoxliteResult<Self> {
        Ok(Self {
            builtin_boot_assets: options.builtin_boot_assets,
        })
    }
}

enum LaunchMode {
    Boot(VmConfig),
    Restore {
        files: CheckpointFiles,
        config: RestoreConfig,
    },
}

/// A configured native VM, ready to run.
pub(super) struct NativeVmmInstance {
    mode: LaunchMode,
    console: Option<PathBuf>,
    release_builtin_assets: bool,
    signal_ready_on_restore: bool,
    ready_socket_path: Option<PathBuf>,
}

impl NativeVmmInstance {
    pub(super) fn create_with_assets(
        spec: InstanceSpec,
        builtin_boot_assets: BuiltinBootAssets,
    ) -> VmmResult<Self> {
        let signal_ready_on_restore = spec.signal_ready_on_restore;
        let ready_socket_path = if signal_ready_on_restore {
            match &spec.ready_transport {
                boxlite_shared::BoxTransport::Unix { socket_path } => Some(socket_path.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (mode, release_builtin_assets) = match spec.checkpoint_restore.clone() {
            Some(files) => {
                let config = build_restore_config(&spec)?;
                tracing::info!(
                    disks = config.disks.len(),
                    rebind_fs_roots = config.rebind_fs_roots,
                    state = %files.state_path.display(),
                    memory = %files.memory_path.display(),
                    "native VM restore configured"
                );
                (LaunchMode::Restore { files, config }, false)
            }
            None => {
                let release_builtin_assets = builtin_boot_assets.is_rodata_backed();
                let config = build_config_with(&spec, builtin_boot_assets)?;
                tracing::info!(
                    vcpus = config.vcpu_count,
                    memory_mib = config.memory_mib,
                    disks = config.disks.len(),
                    kernel = %config.kernel,
                    "native VM configured"
                );
                (LaunchMode::Boot(config), release_builtin_assets)
            }
        };
        Ok(Self {
            mode,
            console: spec.console_output,
            release_builtin_assets,
            signal_ready_on_restore,
            ready_socket_path,
        })
    }
}

impl VmInstance for NativeVmmInstance {
    fn create(spec: InstanceSpec) -> VmmResult<Self> {
        Self::create_with_assets(spec, BuiltinBootAssets::default())
    }

    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason> {
        let Self {
            mode,
            console,
            release_builtin_assets,
            signal_ready_on_restore,
            ready_socket_path,
        } = *self;
        let sink: Box<dyn io::Write + Send> = match &console {
            Some(path) => Box::new(File::create(path).map_err(|error| {
                BoxliteError::Engine(format!(
                    "cannot open console output {}: {error}",
                    path.display()
                ))
            })?),
            None => Box::new(io::sink()),
        };
        // The creating thread alone owns the VM; the control is its only share.
        let (mut vm, has_vsock) = match mode {
            LaunchMode::Boot(config) => {
                let has_vsock = config.vsock.is_some();
                let builtin_kernel = release_builtin_assets
                    .then(|| config.kernel.as_bytes())
                    .flatten();
                let builtin_initramfs = release_builtin_assets
                    .then(|| config.initramfs.as_ref().and_then(BootBlob::as_bytes))
                    .flatten();
                let vm = Vm::new(config, sink).map_err(map_vmm_error)?;
                // `Vm::new` has copied embedded boot assets into guest RAM; drop
                // their clean file-backed `.rodata` page-table entries before
                // entering the VM.
                if release_builtin_assets {
                    release_builtin_asset_pages([
                        ("kernel", builtin_kernel),
                        ("initramfs", builtin_initramfs),
                    ]);
                }
                (vm, has_vsock)
            }
            LaunchMode::Restore { files, config } => {
                let has_vsock = config.vsock.is_some();
                let opened_disks = preopen_restore_disks(&config)?;
                let mut vm = Vm::from_state_with_opened_disks(
                    &files.state_path,
                    &files.memory_path,
                    config,
                    sink,
                    opened_disks,
                )
                .map_err(map_vmm_error)?;
                if signal_ready_on_restore {
                    if let Some(ready_path) = ready_socket_path {
                        vm.set_post_gate_release_hook(Box::new(move || {
                            if let Err(error) = signal_ready_nonblocking(&ready_path) {
                                tracing::warn!(
                                    ready_socket = %ready_path.display(),
                                    %error,
                                    "failed to signal ready socket after restore gate release"
                                );
                            }
                        }));
                    } else {
                        tracing::warn!(
                            "signal_ready_on_restore is set without a Unix ready_transport; skipping hook"
                        );
                    }
                }
                (vm, has_vsock)
            }
        };
        let mounts = has_vsock.then(|| Mutex::new(Registry::default()));
        ctx.register_control(Arc::new(NativeControl {
            vm: vm.control(),
            mounts,
        }))?;
        let exit = vm.run().map_err(map_vmm_error)?;
        tracing::info!(?exit, "native VM ended");
        Ok(match exit {
            VmExit::StopRequested => VmExitReason::StopRequested,
            VmExit::GuestShutdown => VmExitReason::GuestShutdown,
            VmExit::GuestReset => VmExitReason::GuestReset,
            _ => VmExitReason::Unknown,
        })
    }
}

/// Drops clean file-backed page-table entries for embedded boot assets after
/// `Vm::new` finishes copying them into guest RAM.
fn release_builtin_asset_pages(assets: [(&'static str, Option<&'static [u8]>); 2]) {
    // SAFETY: `sysconf(_SC_PAGESIZE)` queries a read-only system parameter.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        tracing::debug!(
            page_size,
            "Skipping builtin asset page release: invalid page size"
        );
        return;
    }
    let page_size = page_size as usize;

    for (name, asset) in assets {
        let Some(bytes) = asset else {
            continue;
        };
        let Some((start, len)) = crate::vmm::engine::interior_page_aligned_range(
            bytes.as_ptr() as usize,
            bytes.len(),
            page_size,
        ) else {
            continue;
        };
        // SAFETY: Called only when `BuiltinBootAssets::from_embedded_rodata`
        // asserted that every slice points at an immutable, read-only,
        // file-backed `.rodata` mapping (such as `include_bytes!` in a
        // `pub static` item), and `[start, start + len)` is a strictly
        // interior page-aligned subrange of `bytes`. Calling
        // `madvise(MADV_DONTNEED)` drops only the clean file-backed page-table
        // entries for that subrange; any later read would transparently
        // re-fault identical bytes from the binary image. Never apply this to
        // anonymous heap memory, where `MADV_DONTNEED` discards contents and
        // zero-fills on re-fault.
        let rc = unsafe { libc::madvise(start as *mut libc::c_void, len, libc::MADV_DONTNEED) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            tracing::debug!(asset = name, len, %err, "madvise(MADV_DONTNEED) failed");
        }
    }
}

/// The engine's control object: the VMM's control and, when the guest has an
/// agent bridge, the exports of its aggregate filesystem.
struct NativeControl {
    vm: boxlite_vmm::VmControl,
    mounts: Option<Mutex<Registry>>,
}

/// Without an agent bridge the guest has no transport to mount with.
const NO_TRANSPORT: &str = "guest transport is unavailable";

impl VmControl for NativeControl {
    fn status(&self) -> VmmResult<VmStatus> {
        Ok(map_vm_status(self.vm.status()))
    }

    fn pause(&self, timeout: Duration) -> VmmResult<()> {
        self.vm.pause(timeout).map_err(map_control_error)
    }

    fn resume(&self) -> VmmResult<()> {
        self.vm.resume().map_err(map_control_error)
    }

    fn save_checkpoint(&self, target: &CheckpointTarget) -> VmmResult<()> {
        self.vm
            .export(&target.state_path, &target.memory_path)
            .map_err(map_control_error)
    }

    fn stop(&self) -> VmmResult<()> {
        self.vm.stop();
        Ok(())
    }

    fn vcpu_status(&self) -> VmmResult<crate::vmm::VcpuStatus> {
        Ok(crate::vmm::VcpuStatus {
            target: self.vm.granted_vcpus().map_err(map_vmm_error)?.into(),
            online: None,
        })
    }

    fn set_vcpu_count(&self, count: u32, _timeout: Duration) -> VmmResult<()> {
        let count = u8::try_from(count)
            .map_err(|_| BoxliteError::InvalidArgument("invalid vCPU target".into()))?;
        self.vm.set_online_vcpus(count).map_err(map_vmm_error)?;
        Ok(())
    }

    fn resize_disk(&self, block_id: &str, bytes: u64, timeout: Duration) -> VmmResult<u64> {
        self.vm
            .resize_disk(block_id, bytes, timeout)
            .map_err(Into::into)
    }

    fn set_memory_target_mib(&self, added_mib: u32, timeout: Duration) -> VmmResult<()> {
        self.vm
            .set_memory_target_mib(added_mib, timeout)
            .map_err(Into::into)
    }

    fn memory_status(&self, timeout: Duration) -> VmmResult<MemoryStatus> {
        let Some((status, retained_empty_mib)) = self.vm.memory_status_if_active(timeout)? else {
            return Err(VmmError::Io(io::Error::new(
                io::ErrorKind::Unsupported,
                "virtio-mem is inactive",
            )));
        };
        Ok(MemoryStatus {
            requested_mib: status.requested_mib,
            plugged_mib: status.plugged_mib,
            mapped_mib: status.mapped_mib,
            retained_empty_mib,
        })
    }

    fn register_mount(
        &self,
        request: MountRegistration,
        directory: File,
    ) -> VmmResult<ControlMount> {
        self.mounts()?
            .register(AGGREGATE, request, directory)
            .map_err(Into::into)
    }

    fn find_registered_mount(&self, request_id: MountRequestId) -> VmmResult<Option<ControlMount>> {
        Ok(self.mounts()?.find_registered(request_id))
    }

    fn list_mounts(&self) -> VmmResult<Vec<ControlMount>> {
        Ok(self.mounts()?.list())
    }

    fn remove_mount(&self, export: &str) -> VmmResult<()> {
        self.mounts()?.remove(AGGREGATE, export).map_err(Into::into)
    }
}

impl NativeControl {
    /// The lock covers one record operation and never reaches the VMM or the guest.
    fn mounts(&self) -> VmmResult<MutexGuard<'_, Registry>> {
        self.mounts
            .as_ref()
            .map(Mutex::lock)
            .ok_or(VmmError::Unsupported(NO_TRANSPORT))
    }
}

/// Requests the engine cannot serve; any one fails `create` before boot.
pub(crate) fn unsupported_requests(spec: &InstanceSpec) -> Vec<&'static str> {
    let mut requests = Vec::new();
    if spec.checkpoint_restore.is_none() {
        if matches!(&spec.kernel, Some(kernel) if kernel.format != KernelFormat::Elf) {
            requests.push("non-ELF kernels");
        }
        if matches!(
            spec.guest_rootfs.as_ref().map(|rootfs| &rootfs.strategy),
            Some(Strategy::Disk { .. })
        ) {
            requests.push("disk rootfs");
        }
    }
    if matches!(
        spec.guest_rootfs.as_ref().map(|rootfs| &rootfs.strategy),
        Some(strategy) if !matches!(strategy, Strategy::Disk { .. })
    ) {
        requests.push("a virtio-fs root");
    }
    if matches!(
        spec.network_backend_endpoint,
        Some(crate::net::NetworkBackendEndpoint::UnixSocket {
            connection_type: crate::net::ConnectionType::UnixDgram,
            ..
        })
    ) {
        requests.push("datagram network backends");
    }
    requests
}

fn build_disks(spec: &InstanceSpec) -> Vec<DiskConfig> {
    spec.block_devices
        .devices()
        .iter()
        .map(|device| DiskConfig {
            block_id: device.block_id.clone(),
            path: device.disk_path.clone(),
            format: match device.format {
                DiskFormat::Raw => boxlite_vmm::DiskFormat::Raw,
                DiskFormat::Qcow2 => boxlite_vmm::DiskFormat::Qcow2,
            },
            read_only: device.read_only,
        })
        .collect()
}

fn build_filesystem(spec: &InstanceSpec) -> FsConfig {
    FsConfig {
        tag: AGGREGATE.into(),
        shares: spec
            .fs_shares
            .shares()
            .iter()
            .map(|share| FsShareConfig {
                name: share.tag.clone(),
                path: share.host_path.clone(),
                read_only: share.read_only,
            })
            .collect(),
    }
}

fn build_vsock(spec: &InstanceSpec) -> BoxliteResult<Option<VsockConfig>> {
    if !needs_vsock_bridge(&spec.guest_entrypoint.args) {
        return Ok(None);
    }
    use boxlite_shared::{BoxTransport, constants::network};
    let (BoxTransport::Unix { socket_path }, BoxTransport::Unix { socket_path: ready }) =
        (&spec.transport, &spec.ready_transport)
    else {
        return Err(unsupported(&["non-Unix host bridges"]));
    };
    Ok(Some(VsockConfig {
        cid: 3,
        listen: vec![(network::GUEST_AGENT_PORT, socket_path.clone())],
        connect: vec![
            (network::GUEST_READY_PORT, ready.clone()),
            (
                network::MEMORY_GROWTH_PORT,
                crate::net::socket_path::BoxSockets::runner_memory_growth_sock(),
            ),
        ],
    }))
}

fn build_network(spec: &InstanceSpec) -> Option<NetConfig> {
    spec.network_backend_endpoint.as_ref().map(|endpoint| {
        let crate::net::NetworkBackendEndpoint::UnixSocket {
            path, mac_address, ..
        } = endpoint;
        NetConfig {
            path: path.clone(),
            mac: *mac_address,
        }
    })
}

fn should_rebind_fs_roots(spec: &InstanceSpec) -> bool {
    !spec.fs_shares.shares().is_empty()
}

/// The VM the spec asks for: resources, disks in attach order, the staged
/// kernel path or embedded boot bytes, initramfs, and the command line.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_config(spec: &InstanceSpec) -> BoxliteResult<VmConfig> {
    build_config_with(spec, BuiltinBootAssets::default())
}

pub(crate) fn build_config_with(
    spec: &InstanceSpec,
    builtin_boot_assets: BuiltinBootAssets,
) -> BoxliteResult<VmConfig> {
    if let Some(rootfs) = &spec.guest_rootfs {
        return Err(match rootfs.strategy {
            Strategy::Disk { .. } => unsupported(&["disk rootfs"]),
            _ => unsupported(&["a virtio-fs root"]),
        });
    }
    let kernel = match spec.kernel.as_ref() {
        Some(prepared) => BootBlob::Path(prepared.path.clone()),
        None => BootBlob::Bytes(builtin_boot_assets.kernel().ok_or_else(|| {
            BoxliteError::Engine(
                "missing built-in native guest kernel in boxlite-shim; \
                 rebuild boxlite-shim on Linux x86_64 with the guest kernel \
                 (`make vmm:boot:host` or `VMM_KERNEL`) or pass `advanced.kernel`"
                    .to_string(),
            )
        })?),
    };
    let initramfs = Some(
        match spec.kernel.as_ref().and_then(|k| k.initramfs.as_ref()) {
            Some(path) => BootBlob::Path(path.clone()),
            None => BootBlob::Bytes(builtin_boot_assets.initramfs().ok_or_else(|| {
                BoxliteError::Engine(
                    "missing built-in native guest initramfs in boxlite-shim; \
                 rebuild boxlite-shim on Linux x86_64 with the guest binaries \
                 (boxlite-guest, mke2fs, resize2fs) or pass `advanced.kernel.initramfs`"
                        .to_string(),
                )
            })?),
        },
    );
    let custom_cmdline = spec.kernel.as_ref().and_then(|k| k.command_line.as_deref());
    let vcpu_count = spec.cpus.unwrap_or(DEFAULT_CPUS);
    Ok(VmConfig {
        vcpu_count,
        max_vcpus: spec.max_cpus.unwrap_or(vcpu_count),
        nested_virtualization: spec.nested_virtualization,
        memory_mib: spec.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
        kernel,
        cmdline: build_cmdline(spec, custom_cmdline),
        initramfs,
        disks: build_disks(spec),
        filesystem: Some(build_filesystem(spec)),
        vsock: build_vsock(spec)?,
        network: build_network(spec),
        virtio_console: true,
        hotplug_mib: spec.hotplug_mib,
    })
}

/// Sends a best-effort ready notification to a Unix stream listener without
/// blocking the VM driver thread when the accept backlog is full.
pub(super) fn signal_ready_nonblocking(ready_path: &Path) -> io::Result<()> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixStream;

    let bytes = ready_path.as_os_str().as_bytes();
    // SAFETY: a zeroed sockaddr_un provides a NUL-terminated pathname buffer.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid ready socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (destination, source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = *source as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    // SAFETY: socket() takes scalar arguments and returns a fresh fd or -1.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `stream` takes sole ownership of the fresh socket fd.
    let _stream = unsafe { UnixStream::from_raw_fd(fd) };

    // SAFETY: `address` is initialized and covers `length` bytes including trailing NUL.
    let rc = unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock || error.raw_os_error() == Some(libc::EINPROGRESS)
    {
        return Ok(());
    }
    Err(error)
}

/// Pre-opens every configured disk for in-process injection into
/// [`Vm::from_state_with_opened_disks`].
pub(super) fn preopen_restore_disks(
    config: &RestoreConfig,
) -> BoxliteResult<HashMap<String, boxlite_vmm::OpenedDisk>> {
    let mut opened_disks = HashMap::with_capacity(config.disks.len());
    for disk in &config.disks {
        if disk.path.as_os_str().is_empty() {
            continue;
        }
        let opened = boxlite_vmm::OpenedDisk::open(&disk.path, disk.format, disk.read_only)
            .map_err(|source| {
                map_vmm_error(boxlite_vmm::Error::OpenDisk {
                    path: disk.path.clone(),
                    source,
                })
            })?;
        opened_disks.insert(disk.block_id.clone(), opened);
    }
    Ok(opened_disks)
}

/// Translates a restore `InstanceSpec` into `RestoreConfig`.
///
/// Any non-empty `fs_shares` set enables `rebind_fs_roots` so
/// `AggregateFs::restore` reopens nodes by relative path and degrades missing
/// entries or handles to `ESTALE` instead of aborting snapshot restore; an
/// empty share list keeps `rebind_fs_roots` disabled.
pub(crate) fn build_restore_config(spec: &InstanceSpec) -> BoxliteResult<RestoreConfig> {
    Ok(RestoreConfig {
        disks: build_disks(spec),
        filesystem: Some(build_filesystem(spec)),
        rebind_fs_roots: should_rebind_fs_roots(spec),
        vsock: build_vsock(spec)?,
        network: build_network(spec),
        nested_virtualization: spec.nested_virtualization,
    })
}

pub(crate) fn map_vm_status(status: boxlite_vmm::VmStatus) -> VmStatus {
    match status {
        boxlite_vmm::VmStatus::Created => VmStatus::Created,
        boxlite_vmm::VmStatus::Running => VmStatus::Running,
        boxlite_vmm::VmStatus::Pausing => VmStatus::Pausing,
        boxlite_vmm::VmStatus::Paused => VmStatus::Paused,
        boxlite_vmm::VmStatus::Stopping => VmStatus::Stopping,
        boxlite_vmm::VmStatus::Exited => VmStatus::Exited,
        _ => VmStatus::Exited,
    }
}

/// Maps `boxlite-vmm` control errors onto the shared `VmmError` surface so
/// unsupported devices, deadlines, and invalid lifecycle states stay distinct.
pub(crate) fn map_control_error(error: boxlite_vmm::Error) -> VmmError {
    use boxlite_vmm::{ControlReason, Error};

    match &error {
        Error::Control {
            operation,
            reason: ControlReason::Unsupported | ControlReason::UnsupportedDevice,
        } => VmmError::Unsupported(operation),
        Error::Control {
            reason: ControlReason::PauseCancelled,
            ..
        } => VmmError::PauseCancelled(error.to_string()),
        Error::Control {
            reason: ControlReason::DeadlineTimeout,
            ..
        } => io::Error::new(io::ErrorKind::TimedOut, error.to_string()).into(),
        Error::Control {
            reason: ControlReason::InvalidState | ControlReason::TerminalOutcome,
            ..
        } => BoxliteError::InvalidState(error.to_string()).into(),
        _ => map_vmm_error(error).into(),
    }
}

/// `Unsupported` or `PermissionDenied` host causes become `Unsupported`, the
/// configuration bounds `InvalidArgument`, everything else `Engine`; the
/// message keeps the cause chain.
pub(crate) fn map_vmm_error(error: boxlite_vmm::Error) -> BoxliteError {
    use boxlite_vmm::Error;

    let message = error_chain(&error);
    if matches!(
        error,
        Error::InvalidVcpuCount(_)
            | Error::InvalidMaxVcpus { .. }
            | Error::InvalidMemorySize(_)
            | Error::GuestMemoryAddressLimit { .. }
            | Error::InvalidHotplugSize(_)
            | Error::PlanHotplugMemory { .. }
            | Error::InvalidCommandLine(_)
            | Error::InvalidDiskCount(_)
    ) {
        return BoxliteError::InvalidArgument(message);
    }
    if host_cause(&error).is_some_and(|kind| {
        matches!(
            kind,
            io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
        )
    }) {
        return BoxliteError::Unsupported(message);
    }
    BoxliteError::Engine(message)
}

fn unsupported(requests: &[&str]) -> BoxliteError {
    BoxliteError::Unsupported(format!(
        "native engine does not support: {}",
        requests.join(", ")
    ))
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

fn host_cause(error: &dyn std::error::Error) -> Option<io::ErrorKind> {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io_error) = cause.downcast_ref::<io::Error>() {
            return Some(io_error.kind());
        }
        source = cause.source();
    }
    None
}

impl Vmm for Native {
    fn create(&mut self, config: InstanceSpec) -> BoxliteResult<VmmInstance> {
        if config.engine != VmmKind::Native {
            return Err(BoxliteError::InvalidArgument(format!(
                "native received a {:?} spec",
                config.engine
            )));
        }
        // First: the common checks would report the shared root on its own.
        let requests = unsupported_requests(&config);
        if !requests.is_empty() {
            return Err(unsupported(&requests));
        }
        let builtin_boot_assets = self.builtin_boot_assets;
        Ok(VmmInstance::new(VmRun::create_with(config, move |spec| {
            Ok(Box::new(NativeVmmInstance::create_with_assets(
                spec,
                builtin_boot_assets,
            )?))
        })?))
    }
}

// Register the engine at compile time; the shim looks it up by `VmmKind`.
inventory::submit! {
    EngineFactoryRegistration {
        kind: VmmKind::Native,
        factory: |options| Ok(Box::new(Native::new(options)?)),
    }
}
