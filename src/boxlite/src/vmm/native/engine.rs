//! Native - VMM implementation on `boxlite-vmm`.
//!
//! `create` translates the `InstanceSpec` into a `VmConfig`; `run` builds the
//! VM, registers its control object and runs it until the guest resets, powers
//! off, or a stop request ends it.

use std::{fs::File, io, path::PathBuf, sync::Arc, time::Duration};

use crate::experimental::custom_kernel::KernelFormat;
use crate::rootfs::guest::Strategy;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::vmm::controller::mount_control::Registry;
use crate::vmm::{
    ControlMount, DiskFormat, InstanceSpec, MountRegistration, MountRequestId, RunContext,
    VmControl, VmExitReason, VmInstance, VmStatus, Vmm, VmmConfig, VmmError, VmmInstance, VmmKind,
    VmmResult, guest_args,
    lifecycle::{VmRegistration, VmRun},
    registry::EngineFactoryRegistration,
};
use boxlite_shared::constants::mount_tags::AGGREGATE;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use boxlite_vmm::{
    DiskConfig, FsConfig, FsShareConfig, NetConfig, Vm, VmConfig, VmExit, VsockConfig,
};
use parking_lot::{Mutex, MutexGuard};

/// The command line when the box brings no custom one: the virtio console, a
/// reset on panic and on `reboot`, as the VMM's own boot tests use.
const DEFAULT_CMDLINE: &str = "console=hvc0 panic=-1 reboot=k";

/// The native engine. Stateless: everything lives in the instance.
#[derive(Debug)]
pub struct Native;

impl Native {
    /// Create the engine; `boxlite-vmm` probes the host in `Vm::new`.
    pub fn new(_options: VmmConfig) -> BoxliteResult<Self> {
        Ok(Self)
    }
}

/// A configured native VM, ready to run.
pub(super) struct NativeVmmInstance {
    config: VmConfig,
    console: Option<PathBuf>,
}

impl VmInstance for NativeVmmInstance {
    fn create(spec: InstanceSpec) -> VmmResult<Self> {
        let config = build_config(&spec)?;
        tracing::info!(
            vcpus = config.vcpu_count,
            memory_mib = config.memory_mib,
            disks = config.disks.len(),
            kernel = %config.kernel.display(),
            "native VM configured"
        );
        Ok(Self {
            config,
            console: spec.console_output,
        })
    }

    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason> {
        let Self { config, console } = *self;
        let sink: Box<dyn io::Write + Send> = match &console {
            Some(path) => Box::new(File::create(path).map_err(|error| {
                BoxliteError::Engine(format!(
                    "cannot open console output {}: {error}",
                    path.display()
                ))
            })?),
            None => Box::new(io::sink()),
        };
        let mounts = config
            .vsock
            .is_some()
            .then(|| Mutex::new(Registry::default()));
        // The creating thread alone owns the VM; the control is its only share.
        let mut vm = Vm::new(config, sink).map_err(map_vmm_error)?;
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
        self.vm.request_pause().map_err(map_control_error)?;
        self.vm.wait_paused(timeout).map_err(map_control_error)
    }

    fn resume(&self) -> VmmResult<()> {
        self.vm.resume().map_err(map_control_error)
    }

    fn stop(&self) -> VmmResult<()> {
        self.vm.stop();
        Ok(())
    }

