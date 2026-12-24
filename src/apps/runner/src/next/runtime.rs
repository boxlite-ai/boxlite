use super::*;
use boxlite::experimental::{
    ExperimentalFeature, RuntimeBuilder,
    custom_kernel::{self, KernelFormat, KernelOptions},
    native_vmm,
};
use boxlite::{BoxOptions, BoxStatus, BoxliteError, BoxliteOptions, BoxliteRuntime, LiteBox};
use std::sync::Mutex;

pub enum Observation {
    Configured,
    Running(String),
    Stopped,
    Unknown,
}
pub struct Evidence {
    pub empty: bool,
    pub directory_gone: bool,
}
#[derive(Debug)]
pub enum RuntimeError {
    Busy,
    Missing,
    InvalidInput,
    Unknown,
}
type Response<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;
pub trait Instance: Send + Sync {
    fn id(&self) -> String;
    fn info(&self) -> Response<'_, Observation>;
    fn start(&self) -> Response<'_, ()>;
    fn stop(&self) -> Response<'_, ()>;
}
pub trait InstanceRuntime: Send + Sync {
    fn create(&self, name: String, options: BoxOptions) -> Response<'_, (Box<dyn Instance>, bool)>;
    fn get(&self, id: String, by_name: bool) -> Response<'_, Box<dyn Instance>>;
    fn remove(&self, id: String) -> Response<'_, ()>;
    fn evidence(&self, id: String) -> Response<'_, Evidence>;
    fn sweep(&self, protect: Vec<String>) -> Response<'_, usize>;
}

impl From<BoxliteError> for RuntimeError {
    fn from(e: BoxliteError) -> Self {
        match e {
            BoxliteError::NotFound(_) => Self::Missing,
            BoxliteError::InvalidState(_) => Self::Busy,
            BoxliteError::InvalidArgument(_)
            | BoxliteError::Unsupported(_)
            | BoxliteError::Config(_) => Self::InvalidInput,
            _ => Self::Unknown,
        }
    }
}
impl Instance for LiteBox {
    fn id(&self) -> String {
        LiteBox::id(self).to_string()
    }
    fn start(&self) -> Response<'_, ()> {
        Box::pin(async { Ok(LiteBox::start(self).await?) })
    }
    fn stop(&self) -> Response<'_, ()> {
        Box::pin(async { Ok(LiteBox::stop(self).await?) })
    }
    fn info(&self) -> Response<'_, Observation> {
        Box::pin(async {
            let info = LiteBox::info(self).await?;
            Ok(match info.status {
                BoxStatus::Running | BoxStatus::Paused => {
                    let digest = info
                        .resolved_image
                        .map(|x| x.manifest_digest)
                        .unwrap_or(info.image);
                    Observation::Running(if digest.starts_with("sha256:") {
                        digest
                    } else {
                        String::new()
                    })
                }
                BoxStatus::Configured => Observation::Configured,
                BoxStatus::Stopped => Observation::Stopped,
                _ => Observation::Unknown,
            })
        })
    }
}
pub struct LocalRuntime {
    engine: BoxliteRuntime,
    cleanup: Mutex<Option<boxlite::runtime::DeferredSweep>>,
    home: PathBuf,
    cgroups: PathBuf,
    kernel: PathBuf,
}
fn native_options(mut options: BoxOptions, kernel: &std::path::Path) -> BoxOptions {
    native_vmm::configure(&mut options);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options
}
impl LocalRuntime {
    pub async fn open(
        options: BoxliteOptions,
        cgroups: PathBuf,
        kernel: PathBuf,
    ) -> io::Result<Self> {
        if !cgroups.is_absolute()
            || !kernel.is_absolute()
            || !tokio::fs::metadata(&kernel).await?.is_file()
        {
            return Err(invalid(
                "absolute cgroup root and native kernel file required",
            ));
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let opts = options.clone();
            match tokio::task::spawn_blocking(move || {
                RuntimeBuilder::new(opts)
                    .enable(ExperimentalFeature::NativeVmm)
                    .enable(ExperimentalFeature::CustomKernel)
                    .build_with_deferred_sweep()
            })
            .await?
            {
                Ok((engine, cleanup)) => {
                    return Ok(Self {
                        engine,
                        cleanup: Mutex::new(Some(cleanup)),
                        home: options.home_dir,
                        cgroups,
                        kernel,
                    });
                }
                Err(BoxliteError::Internal(msg))
                    if msg.contains("Failed to acquire runtime lock")
                        && tokio::time::Instant::now() < end =>
                {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }
}
impl InstanceRuntime for LocalRuntime {
    fn create(&self, name: String, options: BoxOptions) -> Response<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            let (bx, created) = self
                .engine
                .get_or_create(native_options(options, &self.kernel), Some(name))
                .await?;
            Ok((Box::new(bx) as Box<dyn Instance>, created))
        })
    }
    fn get(&self, id: String, by_name: bool) -> Response<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let bx = self.engine.get(&id).await?.ok_or(RuntimeError::Missing)?;
            if by_name {
                if bx.name() != Some(id.as_str()) {
                    return Err(RuntimeError::Unknown);
                }
            } else if bx.id().to_string() != id {
                return Err(RuntimeError::Unknown);
            }
            Ok(Box::new(bx) as Box<dyn Instance>)
        })
    }
    fn remove(&self, id: String) -> Response<'_, ()> {
        let engine = self.engine.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(engine.remove(&id, true))
            })
            .await
            .map_err(|_| RuntimeError::Unknown)??;
            Ok(())
        })
    }
    fn evidence(&self, id: String) -> Response<'_, Evidence> {
        Box::pin(async move {
            if !super::rpc::identifier(&id) {
                return Err(RuntimeError::Unknown);
            }
            let path = self.cgroups.join(&id).join("cgroup.procs");
            let dir = self.home.join("boxes").join(&id);
            let empty = tokio::fs::read(path)
                .await
                .map_err(|_| RuntimeError::Unknown)?
                .is_empty();
            let directory_gone = !tokio::fs::try_exists(dir)
                .await
                .map_err(|_| RuntimeError::Unknown)?;
            Ok(Evidence {
                empty,
                directory_gone,
            })
        })
    }
    fn sweep(&self, protect: Vec<String>) -> Response<'_, usize> {
        let handle = self.cleanup.lock().unwrap().take();
        Box::pin(async move {
            let handle = handle.ok_or(RuntimeError::Unknown)?;
            Ok(
                tokio::task::spawn_blocking(move || handle.sweep_orphan_directories(&protect))
                    .await
                    .map_err(|_| RuntimeError::Unknown)??,
            )
        })
    }
}

