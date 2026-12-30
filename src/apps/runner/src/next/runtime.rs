use super::*;
use boxlite::experimental::{
    ExperimentalFeature, RuntimeBuilder,
    custom_kernel::{self, KernelFormat, KernelOptions},
    native_vmm,
};
use boxlite::litebox::{RunExecution, RunMode, RunOutput};
use boxlite::{BoxOptions, BoxStatus, BoxliteError, BoxliteOptions, BoxliteRuntime, LiteBox};
use std::sync::Mutex;
use tracing::Instrument;

pub enum Observation {
    Configured,
    Running(boxlite::ResolvedImage),
    Stopped,
    Failed,
    Unknown,
}
/// Evidence about one requested epoch, including a start followed by exit.
pub enum Launch {
    /// For epoch one, only a configured, never-launched reservation qualifies.
    Unattempted,
    Started(boxlite::ResolvedImage),
    Exited(boxlite::ResolvedImage),
    LiveUnconfirmed,
    NotSpawned,
    Failed,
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
    /// An execution lookup keeps its SDK error class without forwarding diagnostics.
    Exec(&'static str),
}
type Response<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;
pub trait Instance: Send + Sync {
    fn inventory(
        &self,
        _epoch: u64,
    ) -> BoxFuture<'_, boxlite::BoxliteResult<Vec<boxlite::ExecutionInfo>>> {
        Box::pin(async { Err(BoxliteError::Unsupported("inventory".into())) })
    }
    fn run(
        &self,
        epoch: u64,
        command: boxlite::BoxCommand,
        mode: RunMode,
        until: tokio::time::Instant,
    ) -> BoxFuture<'_, RunExecution<RunOutput>> {
        Box::pin(async move {
            match mode {
                RunMode::Capture(limit) => self
                    .exec(epoch, command, limit, until)
                    .await
                    .map(RunOutput::Captured),
                RunMode::Stream => RunExecution {
                    submitted: false,
                    id: None,
                    timed_out: false,
                    result: Err(BoxliteError::Unsupported("streaming".into())),
                },
            }
        })
    }
    fn recover_session<'a>(
        &'a self,
        _epoch: u64,
        _id: &'a str,
    ) -> BoxFuture<'a, boxlite::BoxliteResult<boxlite::litebox::RunSession>> {
        Box::pin(async { Err(BoxliteError::NotFound("execution".into())) })
    }
    fn exec(
        &self,
        _epoch: u64,
        _command: boxlite::BoxCommand,
        _limit: usize,
        _until: tokio::time::Instant,
    ) -> BoxFuture<'_, boxlite::litebox::RunExecution> {
        Box::pin(async {
            boxlite::litebox::RunExecution {
                submitted: false,
                id: None,
                timed_out: false,
                result: Err(BoxliteError::Unsupported("sync exec".into())),
            }
        })
    }
    fn idle(&self, _epoch: u64) -> Response<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn id(&self) -> String;
    fn info(&self) -> Response<'_, Observation>;
    fn launch_info(&self, epoch: u64) -> Response<'_, Launch>;
    fn start(&self, epoch: u64) -> Response<'_, ()>;
    fn stop(&self) -> Response<'_, ()>;
}
pub trait InstanceRuntime: Send + Sync {
    /// Populate the same cache used by Create. Simulated runtimes may lack an image store.
    fn pull_image(&self, _image: String) -> Response<'_, ()> {
        Box::pin(async { Err(RuntimeError::InvalidInput) })
    }
    fn instance(&self, id: String) -> Response<'_, Box<dyn Instance>> {
        self.get(id, false)
    }
    fn mint_id(&self, _name: &str) -> String {
        boxlite::BoxIDMint::mint().to_string()
    }
    fn create(
        &self,
        id: String,
        name: String,
        options: BoxOptions,
    ) -> Response<'_, (Box<dyn Instance>, bool)>;
    fn remove_orphan(&self, id: String) -> Response<'_, ()>;
    fn get(&self, id: String, by_name: bool) -> Response<'_, Box<dyn Instance>>;
    fn remove(&self, id: String) -> Response<'_, ()>;
    fn evidence(&self, id: String) -> Response<'_, Evidence>;
    fn processes_empty(&self, id: String) -> Response<'_, bool> {
        Box::pin(async move { Ok(self.evidence(id).await?.empty) })
    }
    fn directory_gone(&self, id: String) -> Response<'_, bool> {
        Box::pin(async move { Ok(self.evidence(id).await?.directory_gone) })
    }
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
    fn inventory(
        &self,
        epoch: u64,
    ) -> BoxFuture<'_, boxlite::BoxliteResult<Vec<boxlite::ExecutionInfo>>> {
        Box::pin(self.sessions_for_epoch(epoch))
    }
    fn run(
        &self,
        epoch: u64,
        command: boxlite::BoxCommand,
        mode: RunMode,
        until: tokio::time::Instant,
    ) -> BoxFuture<'_, RunExecution<RunOutput>> {
        Box::pin(self.run_for_epoch(epoch, command, mode, until))
    }
    fn recover_session<'a>(
        &'a self,
        epoch: u64,
        id: &'a str,
    ) -> BoxFuture<'a, boxlite::BoxliteResult<boxlite::litebox::RunSession>> {
        Box::pin(self.recover_for_epoch(epoch, id))
    }
    fn exec(
        &self,
        epoch: u64,
        command: boxlite::BoxCommand,
        limit: usize,
        until: tokio::time::Instant,
    ) -> BoxFuture<'_, boxlite::litebox::RunExecution> {
        Box::pin(self.exec_for_epoch(epoch, command, limit, until))
    }
    fn idle(&self, epoch: u64) -> Response<'_, bool> {
        Box::pin(async move { Ok(self.idle_for_epoch(epoch).await?) })
    }
    fn id(&self) -> String {
        LiteBox::id(self).to_string()
    }
    fn start(&self, epoch: u64) -> Response<'_, ()> {
        Box::pin(async move { Ok(self.start_for_epoch(epoch).await?) })
    }
    fn stop(&self) -> Response<'_, ()> {
        Box::pin(async { Ok(LiteBox::stop(self).await?) })
    }
    fn info(&self) -> Response<'_, Observation> {
        Box::pin(async {
            let (info, marker) =
                tracing::debug_span!(target: "boxlite.boot", "runner.read_box_state")
                    .in_scope(|| self.local_launch_info())?;
            if info.status == BoxStatus::Failed
                && info.pid.is_none()
                && matches!(marker, Some(boxlite::litebox::RunnerLaunch::NotSpawned(_)))
            {
                return Ok(Observation::Stopped);
            }
            Ok(observe(info))
        })
    }
    fn launch_info(&self, epoch: u64) -> Response<'_, Launch> {
        Box::pin(async move {
            let (info, marker) = self.local_launch_info()?;
            Ok(launch(info, marker, epoch))
        })
    }
}

