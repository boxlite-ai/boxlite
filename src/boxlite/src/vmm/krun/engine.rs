//! Krun - VMM implementation using libkrun.

use super::context::KrunContext;
use crate::experimental::custom_kernel::KernelFormat;
use crate::runtime::constants::network;
use crate::runtime::constants::vm_defaults::{DEFAULT_CPUS, DEFAULT_MEMORY_MIB};
use crate::vmm::{
    InstanceSpec, RunContext, VmExitReason, VmInstance, Vmm, VmmConfig, VmmInstance, VmmKind,
    VmmResult,
    engine::VmmInstanceImpl,
    lifecycle::{VmRegistration, VmRun},
};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

/// Libkrun-specific VMM instance implementation.
struct KrunVmmInstance {
    transport: boxlite_shared::BoxTransport,
    context: KrunContext,
    probe: Box<dyn crate::system_check::HypervisorProbe>,
}

inventory::submit! {
    VmRegistration {
        kind: VmmKind::Libkrun,
        create: |spec| Ok(Box::new(KrunVmmInstance::create(spec)?)),
    }
}

struct KrunControl {
    transport: boxlite_shared::BoxTransport,
    synced: parking_lot::Mutex<bool>,
}

impl crate::vmm::VmControl for KrunControl {
    fn stop(&self) -> VmmResult<()> {
        // The socket and SIGTERM handler share one shutdown per run.
        let mut synced = self.synced.lock();
        if *synced {
            return Ok(());
        }
        tracing::info!("KrunControl submitting guest shutdown");
        // The listener runs inside Hyper. Keep the guest client on its own runtime.
        let transport = self.transport.clone();
        std::thread::Builder::new()
            .name("krun-stop".into())
            .spawn(move || crate::vmm::engine::shutdown_guest(transport))?
            .join()
            .map_err(|_| std::io::Error::other("guest shutdown thread panicked"))??;
        *synced = true;
        Ok(())
    }
}

impl VmInstance for KrunVmmInstance {
    fn create(spec: InstanceSpec) -> VmmResult<Self> {
        Ok(Krun::prepare(spec)?)
    }

    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason> {
        ctx.register_control(std::sync::Arc::new(KrunControl {
            transport: self.transport,
            synced: Default::default(),
        }))?;
        tracing::info!("KrunVmmInstance entering libkrun with socket control");
        let status = unsafe { self.context.start_enter() };
        if status < 0 {
            let err = BoxliteError::Engine(format!("VM failed to start (libkrun status={status})"));
            return Err(self.probe.diagnose_create_failure(err).into());
        }
        Ok(VmExitReason::Unknown)
    }
}

impl VmmInstanceImpl for VmRun {
    fn signal_stop(&self) -> Option<crate::vmm::engine::SignalStop> {
        let stop = self.stop_handle();
        Some(Box::new(move || stop.stop_if_ready()))
    }

    fn enter(self: Box<Self>) -> BoxliteResult<()> {
        self.run().map(|_| ()).map_err(Into::into)
    }
}

impl Vmm for Krun {
    fn create(&mut self, config: InstanceSpec) -> BoxliteResult<VmmInstance> {
        if config.engine != VmmKind::Libkrun {
            return Err(BoxliteError::InvalidArgument(format!(
                "libkrun received a {:?} spec",
                config.engine
            )));
        }
        let run = VmRun::create(config)?;
        Ok(VmmInstance::new(Box::new(run)))
    }
}

/// Krun handles VM execution using the libkrun hypervisor.
///
/// This engine is responsible for creating Box instances with the provided
/// configuration. The actual VM execution happens when `VmmInstance::enter()`
/// is called, which performs process takeover via libkrun's `krun_start_enter()`.
pub struct Krun {
    #[allow(dead_code)]
    options: VmmConfig,
}

impl Krun {
    /// Create a new Krun engine with the specified options.
    ///
    /// # Arguments
    /// * `options` - Engine configuration options
    ///
    /// # Returns
    /// * `Ok(Krun)` - Successfully created engine
    /// * `Err(...)` - Failed to detect libkrun library
    pub fn new(options: VmmConfig) -> BoxliteResult<Self> {
        Ok(Self { options })
    }