impl State {
    pub async fn timed<T>(&self, f: Response<'_, T>) -> Result<T, RuntimeError> {
        tokio::time::timeout(self.cfg.runtime_timeout, f)
            .await
            .unwrap_or(Err(RuntimeError::Unknown))
    }

    pub async fn destroy(&self, id: &str) -> Finish {
        if id.is_empty() {
            return Finish::Uncertain("REMOVE_FAILED");
        }
        let mut remove = true;
        match self.timed(self.runtime.get(id.into(), false)).await {
            Ok(bx) => {
                let _ = self.timed(bx.info()).await;
            }
            Err(RuntimeError::Missing) => remove = false,
            _ => return Finish::Uncertain("REMOVE_FAILED"),
        }
        if remove {
            for delay in [0, 1, 2, 4] {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
                match self.timed(self.runtime.remove(id.into())).await {
                    Ok(()) | Err(RuntimeError::Missing) => break,
                    Err(RuntimeError::Busy) if delay < 4 => continue,
                    Err(RuntimeError::Busy) => return Finish::Uncertain("REMOVE_BUSY"),
                    Err(_) => return Finish::Uncertain("REMOVE_FAILED"),
                }
            }
        }
        let check = async {
            loop {
                match self.runtime.evidence(id.into()).await {
                    Ok(Evidence {
                        empty: true,
                        directory_gone: true,
                    }) => return Finish::Removed,
                    Ok(Evidence { empty: true, .. }) => return Finish::DiskLeft,
                    Err(_) => return Finish::Uncertain("REMOVE_FAILED"),
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), check)
            .await
            .unwrap_or(Finish::Uncertain("REMOVE_FAILED"))
    }

    pub async fn stop_verified(&self, bx: &dyn Instance) -> Finish {
        for delay in [0, 1, 2, 4] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            let _ = self.timed(bx.stop()).await;
            match self.timed(bx.info()).await {
                Ok(Observation::Stopped | Observation::Configured) => return Finish::Stopped,
                Ok(Observation::Running(_)) => continue,
                _ => return Finish::Uncertain("STOP_FAILED"),
            }
        }
        Finish::Failed("STOP_FAILED")
    }