fn launch(
    info: boxlite::BoxInfo,
    marker: Option<boxlite::litebox::RunnerLaunch>,
    epoch: u64,
) -> Launch {
    use boxlite::litebox::RunnerLaunch as Mark;
    let Some(mark) = marker else {
        return Launch::Unknown;
    };
    if epoch == 1 && mark.epoch() == 0 {
        return if mark == Mark::NotSpawned(0)
            && info.status == BoxStatus::Configured
            && info.pid.is_none()
            && info.started_at.is_none()
        {
            Launch::Unattempted
        } else {
            Launch::Unknown
        };
    }
    if mark.epoch() < epoch
        && !matches!(mark, Mark::Spawning(_))
        && info.pid.is_none()
        && info.status.can_start()
    {
        return Launch::Unattempted;
    }
    if mark.epoch() != epoch {
        return Launch::Unknown;
    }
    match mark {
        Mark::Started(_)
            if info.started_at.is_some() && info.status.is_active() && info.pid.is_some() =>
        {
            Launch::Started(digest(info))
        }
        Mark::Started(_)
            if info.started_at.is_some()
                && info.status == BoxStatus::Stopped
                && info.pid.is_none() =>
        {
            Launch::Exited(digest(info))
        }
        Mark::Spawning(_) | Mark::Failed(_) if info.status.is_active() && info.pid.is_some() => {
            Launch::LiveUnconfirmed
        }
        Mark::NotSpawned(_) if info.pid.is_none() && info.status.can_start() => Launch::NotSpawned,
        Mark::Failed(_) if info.pid.is_none() && info.status.can_start() => Launch::Failed,
        _ => Launch::Unknown,
    }
}

fn digest(info: boxlite::BoxInfo) -> boxlite::ResolvedImage {
    let mut image = info.resolved_image.unwrap_or(boxlite::ResolvedImage {
        manifest_digest: info.image,
        total_layer_size: 0,
    });
    if !image.manifest_digest.starts_with("sha256:") {
        image.manifest_digest.clear();
    }
    image
}