    fn set_entrypoint(config: &InstanceSpec, ctx: &mut KrunContext) -> Result<(), BoxliteError> {
        // Prepare entrypoint - the VM runs the guest agent which will:
        // 1. Mount virtiofs shares
        // 2. Create overlayfs from layers
        // 3. Execute the container entrypoint inside the mounted filesystem
        let guest_executable = &config.guest_entrypoint.executable;

        // Transform guest arguments (engine handles transport-specific transformations)
        let guest_args =
            crate::vmm::guest_args::transform_guest_args(config.guest_entrypoint.args.clone());
        tracing::debug!(executable = %guest_executable,
                            args_count = guest_args.len(),
                            "Configuring entrypoint");
        for (i, arg) in guest_args.iter().enumerate() {
            tracing::trace!(index = i, arg = ?arg, "Entrypoint argument");
        }

        // Set executable and arguments with provided environment
        unsafe {
            ctx.set_exec(guest_executable, &guest_args, &config.guest_entrypoint.env)?;
        }
        Ok(())
    }

    fn set_kernel(config: &InstanceSpec, ctx: &KrunContext) -> BoxliteResult<()> {
        let Some(kernel) = &config.kernel else {
            return Ok(());
        };

        let format = match kernel.format {
            KernelFormat::Auto => {
                return Err(BoxliteError::Engine(
                    "custom kernel format was not resolved".to_string(),
                ));
            }
            KernelFormat::Raw => libkrun_sys::KRUN_KERNEL_FORMAT_RAW,
            KernelFormat::Elf => libkrun_sys::KRUN_KERNEL_FORMAT_ELF,
            KernelFormat::PeGz => libkrun_sys::KRUN_KERNEL_FORMAT_PE_GZ,
            KernelFormat::ImageBz2 => libkrun_sys::KRUN_KERNEL_FORMAT_IMAGE_BZ2,
            KernelFormat::ImageGz => libkrun_sys::KRUN_KERNEL_FORMAT_IMAGE_GZ,
            KernelFormat::ImageZstd => libkrun_sys::KRUN_KERNEL_FORMAT_IMAGE_ZSTD,
        };
        let kernel_path = kernel.path.to_str().ok_or_else(|| {
            BoxliteError::Engine(format!(
                "custom kernel path is not valid UTF-8: {}",
                kernel.path.display()
            ))
        })?;
        let initramfs = kernel
            .initramfs
            .as_deref()
            .map(|path| {
                path.to_str().ok_or_else(|| {
                    BoxliteError::Engine(format!(
                        "custom initramfs path is not valid UTF-8: {}",
                        path.display()
                    ))
                })
            })
            .transpose()?;

        tracing::info!(
            kernel = %kernel.path.display(),
            format = kernel.format.as_str(),
            initramfs = ?kernel.initramfs,
            has_custom_command_line = kernel.command_line.is_some(),
            "Configuring custom guest kernel"
        );
        unsafe {
            ctx.set_kernel(
                kernel_path,
                format,
                initramfs,
                kernel.command_line.as_deref(),
            )?;
        }
        Ok(())
    }

