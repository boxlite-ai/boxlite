//! Native - VMM implementation on `boxlite-vmm`.
//!
//! `create` translates the `InstanceSpec` into a `VmConfig`; `enter` builds
//! the VM and runs it until the guest resets or powers off.

use std::{fs::File, io, path::PathBuf, time::Duration};

use crate::experimental::custom_kernel::KernelFormat;
use crate::rootfs::guest::Strategy;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::vmm::controller::mount_control::Registry;
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, ControlResponse};
use crate::vmm::{
    DiskFormat, InstanceSpec, Vmm, VmmConfig, VmmInstance, VmmKind, engine::VmmInstanceImpl,
    guest_args, registry::EngineFactoryRegistration,
};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use boxlite_vmm::{
    DiskConfig, FsConfig, FsShareConfig, NetConfig, Vm, VmConfig, VmControl, VsockConfig,
};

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

/// A configured native VM, ready to run on `enter`.
struct NativeVmmInstance {
    config: VmConfig,
    console: Option<PathBuf>,
    /// Where the host reaches this VM's control channel.
    vmm_socket_path: PathBuf,
}

impl VmmInstanceImpl for NativeVmmInstance {
    fn enter(self: Box<Self>) -> BoxliteResult<()> {
        let sink: Box<dyn io::Write + Send> = match &self.console {
            Some(path) => Box::new(File::create(path).map_err(|error| {
                BoxliteError::Engine(format!(
                    "cannot open console output {}: {error}",
                    path.display()
                ))
            })?),
            None => Box::new(io::sink()),
        };
        let mut mounts = self.config.vsock.is_some().then(Registry::default);
        let mut vm = Vm::new(self.config, sink).map_err(map_vmm_error)?;
        let vm_control = vm.control();
        if let Err(error) = vmm_socket::serve(&self.vmm_socket_path, move |op, files| {
            handle_control_op(&vm_control, mounts.as_mut(), op, files)
        }) {
            tracing::warn!(
                %error,
                path = %self.vmm_socket_path.display(),
                "VMM control socket unavailable"
            );
        }
        let exit = vm.run().map_err(map_vmm_error)?;
        tracing::info!(?exit, "native VM ended");
        Ok(())
    }
}

/// How long a grow may wait for the block device's worker.
const GROW_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an attach may wait for the block device's worker.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// Serves host requests against this VM and its mount records.
fn handle_control_op(
    vm: &VmControl,
    mounts: Option<&mut Registry>,
    op: ControlOp,
    files: Vec<File>,
) -> ControlResponse {
    match op {
        ControlOp::ResizeDisk { block_id, bytes } => vm
            .resize_disk(&block_id, bytes, GROW_TIMEOUT)
            .map(ControlReply::DiskSize)
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied => {
                    ControlError::InvalidInput(error.to_string())
                }
                _ => ControlError::Failed(error.to_string()),
            }),
        ControlOp::AttachDisk { block_id, formats } => {
            let layers = files
                .into_iter()
                .zip(formats)
                .map(|(file, format)| {
                    let vmm_format = match format {
                        DiskFormat::Raw => boxlite_vmm::DiskFormat::Raw,
                        DiskFormat::Qcow2 => boxlite_vmm::DiskFormat::Qcow2,
                    };
                    (file, vmm_format)
                })
                .collect();
            vm.attach_disk(&block_id, layers, false, ATTACH_TIMEOUT)
                .map(ControlReply::DiskSize)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::AlreadyExists => ControlError::AlreadyBound(error.to_string()),
                    io::ErrorKind::InvalidInput
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::PermissionDenied => {
                        ControlError::InvalidInput(error.to_string())
                    }
                    _ => ControlError::Failed(error.to_string()),
                })
        }
        ControlOp::Vm { .. } => Err(ControlError::Unsupported(
            "checkpoint capture is not supported by the native engine".into(),
        )),
        op => mounts
            .ok_or_else(|| ControlError::Unsupported("guest transport is unavailable".into()))?
            .request(
                boxlite_shared::constants::mount_tags::AGGREGATE,
                op,
                files.into_iter().next(),
            )
            .map_err(|error| ControlError::Mount(error.raw_os_error().unwrap_or(libc::EIO))),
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
    crate::vmm::validate_deferred_disks(crate::vmm::VmmKind::Native, spec.block_devices.devices())?;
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
            deferred: device.deferred,
        })
        .collect();
    Ok(VmConfig {
        vcpu_count: spec.cpus.unwrap_or(DEFAULT_CPUS),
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
        network: spec.network_backend_endpoint.as_ref().map(|endpoint| {
            let crate::net::NetworkBackendEndpoint::UnixSocket {
                path, mac_address, ..
            } = endpoint;
            NetConfig {
                path: path.clone(),
                mac: *mac_address,
            }
        }),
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

/// `Unsupported` or `PermissionDenied` host causes become `Unsupported`, the
/// configuration bounds `InvalidArgument`, everything else `Engine`; the
/// message keeps the cause chain.
pub(crate) fn map_vmm_error(error: boxlite_vmm::Error) -> BoxliteError {
    use boxlite_vmm::Error;

    let message = error_chain(&error);
    if matches!(
        error,
        Error::InvalidVcpuCount(_)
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
        let requests = unsupported_requests(&config);
        if !requests.is_empty() {
            return Err(unsupported(&requests));
        }
        let vm_config = build_config(&config)?;
        tracing::info!(
            vcpus = vm_config.vcpu_count,
            memory_mib = vm_config.memory_mib,
            disks = vm_config.disks.len(),
            kernel = %vm_config.kernel.display(),
            "native VM configured"
        );
        let paths = crate::vmm::checkpoint::resolve_vmm_paths(&config)?;
        Ok(VmmInstance::new(Box::new(NativeVmmInstance {
            config: vm_config,
            console: config.console_output,
            vmm_socket_path: paths.vmm_socket_path,
        })))
    }
}

// Register the engine at compile time; the shim looks it up by `VmmKind`.
inventory::submit! {
    EngineFactoryRegistration {
        kind: VmmKind::Native,
        factory: |options| Ok(Box::new(Native::new(options)?)),
    }
}