fn observe(info: boxlite::BoxInfo) -> Observation {
    match info.status {
        BoxStatus::Running | BoxStatus::Paused => Observation::Running(digest(info)),
        BoxStatus::Configured => Observation::Configured,
        BoxStatus::Stopped => Observation::Stopped,
        BoxStatus::Failed => Observation::Failed,
        _ => Observation::Unknown,
    }
}
pub struct LocalRuntime {
    engine: BoxliteRuntime,
    inventory: boxlite::runtime::LocalInventory,
    cleanup: Mutex<Option<boxlite::runtime::DeferredSweep>>,
    home: PathBuf,
    cgroups: PathBuf,
    kernel: PathBuf,
}

fn allows_nested_virtualization(capabilities: &[String]) -> bool {
    capabilities
        .iter()
        .any(|cap| cap == ExperimentalFeature::NestedVirtualization.token())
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
    async fn read_processes(&self, id: &str) -> Result<bool, RuntimeError> {
        if !super::rpc::identifier(id) {
            return Err(RuntimeError::Unknown);
        }
        tokio::fs::read(self.cgroups.join(id).join("cgroup.procs"))
            .await
            .map(|bytes| bytes.is_empty())
            .map_err(|_| RuntimeError::Unknown)
    }

    async fn directory_absent(&self, id: &str) -> Result<bool, RuntimeError> {
        if !super::rpc::identifier(id) {
            return Err(RuntimeError::Unknown);
        }
        tokio::fs::try_exists(self.home.join("boxes").join(id))
            .await
            .map(|exists| !exists)
            .map_err(|_| RuntimeError::Unknown)
    }

    #[cfg(test)]
    pub(super) fn test_engine(&self) -> &BoxliteRuntime {
        &self.engine
    }

    pub async fn open(
        options: BoxliteOptions,
        cgroups: PathBuf,
        kernel: PathBuf,
    ) -> io::Result<Self> {
        Self::open_native(options, cgroups, kernel, false).await
    }

    /// Snapshot the Runner's grants before registration takes ownership of its settings.
    /// Runtime checks both submitted and persisted Box options against these grants.
    pub fn open_for_runner(
        settings: &Settings,
        home_dir: PathBuf,
        cgroups: PathBuf,
        kernel: PathBuf,
    ) -> impl Future<Output = io::Result<Self>> + use<> {
        let nested = allows_nested_virtualization(&settings.registration.capabilities);
        let options = BoxliteOptions {
            home_dir,
            ..Default::default()
        };
        Self::open_native(options, cgroups, kernel, nested)
    }

    async fn open_native(
        options: BoxliteOptions,
        cgroups: PathBuf,
        kernel: PathBuf,
        nested: bool,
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
                let mut builder = RuntimeBuilder::new(opts)
                    .enable(ExperimentalFeature::NativeVmm)
                    .enable(ExperimentalFeature::CustomKernel);
                if nested {
                    builder = builder.enable(ExperimentalFeature::NestedVirtualization);
                }
                builder.build_with_deferred_sweep()
            })
            .await?
            {
                Ok((engine, cleanup)) => {
                    return Ok(Self {
                        engine,
                        inventory: cleanup.inventory(),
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
    fn pull_image(&self, image: String) -> Response<'_, ()> {
        Box::pin(async move {
            self.engine.images()?.pull(&image).await?;
            Ok(())
        })
    }

    fn instance(&self, id: String) -> Response<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let id = boxlite::BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?;
            let bx = self
                .inventory
                .instance(&id)
                .await
                .map_err(|error| match error {
                    BoxliteError::NotFound(_) => RuntimeError::Missing,
                    _ => RuntimeError::Exec(error.http().2),
                })?
                .ok_or(RuntimeError::Missing)?;
            Ok(Box::new(bx) as Box<dyn Instance>)
        })
    }
    fn create(
        &self,
        id: String,
        name: String,
        options: BoxOptions,
    ) -> Response<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            let id = boxlite::BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?;
            let (bx, created) = self
                .inventory
                .get_or_create(id, name, native_options(options, &self.kernel))
                .await?;
            Ok((Box::new(bx) as Box<dyn Instance>, created))
        })
    }
    fn remove_orphan(&self, id: String) -> Response<'_, ()> {
        let inventory = self.inventory.clone();
        Box::pin(async move {
            let id = boxlite::BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?;
            tokio::task::spawn_blocking(move || inventory.remove_orphan(&id))
                .await
                .map_err(|_| RuntimeError::Unknown)??;
            Ok(())
        })
    }
    fn get(&self, id: String, by_name: bool) -> Response<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let bx = match self.engine.get(&id).await {
                // Runtime checks exact names before looking for ID prefixes.
                Err(BoxliteError::InvalidArgument(reason))
                    if by_name && reason.starts_with("multiple boxes match prefix") =>
                {
                    return Err(RuntimeError::Missing);
                }
                other => other?.ok_or(RuntimeError::Missing)?,
            };
            if by_name {
                if bx.name() != Some(id.as_str()) {
                    // An exact ID can shadow a name. Only a shorter prefix
                    // proves the name lookup missed.
                    return Err(if bx.id().as_str() != id {
                        RuntimeError::Missing
                    } else {
                        RuntimeError::Unknown
                    });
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
    fn processes_empty(&self, id: String) -> Response<'_, bool> {
        Box::pin(async move { self.read_processes(&id).await })
    }
    fn directory_gone(&self, id: String) -> Response<'_, bool> {
        Box::pin(async move { self.directory_absent(&id).await })
    }
    fn evidence(&self, id: String) -> Response<'_, Evidence> {
        Box::pin(async move {
            let empty = self
                .read_processes(&id)
                .instrument(tracing::debug_span!(target: "boxlite.boot", "runner.check_cgroup"))
                .await?;
            let directory_gone = self
                .directory_absent(&id)
                .instrument(tracing::debug_span!(target: "boxlite.boot", "runner.check_box_dir"))
                .await?;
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
        let mut never_spawned = false;
        match self
            .timed(self.runtime.get(id.into(), false))
            .instrument(tracing::debug_span!(target: "boxlite.boot", "runner.lookup_box"))
            .await
        {
            Ok(bx) => {
                // A first launch can fail before the jailer creates its cgroup.
                // Never extend this exception to a restart or a missing handle.
                never_spawned = matches!(
                    self.timed(bx.launch_info(1))
                        .instrument(
                            tracing::debug_span!(target: "boxlite.boot", "runner.launch_info")
                        )
                        .await,
                    Ok(Launch::NotSpawned | Launch::Unattempted)
                );
            }
            Err(RuntimeError::Missing) => remove = false,
            _ => return Finish::Uncertain("REMOVE_FAILED"),
        }
        if remove {
            for delay in [0, 1, 2, 4] {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
                match self
                    .timed(self.runtime.remove(id.into()))
                    .instrument(tracing::debug_span!(target: "boxlite.boot", "runner.remove_box"))
                    .await
                {
                    Ok(()) | Err(RuntimeError::Missing) => break,
                    Err(RuntimeError::Busy) if delay < 4 => continue,
                    Err(RuntimeError::Busy) => return Finish::Uncertain("REMOVE_BUSY"),
                    Err(_) => return Finish::Uncertain("REMOVE_FAILED"),
                }
            }
        }
        let check = async {
            if never_spawned {
                return match self
                    .runtime
                    .directory_gone(id.into())
                    .instrument(
                        tracing::debug_span!(target: "boxlite.boot", "runner.check_box_dir"),
                    )
                    .await
                {
                    Ok(true) => Finish::Removed,
                    Ok(false) => Finish::DiskLeft,
                    Err(_) => Finish::Uncertain("REMOVE_FAILED"),
                };
            }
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

    // The caller holds the box claim and has matched this exact run.
    // A failed init clears the launcher's PID even if descendants survived.
    pub(super) async fn verify_failed_start(&self, id: String, verified: Finish) -> Finish {
        if matches!(self.timed(self.runtime.processes_empty(id)).await, Ok(true)) {
            verified
        } else {
            Finish::Uncertain("START_FAILED")
        }
    }

    pub(super) async fn settle_failed_start(
        &self,
        bx: &dyn Instance,
        launch: Launch,
        verified: Finish,
    ) -> Finish {
        match launch {
            Launch::NotSpawned | Launch::Unattempted => return verified,
            Launch::Failed | Launch::Exited(_) => {}
            Launch::Started(_) | Launch::LiveUnconfirmed => {
                if !matches!(self.stop_verified(bx).await, Finish::Stopped) {
                    return Finish::Uncertain("START_FAILED");
                }
            }
            Launch::Unknown => return Finish::Uncertain("START_FAILED"),
        }
        self.verify_failed_start(bx.id(), verified).await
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
            // Old journals lack an ID. A namesake alone cannot prove ownership.
            if recover && w.id.is_empty() {
                return None;
            }
            let Some(operation_submission::Payload::Create(input)) = &i.payload else {
                return Some(Finish::Failed("INVALID_INPUT"));
            };
            let Ok(mut opts) = serde_json::from_slice::<BoxOptions>(&input.runtime_spec) else {
                return Some(Finish::Failed("INVALID_INPUT"));
            };
            if !opts.advanced.security.jailer_enabled {
                return Some(Finish::Failed("INVALID_INPUT"));
            }
            w.idle_ms = u64::from(opts.auto_stop.unwrap_or_default()) * 1000;
            opts.detach = true;
            opts.auto_stop = Some(0);
            opts.auto_delete = Some(0);
            opts.auto_resume = Some(false);
            let existing = if recover {
                match self
                    .timed(self.runtime.get(w.id.clone(), false))
                    .instrument(tracing::info_span!(target: "cp.operation", "runner.lookup_box"))
                    .await
                {
                    Ok(bx) => Some(bx),
                    Err(RuntimeError::Missing) => None,
                    _ => return None,
                }
            } else {
                None
            };
            permit = Some(
                self.scheduler
                    .starts
                    .acquire()
                    .instrument(
                        tracing::info_span!(target: "cp.operation", "runner.wait_boot_slot"),
                    )
                    .await
                    .ok()?,
            );
            if let Some(bx) = existing {
                bx
            } else {
                match self
                    .timed(self.runtime.create(w.id.clone(), i.box_id.clone(), opts))
                    .instrument(
                        tracing::info_span!(target: "cp.operation", "inventory.get_or_create"),
                    )
                    .await
                {
                    Ok((bx, true)) if bx.id() == w.id => bx,
                    Ok((_, true)) => return None,
                    Ok((_, false)) if recover => {
                        // The reserved ID was absent. A name collision during
                        // replay cannot transfer the journal's authority.
                        return Some(Finish::Failed("NAME_CONFLICT"));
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
                            .instrument(
                                tracing::info_span!(target: "cp.operation", "runner.journal.bound"),
                            )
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
            match self.timed(self.runtime.get(w.id.clone(), false)).await {
                Ok(bx) => bx,
                Err(RuntimeError::Missing) => return Some(Finish::Uncertain("INSTANCE_NOT_FOUND")),
                Err(_) => return None,
            }
        };
        if recover {
            match self
                .timed(bx.launch_info(w.epoch))
                .instrument(tracing::info_span!(target: "cp.operation", "runner.launch_info"))
                .await
            {
                // The independent exit observation releases compute after
                // recording a successful start, even if the run already ended.
                Ok(Launch::Started(digest) | Launch::Exited(digest)) => {
                    return Some(Finish::Running(digest));
                }
                Ok(Launch::Unattempted) => {}
                Ok(Launch::Failed | Launch::NotSpawned) if create => {
                    drop(permit);
                    return Some(self.cleanup_create(&w.id, "START_FAILED").await);
                }
                Ok(Launch::NotSpawned) => return Some(Finish::Failed("START_FAILED")),
                Ok(Launch::Failed) => {
                    return Some(
                        self.verify_failed_start(bx.id(), Finish::Failed("START_FAILED"))
                            .await,
                    );
                }
                _ => return None,
            }
        }
        if permit.is_none() {
            permit = Some(
                self.scheduler
                    .starts
                    .acquire()
                    .instrument(
                        tracing::info_span!(target: "cp.operation", "runner.wait_boot_slot"),
                    )
                    .await
                    .ok()?,
            );
        }
        let started = self
            .timed(bx.start(w.epoch))
            .instrument(tracing::info_span!(target: "cp.operation", "runner.boot_box"))
            .await;
        drop(permit);
        if started.is_ok() {
            let digest = match self.timed(bx.launch_info(w.epoch)).await {
                Ok(Launch::Started(d) | Launch::Exited(d)) => d,
                _ => boxlite::ResolvedImage {
                    manifest_digest: String::new(),
                    total_layer_size: 0,
                },
            };
            return Some(Finish::Running(digest));
        }
        if create {
            return Some(self.cleanup_create(&w.id, "START_FAILED").await);
        }
        let launch = self
            .timed(bx.launch_info(w.epoch))
            .await
            .unwrap_or(Launch::Unknown);
        Some(
            self.settle_failed_start(&*bx, launch, Finish::Failed("START_FAILED"))
                .await,
        )
    }
    async fn cleanup_create(&self, id: &str, code: &'static str) -> Finish {
        if matches!(
            self.destroy(id)
                .instrument(tracing::info_span!(target: "cp.operation", "runner.cleanup"))
                .await,
            Finish::Removed
        ) {
            Finish::Failed(code)
        } else {
            Finish::Uncertain(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_virtualization_requires_an_exact_runner_grant() {
        assert!(!allows_nested_virtualization(&[]));
        let mut caps = vec!["kvm".into(), "nested-virtualization-extra".into()];
        assert!(!allows_nested_virtualization(&caps));
        caps.push("nested-virtualization".into());
        assert!(allows_nested_virtualization(&caps));
    }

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
        let reserved = boxlite::BoxIDMint::mint();
        #[cfg(target_arch = "aarch64")]
        let (bx, created) = {
            // The x86 ELF must be rejected by the ARM host. Seed the metadata
            // through Runtime's native ARM configuration for get/remove tests.
            assert!(matches!(
                rt.create(
                    rt.mint_id("native-test"),
                    "native-test".into(),
                    options.clone()
                )
                .await,
                Err(RuntimeError::InvalidInput)
            ));
            let mut arm = native_options(options, &kernel);
            custom_kernel::configure(
                &mut arm,
                KernelOptions::new(&kernel).with_format(KernelFormat::Raw),
            );
            let (bx, created) = rt
                .inventory
                .get_or_create(reserved.clone(), "native-test".into(), arm)
                .await
                .unwrap();
            (Box::new(bx) as Box<dyn Instance>, created)
        };
        #[cfg(target_arch = "x86_64")]
        let (bx, created) = rt
            .create(reserved.to_string(), "native-test".into(), options)
            .await
            .unwrap();
        assert!(created);
        assert!(matches!(bx.info().await.unwrap(), Observation::Configured));
        let id = bx.id();
        assert_eq!(id, reserved.as_str());
        assert!(matches!(bx.launch_info(1).await, Ok(Launch::Unattempted)));
        use boxlite::litebox::RunnerLaunch as Mark;
        let mut info = rt.engine.get_info(&id).await.unwrap().unwrap();
        for marker in [Mark::Started(0), Mark::Failed(0), Mark::Spawning(0)] {
            assert!(matches!(
                launch(info.clone(), Some(marker), 1),
                Launch::Unknown
            ));
        }
        let first = |info| launch(info, Some(Mark::NotSpawned(0)), 1);
        info.pid = Some(12);
        assert!(matches!(first(info.clone()), Launch::Unknown));
        info.pid = None;
        info.started_at = Some(std::time::SystemTime::now().into());
        assert!(matches!(first(info.clone()), Launch::Unknown));
        info.started_at = None;
        info.status = BoxStatus::Stopped;
        assert!(matches!(first(info.clone()), Launch::Unknown));
        info.started_at = Some(std::time::SystemTime::now().into());
        assert!(matches!(launch(info.clone(), None, 2), Launch::Unknown));
        assert!(matches!(
            launch(info.clone(), Some(Mark::Started(1)), 2),
            Launch::Unattempted
        ));
        assert!(matches!(
            launch(info.clone(), Some(Mark::Spawning(2)), 2),
            Launch::Unknown
        ));
        assert!(matches!(
            launch(info.clone(), Some(Mark::Started(2)), 2),
            Launch::Exited(_)
        ));
        info.status = BoxStatus::Running;
        info.pid = Some(12);
        assert!(matches!(
            launch(info.clone(), Some(Mark::Started(1)), 2),
            Launch::Unknown
        ));
        assert!(matches!(
            launch(info.clone(), Some(Mark::Started(2)), 2),
            Launch::Started(_)
        ));
        info.started_at = None;
        assert!(matches!(
            launch(info, Some(Mark::Started(2)), 2),
            Launch::Unknown
        ));
        assert!(rt.inventory.remove_orphan(&reserved).is_err());
        assert!(
            rt.inventory
                .remove_orphan(&boxlite::BoxID::parse(&id[..2]).unwrap())
                .is_err()
        );
        assert_eq!(rt.get("native-test".into(), true).await.unwrap().id(), id);
        assert!(matches!(
            rt.get(id[..2].into(), true).await,
            Err(RuntimeError::Missing)
        ));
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