    fn prepare(config: InstanceSpec) -> BoxliteResult<KrunVmmInstance> {
        // Validate filesystem shares exist
        for share in config.fs_shares.shares() {
            if !share.host_path.exists() {
                return Err(BoxliteError::Engine(format!(
                    "Filesystem share directory '{}' not found: {}",
                    share.tag,
                    share.host_path.display()
                )));
            }
            tracing::debug!(
                tag = %share.tag,
                path = %share.host_path.display(),
                read_only = share.read_only,
                "Validated filesystem share"
            );
        }

        // Validate disk images exist
        for block_device in config.block_devices.devices() {
            if !block_device.disk_path.exists() {
                return Err(BoxliteError::Engine(format!(
                    "Disk image not found: {}",
                    block_device.disk_path.display()
                )));
            }
            tracing::debug!(
                block_id = %block_device.block_id,
                path = %block_device.disk_path.display(),
                format = %block_device.format.as_str(),
                read_only = block_device.read_only,
                "Validated disk image"
            );
        }

        // Create and configure libkrun context
        let ctx = unsafe {
            tracing::debug!("Initializing libkrun logging system");
            if let Err(e) = KrunContext::init_logging() {
                tracing::warn!("Failed to initialize libkrun logging: {}", e);
            }

            tracing::debug!("Creating libkrun context");
            let mut ctx = KrunContext::create()?;

            tracing::debug!(
                cpus = config.cpus.unwrap_or(DEFAULT_CPUS),
                memory_mib = config.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
                "Setting VM config"
            );
            ctx.set_vm_config(
                config.cpus.unwrap_or(DEFAULT_CPUS),
                config.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB),
            )?;

            Self::set_kernel(&config, &ctx)?;
            if config.nested_virtualization {
                ctx.enable_nested_virtualization()?;
            }

            // Configure net from connection info passed by parent process
            if let Some(connection) = &config.network_backend_endpoint {
                tracing::info!(connection = ?connection, "Configuring network connection");

                match connection {
                    crate::net::NetworkBackendEndpoint::UnixSocket {
                        path,
                        connection_type,
                        mac_address,
                    } => {
                        // Pass the Unix socket path to libkrun
                        // IMPORTANT: We pass the PATH, not a connected FD, so that libkrun can:
                        //  1. Connect to the socket itself
                        //  2. Send the VFKit magic handshake at the right time (when NET_FLAG_VFKIT is set)
                        tracing::info!(
                            path = ?path,
                            connection_type = ?connection_type,
                            mac_address = ?mac_address,
                            "Configuring Unix socket net"
                        );

                        // Convert path to string for FFI
                        let socket_path_str = path.to_str().ok_or_else(|| {
                            BoxliteError::Network(format!(
                                "Socket path contains invalid UTF-8: {}",
                                path.display()
                            ))
                        })?;

                        // Configure virtio-net feature flags
                        use crate::vmm::krun::constants::network_features::*;
                        let features = NET_FEATURE_CSUM
                            | NET_FEATURE_GUEST_CSUM
                            | NET_FEATURE_GUEST_TSO4
                            | NET_FEATURE_GUEST_UFO
                            | NET_FEATURE_HOST_TSO4
                            | NET_FEATURE_HOST_UFO;

                        // Pass the socket path to libkrun (not FD)
                        // libkrun will connect and send the VFKit magic handshake if needed
                        ctx.add_net_path(
                            socket_path_str,
                            features,
                            *connection_type,
                            *mac_address,
                        )?;

                        tracing::debug!("Successfully configured Unix socket net");
                    }
                }
            } else if config.disable_network {
                // Replace the implicit vsock (which has TSI hijacking) with an
                // explicit one that has zero TSI features. Vsock IPC ports still
                // work for host-guest gRPC, but guest AF_INET/AF_UNIX sockets
                // are no longer transparently forwarded through the host.
                use crate::vmm::krun::constants::TsiFeatures;
                ctx.disable_implicit_vsock()?;
                ctx.add_vsock(TsiFeatures::None)?;
                tracing::info!("Network disabled: vsock with TSI disabled");
            } else {
                // No network connection specified - use libkrun's built-in TSI net
                tracing::debug!("No network backend - using libkrun's built-in TSI net");
            }

            // Raise RLIMIT_NOFILE to maximum - CRITICAL for virtio-fs!
            // This must be done BEFORE mounting virtiofs shares
            tracing::debug!("Raising RLIMIT_NOFILE for virtio-fs");
            #[cfg(unix)]
            {
                use libc::{RLIMIT_NOFILE, getrlimit, rlimit, setrlimit};
                let mut rlim = rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if getrlimit(RLIMIT_NOFILE, &mut rlim) == 0 {
                    rlim.rlim_cur = rlim.rlim_max;
                    if setrlimit(RLIMIT_NOFILE, &rlim) != 0 {
                        tracing::warn!("Failed to raise RLIMIT_NOFILE");
                    } else {
                        tracing::debug!(limit = rlim.rlim_cur, "RLIMIT_NOFILE raised");
                    }
                } else {
                    tracing::warn!("Failed to get RLIMIT_NOFILE");
                }
            }

            // Configure rlimits that will be set in the guest
            // Format: "RLIMIT_NAME=soft:hard" where soft and hard are limits
            // These limits ensure the guest has adequate resources for container workloads
            let rlimits = vec![
                "6=4096:8192".to_string(),       // RLIMIT_NPROC = 6
                "7=1048576:1048576".to_string(), // RLIMIT_NOFILE = 7
            ];
            tracing::debug!("Configuring guest rlimits: {:?}", rlimits);
            ctx.set_rlimits(&rlimits)?;

            // Add filesystem shares via virtiofs
            tracing::info!("Adding filesystem shares via virtiofs:");
            for share in config.fs_shares.shares() {
                let path_str = share.host_path.to_str().ok_or_else(|| {
                    BoxliteError::Engine(format!("Invalid path: {}", share.host_path.display()))
                })?;

                tracing::info!(
                    "  {} → {} ({})",
                    share.tag,
                    share.host_path.display(),
                    if share.read_only { "ro" } else { "rw" }
                );
                ctx.add_virtiofs(&share.tag, path_str, share.read_only)?;
            }

            // Attach disk images via virtio-blk
            if !config.block_devices.devices().is_empty() {
                tracing::info!("Attaching block devices:");
                for disk in config.block_devices.devices() {
                    let path_str = disk.disk_path.to_str().ok_or_else(|| {
                        BoxliteError::Engine(format!(
                            "Invalid disk path: {}",
                            disk.disk_path.display()
                        ))
                    })?;

                    tracing::info!(
                        "  {} → {} ({}, {})",
                        disk.block_id,
                        disk.disk_path.display(),
                        disk.format.as_str(),
                        if disk.read_only {
                            "read-only"
                        } else {
                            "read-write"
                        }
                    );

                    ctx.add_disk_with_format(
                        &disk.block_id,
                        path_str,
                        disk.read_only,
                        disk.format.as_str(),
                    )?;
                }
            }

            // Configure root filesystem based on guest rootfs strategy
            if let crate::rootfs::guest::Strategy::Disk {
                device_path: Some(device_path),
                ..
            } = &config.guest_rootfs.strategy
            {
                // Disk-based boot: use set_root_disk_remount, mounting read-only.
                tracing::info!("Configuring guest rootfs disk remount: {}", device_path);
                ctx.set_root_disk_remount(device_path, Some("ext4"), Some("ro"))?;
            } else {
                // Virtiofs-based boot: use set_rootfs
                let rootfs_str = config.guest_rootfs.path.to_str().ok_or_else(|| {
                    BoxliteError::Engine(format!(
                        "Invalid rootfs path: {}",
                        config.guest_rootfs.path.display()
                    ))
                })?;
                tracing::debug!("Setting box root filesystem (virtiofs): {}", rootfs_str);
                ctx.set_rootfs(rootfs_str)?;
            }

            tracing::debug!("Setting working directory to /");
            // Set working directory (default to root if not specified)
            ctx.set_workdir("/boxlite")?;

            Self::set_entrypoint(&config, &mut ctx)?;

            // Configure gRPC communication channel (Unix socket bridged to vsock)
            // listen=true: libkrun creates socket, host connects, guest accepts via vsock
            let grpc_socket_path = match &config.transport {
                boxlite_shared::BoxTransport::Unix { socket_path } => socket_path
                    .to_str()
                    .ok_or_else(|| BoxliteError::Engine("invalid gRPC socket path".into()))?,
                _ => {
                    return Err(BoxliteError::Engine(
                        "gRPC transport must be Unix socket on host side".into(),
                    ));
                }
            };
            tracing::debug!(
                socket_path = grpc_socket_path,
                guest_port = network::GUEST_AGENT_PORT,
                "Configuring vsock bridge for gRPC"
            );
            ctx.add_vsock_port(network::GUEST_AGENT_PORT, grpc_socket_path, true)?;

            // Configure ready notification channel (Unix socket bridged to vsock)
            // listen=false: host creates socket and listens, guest connects via vsock
            let ready_socket_path = match &config.ready_transport {
                boxlite_shared::BoxTransport::Unix { socket_path } => socket_path
                    .to_str()
                    .ok_or_else(|| BoxliteError::Engine("invalid ready socket path".into()))?,
                _ => {
                    return Err(BoxliteError::Engine(
                        "ready transport must be Unix socket on host side".into(),
                    ));
                }
            };
            tracing::debug!(
                socket_path = ready_socket_path,
                guest_port = network::GUEST_READY_PORT,
                "Configuring vsock bridge for ready notification"
            );
            ctx.add_vsock_port(network::GUEST_READY_PORT, ready_socket_path, false)?;

            // Configure console output redirection if specified
            if let Some(console_path) = &config.console_output {
                let console_path_str = console_path.to_str().ok_or_else(|| {
                    BoxliteError::Engine(format!(
                        "Invalid console output path: {}",
                        console_path.display()
                    ))
                })?;
                tracing::info!(console_path = console_path_str, "Console output configured");
                ctx.set_console_output(console_path_str)?;
            }

            ctx
        };

        Ok(KrunVmmInstance {
            transport: config.transport,
            context: ctx,
            probe: crate::system_check::hypervisor_probe(),
        })
    }
}