    pub async fn execute(&self, w: &mut Work, recover: bool) -> Option<Finish> {
        let i = &w.item;
        let launch = matches!(i.kind(), Kind::Create | Kind::Start);
        if !launch {
            if i.kind() == Kind::Destroy {
                return Some(self.destroy(&w.id).await);
            }
            if matches!(w.before.as_str(), "STOPPED" | "EXITED") {
                return Some(Finish::Stopped);
            }
            if recover {
                let Ok(bx) = self.timed(self.runtime.get(w.id.clone(), false)).await else {
                    return None;
                };
                return match self.timed(bx.info()).await {
                    Ok(Observation::Stopped | Observation::Configured) => Some(Finish::Stopped),
                    Ok(Observation::Running(_)) if i.auto_stop => Some(Finish::Failed("NOT_IDLE")),
                    Ok(Observation::Running(_)) => Some(self.stop_verified(&*bx).await),
                    _ => None,
                };
            }
            return Some(
                match self.timed(self.runtime.get(w.id.clone(), false)).await {
                    Ok(bx) => self.stop_verified(&*bx).await,
                    _ => Finish::Uncertain("INSTANCE_NOT_FOUND"),
                },
            );
        }
        let create = i.kind() == Kind::Create;
        let mut permit = None;
        let bx = if create {
            let Some(operation_submission::Payload::Create(input)) = &i.payload else {
                return Some(Finish::Failed("INVALID_INPUT"));
            };
            let Ok(mut opts) = serde_json::from_slice::<BoxOptions>(&input.runtime_spec) else {
                return Some(Finish::Failed("INVALID_INPUT"));
            };
            w.idle_ms = u64::from(opts.auto_stop.unwrap_or_default()) * 1000;
            opts.detach = true;
            opts.auto_stop = Some(0);
            opts.auto_delete = Some(0);
            opts.auto_resume = Some(false);
            let existing = if recover {
                match self.timed(self.runtime.get(i.box_id.clone(), true)).await {
                    Ok(bx) => Some(bx),
                    Err(RuntimeError::Missing) => None,
                    _ => return None,
                }
            } else {
                None
            };
            permit = Some(self.scheduler.starts.acquire().await.ok()?);
            if let Some(bx) = existing {
                w.id = bx.id();
                match self.timed(bx.info()).await {
                    Ok(Observation::Running(digest)) => return Some(Finish::Running(digest)),
                    Ok(Observation::Configured) => bx,
                    _ => return None,
                }
            } else {
                match self
                    .timed(self.runtime.create(i.box_id.clone(), opts))
                    .await
                {
                    Ok((bx, true)) => {
                        w.id = bx.id();
                        bx
                    }
                    Ok((bx, false)) => {
                        w.id = bx.id();
                        drop(permit);
                        if matches!(
                            self.timed(bx.info()).await,
                            Ok(Observation::Stopped | Observation::Configured)
                        ) && !self
                            .db
                            .run(false, {
                                let id = w.id.clone();
                                move |tx| tx.bound(&id)
                            })
                            .await
                            .ok()?
                        {
                            return Some(self.cleanup_create(&w.id, "NAME_CONFLICT").await);
                        }
                        return Some(Finish::Failed("NAME_CONFLICT"));
                    }
                    Err(RuntimeError::Unknown) => return None,
                    Err(_) => return Some(Finish::Failed("CREATE_FAILED")),
                }
            }
        } else {
            let Ok(bx) = self.timed(self.runtime.get(w.id.clone(), false)).await else {
                return Some(Finish::Uncertain("INSTANCE_NOT_FOUND"));
            };
            if recover {
                match self.timed(bx.info()).await {
                    Ok(Observation::Running(digest)) => return Some(Finish::Running(digest)),
                    Ok(Observation::Configured) => {}
                    _ => return None,
                }
            }
            bx
        };
        if permit.is_none() {
            permit = Some(self.scheduler.starts.acquire().await.ok()?);
        }
        let started = self.timed(bx.start()).await;
        drop(permit);
        if started.is_ok() {
            let digest = match self.timed(bx.info()).await {
                Ok(Observation::Running(d)) => d,
                _ => String::new(),
            };
            return Some(Finish::Running(digest));
        }
        if create {
            return Some(self.cleanup_create(&w.id, "START_FAILED").await);
        }
        let stopped = match self.timed(bx.info()).await {
            Ok(Observation::Stopped | Observation::Configured) => true,
            Ok(Observation::Running(_)) => {
                matches!(self.stop_verified(&*bx).await, Finish::Stopped)
            }
            _ => false,
        };
        Some(if stopped {
            Finish::Failed("START_FAILED")
        } else {
            Finish::Uncertain("START_FAILED")
        })
    }
    async fn cleanup_create(&self, id: &str, code: &'static str) -> Finish {
        if matches!(self.destroy(id).await, Finish::Removed) {
            Finish::Failed(code)
        } else {
            Finish::Uncertain(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // macOS can exercise the host-side metadata path without starting a VM.
    // Native VM boot requires a Linux KVM host and a real guest kernel.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn local_native_inventory_sweep_and_lock_timeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        let groups = dir.path().join("cgroup");
        let kernel = dir.path().join("vmlinux");
        std::fs::write(&kernel, b"\x7fELF").unwrap();
        let kept = home.join("boxes/keep");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(home.join("boxes/orphan")).unwrap();
        let opts = BoxliteOptions {
            home_dir: home.clone(),
            ..Default::default()
        };
        let rt = LocalRuntime::open(opts.clone(), groups.clone(), kernel.clone())
            .await
            .unwrap();
        assert!(kept.exists() && home.join("boxes/orphan").exists());
        assert_eq!(rt.sweep(vec!["keep".into()]).await.unwrap(), 1);
        assert!(kept.exists() && !home.join("boxes/orphan").exists());
        let options = BoxOptions {
            detach: true,
            auto_stop: Some(0),
            auto_delete: Some(0),
            auto_resume: Some(false),
            ..Default::default()
        };
        #[cfg(target_arch = "aarch64")]
        let (bx, created) = {
            // The x86 ELF must be rejected by the ARM host. Seed the metadata
            // through Runtime's native ARM configuration for get/remove tests.
            assert!(matches!(
                rt.create("native-test".into(), options.clone()).await,
                Err(RuntimeError::InvalidInput)
            ));
            let mut arm = native_options(options, &kernel);
            custom_kernel::configure(
                &mut arm,
                KernelOptions::new(&kernel).with_format(KernelFormat::Raw),
            );
            let (bx, created) = rt
                .engine
                .get_or_create(arm, Some("native-test".into()))
                .await
                .unwrap();
            (Box::new(bx) as Box<dyn Instance>, created)
        };
        #[cfg(target_arch = "x86_64")]
        let (bx, created) = rt.create("native-test".into(), options).await.unwrap();
        assert!(created);
        assert!(matches!(bx.info().await.unwrap(), Observation::Configured));
        let id = bx.id();
        assert_eq!(rt.get("native-test".into(), true).await.unwrap().id(), id);
        assert!(rt.get("native-test".into(), false).await.is_err());
        drop(bx);
        rt.remove(id.clone()).await.unwrap();
        assert!(matches!(
            rt.get(id.clone(), false).await,
            Err(RuntimeError::Missing)
        ));
        assert!(rt.evidence(id.clone()).await.is_err());
        std::fs::create_dir_all(groups.join(&id)).unwrap();
        std::fs::write(groups.join(&id).join("cgroup.procs"), "42\n").unwrap();
        assert!(!rt.evidence(id.clone()).await.unwrap().empty);
        std::fs::write(groups.join(&id).join("cgroup.procs"), "").unwrap();
        let proof = rt.evidence(id).await.unwrap();
        assert!(proof.empty && proof.directory_gone);
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        assert!(LocalRuntime::open(opts, groups, kernel).await.is_err());
        assert!(start.elapsed() >= Duration::from_secs(30));
    }
    #[test]
    fn native_shim_uses_host_kernel_and_preserves_disk_spec() {
        let mut options = BoxOptions::default();
        options.advanced.engine = Some(boxlite::vmm::VmmKind::Libkrun);
        options.advanced.kernel =
            Some(KernelOptions::new("/request/kernel").with_command_line("untrusted"));
        options.disk_size_gb = Some(17);
        let actual = native_options(options, std::path::Path::new("/host/vmlinux"));
        assert_eq!(actual.advanced.engine, Some(boxlite::vmm::VmmKind::Native));
        assert_eq!(
            actual.advanced.kernel,
            Some(KernelOptions::new("/host/vmlinux").with_format(KernelFormat::Elf))
        );
        assert_eq!(actual.disk_size_gb, Some(17));
    }
}
