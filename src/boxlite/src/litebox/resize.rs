//! Online CPU, memory and root-disk allocation and recovery.

use boxlite_shared::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};

use super::BoxResources;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::vmm::{VmHandle, VmmError};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::{io, time::Duration};

const ONLINE_GROW_MAX_GB: u64 = 1024;

/// How long LiteBox waits for the shim's disk reply. The device works on its
/// own budget, so giving up here never cancels a growth that has begun.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);

/// Absolute targets. An empty request queries the current allocation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResizeOptions {
    /// Root disk capacity in binary GiB, from 1 through 1024; growth only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_size_gb: Option<u64>,
    /// Total nominal VM memory in MiB, in 128 MiB increments from boot RAM up to the default online resize ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// CPU cores, including fractions, within the original vCPU ceiling.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::runtime::cpu_count::serialize_optional"
    )]
    pub cpus: Option<f64>,
}

impl ResizeOptions {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.disk_size_gb.is_none() && self.memory_mib.is_none() && self.cpus.is_none()
    }

    pub(crate) fn validate(&self) -> BoxliteResult<()> {
        if let Some(cpus) = self.cpus {
            crate::runtime::cpu_count::CpuCount::new(cpus)?;
        }
        if let Some(memory_mib) = self.memory_mib
            && memory_mib == 0
        {
            return Err(BoxliteError::InvalidArgument(
                "memory_mib must be greater than 0".into(),
            ));
        }
        if let Some(size) = self.disk_size_gb
            && !(1..=ONLINE_GROW_MAX_GB).contains(&size)
        {
            return Err(BoxliteError::InvalidArgument(format!(
                "disk_size_gb must be between 1 and {ONLINE_GROW_MAX_GB}, got {size}"
            )));
        }
        Ok(())
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
    fn target(self, current: BoxResources) -> BoxliteResult<BoxResources> {
        self.validate()?;
        let disk_size_gb = self.disk_size_gb.unwrap_or(current.disk_size_gb);
        if disk_size_gb < current.disk_size_gb {
            return Err(BoxliteError::InvalidArgument(format!(
                "cannot shrink disk from {} GiB to {disk_size_gb} GiB",
                current.disk_size_gb
            )));
        }
        Ok(BoxResources {
            disk_size_gb,
            ..current
        })
    }
}

impl super::box_impl::BoxImpl {
    pub(crate) async fn resize(&self, options: ResizeOptions) -> BoxliteResult<BoxResources> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.resize_native(options).await
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = options;
            Err(BoxliteError::Unsupported(
                "online resize requires the native Linux VMM".into(),
            ))
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    async fn resize_native(&self, options: ResizeOptions) -> BoxliteResult<BoxResources> {
        options.validate()?;
        let caps = VmHandle::engine_capabilities(self.config.engine_kind);
        if options.cpus.is_some() && !caps.dynamic_vcpus {
            return Err(BoxliteError::Unsupported(
                "CPU resize requires Native Linux x86_64".into(),
            ));
        }
        if !caps.disk_resize {
            return Err(BoxliteError::Unsupported(
                "resize requires the native Linux VMM".into(),
            ));
        }
        let _disk = crate::lock::OwnedLockGuard::new_async(self.disk_locker()?).await;
        let _guard = self.acquire_operation_lock().await?;
        self.resize_admitted(options).await
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    async fn resize_admitted(&self, options: ResizeOptions) -> BoxliteResult<BoxResources> {
        use crate::runtime::types::BoxStatus;

        if self.runtime.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(format!(
                "Cannot resize box {}: runtime is shutting down",
                self.id()
            )));
        }

        // Refresh without waiting on the shared DB connection so a concurrent
        // stop holding the DB lock cannot deadlock against the operation lock.
        let state = self
            .runtime
            .box_manager
            .store()
            .try_load_state(self.id().as_str())?;
        self.refresh_cached_state(&state)?;

