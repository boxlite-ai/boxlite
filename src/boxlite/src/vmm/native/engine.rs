//! Native - VMM implementation on `boxlite-vmm`.
//!
//! `create` translates the `InstanceSpec` into a `VmConfig`; `enter` builds
//! the VM and runs it until the guest resets or powers off.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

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
        if let Err(error) = vmm_socket::serve(&self.vmm_socket_path, move |op, directory| {
            handle_control_op(&vm_control, mounts.as_mut(), op, directory)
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

/// Serves host requests against this VM and its mount records.
fn handle_control_op(
    vm: &VmControl,
    mounts: Option<&mut Registry>,
    op: ControlOp,
    directory: Option<File>,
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
        ControlOp::Vm { .. } => Err(ControlError::Unsupported(
            "checkpoint capture is not supported by the native engine".into(),
        )),
        op => mounts
            .ok_or_else(|| ControlError::Unsupported("guest transport is unavailable".into()))?
            .request(
                boxlite_shared::constants::mount_tags::AGGREGATE,
                op,
                directory,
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

/// Resolved initramfs archive for diskless native boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedInitramfs {
    pub(crate) path: PathBuf,
    pub(crate) builtin: bool,
}

/// Resolve the initramfs archive for diskless native boot.
///
/// 1. Explicit `spec.kernel.initramfs` takes precedence (`builtin = false`).
/// 2. Otherwise locate the build-time `guest-initramfs.cpio` (`builtin = true`):
///    - first next to the current executable (`current_exe().parent()`), which
///      covers Linux bwrap `/run/boxlite-shim/`, staged `shim_cache`, and
///      `target/<profile>/runtime/`;
///    - fallback to `fallback_lookup` (`crate::util::find_binary`).
pub(crate) fn resolve_initramfs_with<F>(
    explicit: Option<&Path>,
    exe_dir: Option<&Path>,
    fallback_lookup: F,
) -> BoxliteResult<ResolvedInitramfs>
where
    F: FnOnce(&str) -> BoxliteResult<PathBuf>,
{
    if let Some(path) = explicit {
        return Ok(ResolvedInitramfs {
            path: path.to_path_buf(),
            builtin: false,
        });
    }

    if let Some(dir) = exe_dir {
        let candidate = dir.join(crate::GUEST_INITRAMFS_FILENAME);
        if candidate.is_file() {
            return Ok(ResolvedInitramfs {
                path: candidate,
                builtin: true,
            });
        }
    }

    if let Ok(path) = fallback_lookup(crate::GUEST_INITRAMFS_FILENAME)
        && path.is_file()
    {
        return Ok(ResolvedInitramfs {
            path,
            builtin: true,
        });
    }

    Err(BoxliteError::Engine(format!(
        "missing native guest initramfs `{}`; run `make runtime` or `make runtime:debug`, or set BOXLITE_RUNTIME_DIR",
        crate::GUEST_INITRAMFS_FILENAME
    )))
}

fn resolve_builtin_initramfs(explicit: Option<&Path>) -> BoxliteResult<ResolvedInitramfs> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    resolve_initramfs_with(explicit, exe_dir.as_deref(), crate::util::find_binary)
}

/// The VM the spec asks for: resources, disks in attach order, the staged
/// kernel and the command line.
pub(crate) fn build_config(spec: &InstanceSpec) -> BoxliteResult<VmConfig> {
    build_config_with(spec, resolve_builtin_initramfs)
}

pub(crate) fn build_config_with<F>(
    spec: &InstanceSpec,
    resolve_initramfs: F,
) -> BoxliteResult<VmConfig>
where
    F: FnOnce(Option<&Path>) -> BoxliteResult<ResolvedInitramfs>,
{
    let kernel = spec
        .kernel
        .as_ref()
        .ok_or_else(|| unsupported(&["booting without advanced.kernel"]))?;
    let initramfs = match &spec.guest_rootfs {
        None => Some(resolve_initramfs(kernel.initramfs.as_deref())?.path),
        Some(_) => kernel.initramfs.clone(),
    };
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
    Ok(VmConfig {
        vcpu_count: spec.cpus.unwrap_or(DEFAULT_CPUS),
        nested_virtualization: spec.nested_virtualization,
        memory_mib: spec.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
        kernel: kernel.path.clone(),
        cmdline: build_cmdline(spec, kernel.command_line.as_deref()),
        initramfs,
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

/// Splits a custom kernel command line on the first unquoted standalone `--`
/// token into `(kernel_part, init_args, env_keys)`, extracting keys declared
/// before `--` while respecting double-quoted tokens containing spaces.
fn parse_custom_cmdline(custom: &str) -> (&str, &str, std::collections::HashSet<&str>) {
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
            return (custom[..start].trim(), custom[end..].trim(), keys);
        }
        let unquoted = token.strip_prefix('"').unwrap_or(token);
        if let Some((key, _)) = unquoted.split_once('=').filter(|(k, _)| !k.is_empty()) {
            keys.insert(key);
        }
    }
    (custom.trim(), "", keys)
}

/// The kernel command line: the custom or default base, the root disk or
/// initramfs `rdinit`, the agent as `init` (for disk rootfs), its environment
/// as quoted `"KEY=value"` parameters, and its arguments after `--` with the
/// Unix socket URIs rewritten to the guest's vsock ports.
pub(crate) fn build_cmdline(spec: &InstanceSpec, custom: Option<&str>) -> String {
    let (kernel_part, custom_init_args, mut overridden_keys) = match custom {
        Some(raw) => parse_custom_cmdline(raw),
        None => (DEFAULT_CMDLINE, "", std::collections::HashSet::new()),
    };
    let mut parts = Vec::new();
    if !kernel_part.is_empty() {
        parts.push(kernel_part.to_string());
    }
    match spec.guest_rootfs.as_ref().map(|rootfs| &rootfs.strategy) {
        None => {
            let has_custom_initramfs = spec
                .kernel
                .as_ref()
                .and_then(|k| k.initramfs.as_ref())
                .is_some();
            if !has_custom_initramfs && !overridden_keys.contains("rdinit") {
                parts.push(format!("rdinit={}", spec.guest_entrypoint.executable));
            }
            overridden_keys.insert("rdinit");
        }
        Some(Strategy::Disk {
            device_path: Some(device),
            ..
        }) => {
            parts.push(format!("root={device} rootfstype=ext4 ro"));
            parts.push(format!("init={}", spec.guest_entrypoint.executable));
        }
        Some(_) => {
            parts.push(format!("init={}", spec.guest_entrypoint.executable));
        }
    }
    // Each entry is one quoted parameter, as libkrun writes it, so a space in
    // a value cannot split off a kernel parameter such as `root=`. Entries
    // with an empty key, `=` in the key, or `"` in either field are dropped:
    // the kernel has no escape for `"` and parses the first `=` as the key
    // delimiter.
    parts.extend(spec.guest_entrypoint.env.iter().filter_map(|(key, value)| {
        if overridden_keys.contains(key.as_str()) {
            return None;
        }
        if key.is_empty() || key.contains('=') || key.contains('"') || value.contains('"') {
            tracing::warn!(
                env_key = %key,
                "Skipping env var: invalid key or unquotable '\"' for kernel command line"
            );
            return None;
        }
        Some(format!("\"{key}={value}\""))
    }));
    let args = guest_args::transform_guest_args(spec.guest_entrypoint.args.clone());
    if !custom_init_args.is_empty() || !args.is_empty() {
        parts.push("--".to_string());
        if !custom_init_args.is_empty() {
            parts.push(custom_init_args.to_string());
        }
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