    fn resize_disk(&self, block_id: &str, bytes: u64, timeout: Duration) -> VmmResult<u64> {
        self.vm
            .resize_disk(block_id, bytes, timeout)
            .map_err(Into::into)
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
    match &spec.kernel {
        None => requests.push("booting without advanced.kernel"),
        Some(kernel) if kernel.format != KernelFormat::Elf => requests.push("non-ELF kernels"),
        Some(_) => {}
    }
    if !matches!(spec.guest_rootfs.strategy, Strategy::Disk { .. }) {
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
    if spec.checkpoint_restore.is_some() {
        requests.push("checkpoint restore");
    }
    requests
}

/// Whether `guest_args` still names a Unix socket for `--listen` or `--notify`,
/// as a separate argument or inside a shell command string.
pub(crate) fn needs_vsock_bridge(guest_args: &[String]) -> bool {
    ["listen", "notify"].iter().any(|arg_name| {
        let flag = format!("--{arg_name}");
        let pattern = format!("--{arg_name} unix://");
        guest_args
            .windows(2)
            .any(|pair| pair[0] == flag && pair[1].starts_with("unix://"))
            || guest_args.iter().any(|arg| arg.contains(&pattern))
    })
}

/// The VM the spec asks for: resources, disks in attach order, the staged
/// kernel and the command line.
pub(crate) fn build_config(spec: &InstanceSpec) -> BoxliteResult<VmConfig> {
    let kernel = spec
        .kernel
        .as_ref()
        .ok_or_else(|| unsupported(&["booting without advanced.kernel"]))?;
    let disks = spec
        .block_devices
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
        .collect();
    let vcpu_count = spec.cpus.unwrap_or(DEFAULT_CPUS);
    Ok(VmConfig {
        vcpu_count,
        // The runtime does not resize native boxes yet, so every vCPU runs.
        max_vcpus: vcpu_count,
        nested_virtualization: spec.nested_virtualization,
        memory_mib: spec.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
        kernel: kernel.path.clone(),
        cmdline: build_cmdline(spec, kernel.command_line.as_deref()),
        initramfs: kernel.initramfs.clone(),
        disks,
        filesystem: Some(FsConfig {
            tag: boxlite_shared::constants::mount_tags::AGGREGATE.into(),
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
        }),
        vsock: if needs_vsock_bridge(&spec.guest_entrypoint.args) {
            use boxlite_shared::{BoxTransport, constants::network};
            let (BoxTransport::Unix { socket_path }, BoxTransport::Unix { socket_path: ready }) =
                (&spec.transport, &spec.ready_transport)
            else {
                return Err(unsupported(&["non-Unix host bridges"]));
            };
            Some(VsockConfig {
                cid: 3,
                listen: vec![(network::GUEST_AGENT_PORT, socket_path.clone())],
                connect: vec![(network::GUEST_READY_PORT, ready.clone())],
            })
        } else {
            None
        },
        network: match spec.resolved_network().map_err(BoxliteError::from)? {
            crate::vmm::ResolvedNetwork::Endpoint(endpoint) => {
                let crate::net::NetworkBackendEndpoint::UnixSocket {
                    path, mac_address, ..
                } = endpoint;
                Some(NetConfig {
                    path: path.clone(),
                    mac: *mac_address,
                })
            }
            crate::vmm::ResolvedNetwork::Disabled | crate::vmm::ResolvedNetwork::EngineDefault => {
                None
            }
        },
        virtio_console: true,
        hotplug_mib: 0,
    })
}

/// Extracts environment variable keys already declared before `--` in a custom
/// kernel command line, respecting double-quoted tokens containing spaces.
fn custom_env_keys(custom: &str) -> std::collections::HashSet<&str> {
    let mut keys = std::collections::HashSet::new();
    let mut chars = custom.char_indices().peekable();
    while let Some(&(start, ch)) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut in_quotes = false;
        let mut end = custom.len();
        for (idx, c) in chars.by_ref() {
            if c == '"' {
                in_quotes = !in_quotes;
            } else if c.is_whitespace() && !in_quotes {
                end = idx;
                break;
            }
        }
        let token = &custom[start..end];
        if token == "--" {
            break;
        }
        let unquoted = token.strip_prefix('"').unwrap_or(token);
        if let Some((key, _)) = unquoted.split_once('=').filter(|(k, _)| !k.is_empty()) {
            keys.insert(key);
        }
    }
    keys
}

/// The kernel command line: the custom or default base, the root disk, the
/// agent as `init`, its environment as quoted `"KEY=value"` parameters, and
/// its arguments after `--` with the Unix socket URIs rewritten to the guest's
/// vsock ports.
pub(crate) fn build_cmdline(spec: &InstanceSpec, custom: Option<&str>) -> String {
    let overridden_keys = custom.map(custom_env_keys).unwrap_or_default();
    let mut parts = vec![custom.unwrap_or(DEFAULT_CMDLINE).to_string()];
    if let Strategy::Disk {
        device_path: Some(device),
        ..
    } = &spec.guest_rootfs.strategy
    {
        parts.push(format!("root={device} rootfstype=ext4 ro"));
    }
    parts.push(format!("init={}", spec.guest_entrypoint.executable));
    // Each entry is one quoted parameter, as libkrun writes it, so a space in
    // a value cannot split off a kernel parameter such as `root=`. The kernel
    // has no escape for `"`, so an entry holding one is dropped.
    parts.extend(spec.guest_entrypoint.env.iter().filter_map(|(key, value)| {
        if overridden_keys.contains(key.as_str()) {
            return None;
        }
        if key.contains('"') || value.contains('"') {
            tracing::warn!(
                env_key = %key,
                "Skipping env var: the kernel command line cannot quote '\"'"
            );
            return None;
        }
        Some(format!("\"{key}={value}\""))
    }));
    let args = guest_args::transform_guest_args(spec.guest_entrypoint.args.clone());
    if !args.is_empty() {
        parts.push("--".to_string());
        parts.extend(args);
    }
    parts.join(" ")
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
        Ok(VmmInstance::new(VmRun::create(config)?))
    }
}

// Register the VM at compile time; the run looks it up by `VmmKind`.
inventory::submit! {
    VmRegistration {
        kind: VmmKind::Native,
        create: |spec| Ok(Box::new(NativeVmmInstance::create(spec)?)),
    }
}

// Register the engine at compile time; the shim looks it up by `VmmKind`.
inventory::submit! {
    EngineFactoryRegistration {
        kind: VmmKind::Native,
        factory: |options| Ok(Box::new(Native::new(options)?)),
    }
}