        match state.status {
            BoxStatus::Running => {
                if self.shutdown_token.is_cancelled() {
                    return Err(BoxliteError::Stopped(format!(
                        "Cannot resize box {}: handle is invalidated",
                        self.id()
                    )));
                }
                self.resize_running_locked(options, &state).await
            }
            BoxStatus::Configured | BoxStatus::Stopped => {
                self.resize_offline_locked(options, &state).await
            }
            status => Err(BoxliteError::InvalidState(format!(
                "cannot resize box {} while status is {status}",
                self.id()
            ))),
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    async fn resize_running_locked(
        &self,
        options: ResizeOptions,
        state: &crate::runtime::types::BoxState,
    ) -> BoxliteResult<BoxResources> {
        let live = self.existing_live_state_locked().await?;
        let boot_config = live.boot_config.as_ref().unwrap_or(&self.config);
        if let Some(cores) = options.cpus {
            let cpu = crate::runtime::cpu_count::CpuCount::new(cores)?;
            self.validate_cpu_resize_for_options(&boot_config.options, cpu, true)?;
        }
        let mut current = BoxResources::from_disk(
            &self.layout.disk_path(),
            &boot_config.options,
            state,
            self.config.engine_kind,
        )?;

        if options.is_empty() {
            self.resize_memory(
                boot_config,
                &live.vm,
                &live.guest_session,
                None,
                &mut current,
            )
            .await?;
            return Ok(current);
        }

        // Sequential execution order: memory → CPU → root disk, persisting each
        // completed dimension immediately so partial progress stays truthful.
        if let Some(memory_mib) = options.memory_mib {
            self.resize_memory(
                boot_config,
                &live.vm,
                &live.guest_session,
                Some(memory_mib),
                &mut current,
            )
            .await?;
        }

        if let Some(cores) = options.cpus {
            let target = crate::runtime::cpu_count::CpuCount::new(cores)?;
            self.apply_cpus_online_locked(live, state, target, &mut current)
                .await?;
        }

        if let Some(disk_size_gb) = options.disk_size_gb {
            let target = ResizeOptions {
                disk_size_gb: Some(disk_size_gb),
                ..ResizeOptions::default()
            }
            .target(current)?;
            let bytes = target.disk_size_gb * (1 << 30);

            // An equal target repeats device confirmation and completes pending steps.
            grow_disk(&live.vm, bytes).await?;

            let filesystem = tokio::time::timeout(Duration::from_secs(60), async {
                live.guest_session
                    .guest()
                    .await?
                    .resize_filesystem(bytes)
                    .await
            })
            .await
            .unwrap_or_else(|_| {
                Err(BoxliteError::Engine(
                    "guest filesystem resize timed out".into(),
                ))
            });
            filesystem.map_err(|error| partial_resize_error(target, error))?;

            self.runtime
                .box_manager
                .save_disk_size(&self.config.id, target.disk_size_gb)
                .map_err(|error| {
                    BoxliteError::Database(format!(
                        "disk resize partially completed: {} GiB allocated and filesystem expanded, state persistence failed: {error}; retry the target",
                        target.disk_size_gb
                    ))
                })?;
            self.state.write().disk_size_gb = Some(target.disk_size_gb);
            current.disk_size_gb = target.disk_size_gb;
        }

        Ok(current)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    async fn resize_offline_locked(
        &self,
        options: ResizeOptions,
        state: &crate::runtime::types::BoxState,
    ) -> BoxliteResult<BoxResources> {
        let mut current = BoxResources::from_disk(
            &self.layout.disk_path(),
            &self.config.options,
            state,
            self.config.engine_kind,
        )?;
        current.memory_mib = Some(state.effective_memory_mib(self.config.options.memory_mib));

        if options.is_empty() {
            return Ok(current);
        }

        self.ensure_disk_mutable()?;

        if let Some(cores) = options.cpus {
            let cpu = crate::runtime::cpu_count::CpuCount::new(cores)?;
            self.validate_cpu_resize(cpu, false)?;
        }
        let disk_target = if let Some(disk_size_gb) = options.disk_size_gb {
            Some(
                ResizeOptions {
                    disk_size_gb: Some(disk_size_gb),
                    ..ResizeOptions::default()
                }
                .target(current)?
                .disk_size_gb,
            )
        } else {
            None
        };

        // Sequential execution order: memory → CPU → root disk.
        if let Some(memory_mib) = options.memory_mib {
            self.runtime
                .box_manager
                .save_memory_resize_offline(&self.config.id, memory_mib)?;
            {
                let mut guard = self.state.write();
                guard.memory_mib = Some(memory_mib);
                guard.memory_resize = None;
            }
            current.memory_mib = Some(memory_mib);
        }

        if let Some(cores) = options.cpus {
            let target = crate::runtime::cpu_count::CpuCount::new(cores)?;
            self.runtime
                .box_manager
                .save_cpu_resize_offline(&self.config.id, target)?;
            self.state.write().cpu_allocation = Some(target);
            current.cpus = Some(target);
            current.max_cpus = current.max_cpus.max(target.vcpus()).min(64);
        }

        if let Some(target_gb) = disk_target {
            let disk_path = self.layout.disk_path();
            if disk_path.exists() {
                #[cfg(feature = "native")]
                {
                    let bytes = target_gb * (1 << 30);
                    tokio::task::spawn_blocking(move || {
                        boxlite_vmm::grow_qcow2_offline(&disk_path, bytes)
                    })
                    .await
                    .map_err(|err| {
                        BoxliteError::Internal(format!("offline disk grow task: {err}"))
                    })?
                    .map_err(|err| {
                        BoxliteError::Storage(format!(
                            "offline disk grow to {target_gb} GiB failed: {err}"
                        ))
                    })?;
                }
                #[cfg(not(feature = "native"))]
                {
                    let _ = disk_path;
                    return Err(BoxliteError::Unsupported(
                        "offline disk grow requires the native VMM feature".into(),
                    ));
                }
            }
            self.runtime
                .box_manager
                .save_disk_size(&self.config.id, target_gb)?;
            self.state.write().disk_size_gb = Some(target_gb);
            current.disk_size_gb = target_gb;
        }

        Ok(current)
    }
}

/// Grow the root disk of `vm`'s run to `bytes` and confirm the capacity the
/// shim reports. The shim's reply is the only confirmation: without it the
/// capacity is unknown, and the same target may be requested again.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn grow_disk(vm: &VmHandle, bytes: u64) -> BoxliteResult<()> {
    let actual = vm
        .resize_disk(bytes, REPLY_TIMEOUT)
        .await
        .map_err(unconfirmed_resize)?;
    if actual == bytes {
        return Ok(());
    }
    Err(BoxliteError::Engine(format!(
        "disk resize completion is unknown: shim reported {actual} disk bytes, requested {bytes}; retry the target"
    )))
}

/// Why the shim did not confirm the requested capacity. Only a shim without a
/// control channel, or one that refused the request, is known to have left the
/// disk alone; every other outcome may have grown it.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn unconfirmed_resize(error: VmmError) -> BoxliteError {
    let unknown = |reason: String| {
        BoxliteError::Engine(format!(
            "disk resize completion is unknown: {reason}; retry the target"
        ))
    };
    match error {
        VmmError::Unavailable(_) => BoxliteError::Unsupported(
            "shim has no disk control channel; restart with the current runtime".into(),
        ),
        VmmError::Unsupported(reason) => BoxliteError::Unsupported(reason.into()),
        VmmError::PauseCancelled(reason) => unknown(reason),
        // The device stopped before or during the growth.
        VmmError::Runtime(BoxliteError::Engine(reason)) => BoxliteError::Engine(format!(
            "disk resize completion is unknown: {reason}; query allocation or retry the target"
        )),
        // The shim judged the request invalid, or the run it belongs to is gone.
        VmmError::Runtime(error) => error,
        VmmError::Io(error) if error.kind() == io::ErrorKind::TimedOut => {
            unknown("reply timed out".into())
        }
        VmmError::Worker(error) => unknown(error.to_string()),
        // An older shim speaks another protocol on the same socket path.
        VmmError::Io(error) => BoxliteError::Engine(format!(
            "disk resize completion is unknown: {error}; retry the target. \
             If the shim is older than the runtime, restart the box with matching versions."
        )),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn partial_resize_error(resources: BoxResources, error: BoxliteError) -> BoxliteError {
    let message = format!(
        "disk resize partially completed: {} GiB allocated, filesystem grow failed: {error}; retry the target",
        resources.disk_size_gb
    );
    match error {
        BoxliteError::Unsupported(_) => BoxliteError::Unsupported(message),
        BoxliteError::InvalidArgument(_) => BoxliteError::InvalidArgument(message),
        _ => BoxliteError::Engine(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_cpu_wire_contract() {
        let mut request: ResizeOptions = serde_json::from_str(r#"{"cpus":1.5}"#).unwrap();
        request.validate().unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), r#"{"cpus":1.5}"#);
        request.memory_mib = Some(1024);
        request.disk_size_gb = Some(15);
        request.validate().unwrap();
        let zero_mem = ResizeOptions {
            memory_mib: Some(0),
            ..Default::default()
        };
        assert!(zero_mem.validate().is_err());
        let result: BoxResources =
            serde_json::from_str(r#"{"disk_size_gb":10,"cpus":1.5,"max_cpus":8}"#).unwrap();
        assert_eq!(result.cpus.unwrap().cores(), 1.5);
        assert_eq!(
            serde_json::from_str::<BoxResources>(&serde_json::to_string(&result).unwrap()).unwrap(),
            result
        );
    }

    #[test]
    fn resize_disk_targets_and_wire_contract() {
        let current: BoxResources = serde_json::from_str(r#"{"disk_size_gb":10}"#).unwrap();
        assert_eq!((current.cpus, current.max_cpus), (None, 0));
        assert_eq!(
            serde_json::to_value(current).unwrap(),
            serde_json::json!({"disk_size_gb": 10})
        );
        let with_memory = BoxResources {
            disk_size_gb: 10,
            memory_mib: Some(512),
            requested_memory_mib: Some(1024),
            plugged_hotplug_memory_mib: Some(256),
            pending_memory_mib: Some(1024),
            ..current
        };
        let encoded = serde_json::to_value(with_memory).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "disk_size_gb": 10,
                "memory_mib": 512,
                "requested_memory_mib": 1024,
                "plugged_hotplug_memory_mib": 256,
                "pending_memory_mib": 1024,
            })
        );
        assert_eq!(
            serde_json::from_value::<BoxResources>(encoded).unwrap(),
            with_memory
        );
        assert_eq!(ResizeOptions::default().target(current).unwrap(), current);
        assert_eq!(
            serde_json::to_value(ResizeOptions::default()).unwrap(),
            serde_json::json!({})
        );
        for size in [10, 20, 1024] {
            let options: ResizeOptions =
                serde_json::from_value(serde_json::json!({"disk_size_gb": size})).unwrap();
            assert_eq!(options.target(current).unwrap().disk_size_gb, size);
        }
        for size in [0, 1, 9, 1025, u64::MAX] {
            assert!(
                ResizeOptions {
                    disk_size_gb: Some(size),
                    ..ResizeOptions::default()
                }
                .target(current)
                .is_err()
            );
        }
        assert_eq!(
            ResizeOptions {
                disk_size_gb: Some(1),
                ..ResizeOptions::default()
            }
            .target(BoxResources::disk_only(1))
            .unwrap()
            .disk_size_gb,
            1
        );
        for body in [
            r#"{"disk_size_gb":-1}"#,
            r#"{"disk_size_gb":1.5}"#,
            r#"{"unknown":2}"#,
        ] {
            assert!(serde_json::from_str::<ResizeOptions>(body).is_err());
        }
    }
}

/// The grow against a stand-in shim, through the handle.
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod shim_tests {
    use super::*;
    use crate::runtime::id::BoxIDMint;
    use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
    use crate::vmm::vmm_socket::{self, ControlError};
    use crate::vmm::{VmHandle, VmmKind};
    use boxlite_shared::BoxliteError::{Engine, Unsupported};

    use crate::litebox::box_impl::ChildGuard;

    fn stand_in() -> (tempfile::TempDir, BoxFilesystemLayout, ChildGuard, VmHandle) {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let id = BoxIDMint::mint();
        let layout = BoxFilesystemLayout::new(
            home.path().join(id.as_str()),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let (child, vm) = crate::vmm::controller::stand_in_shim(&layout, &id, VmmKind::Native);
        (home, layout, ChildGuard(child), vm)
    }

    #[test]
    fn device_timeout_leaves_capacity_unknown() {
        let error = unconfirmed_resize(io::Error::from(io::ErrorKind::TimedOut).into());
        assert!(
            matches!(error, Engine(message) if message.contains("reply timed out")
            && message.contains("retry the target"))
        );
    }

    #[tokio::test]
    async fn a_shim_without_resize_support_refuses_growth() {
        let (_home, layout, _shim, vm) = stand_in();
        vmm_socket::serve(&layout.sockets().vmm_sock(), |_, _| {
            Err(ControlError::Unsupported("old engine".into()))
        })
        .unwrap();
        assert!(matches!(grow_disk(&vm, 4096).await, Err(Unsupported(_))));
        layout.cleanup().unwrap();
    }

    #[tokio::test]
    async fn a_grow_reports_uncertainty_to_a_framed_shim() {
        use tokio::io::AsyncReadExt;

        let (_home, layout, _shim, vm) = stand_in();
        let listener = tokio::net::UnixListener::bind(layout.sockets().vmm_sock()).unwrap();
        // A shim of an older runtime reads a frame length where the host
        // writes its request, then closes.
        let old_peer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let length = stream.read_u32_le().await.unwrap();
            assert_eq!(length, u32::from_le_bytes(*b"POST"));
            assert!(length > 4096);
        };
        let (reply, ()) = tokio::time::timeout(REPLY_TIMEOUT, async {
            tokio::join!(grow_disk(&vm, 4096), old_peer)
        })
        .await
        .unwrap();
        assert!(matches!(
            reply,
            Err(Engine(message)) if message.contains("completion is unknown")
                && message.contains("retry the target")
                && message.contains("matching versions")
        ));
        let _ = layout.cleanup();
    }
}
