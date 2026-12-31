//! Persistent mounts of a box, host directories and managed volumes: admission,
//! then the change.
//!
//! Every operation first requires the `native-vmm` experimental opt-in and an
//! engine that declares run-time mounts, so an unsupported box is refused
//! before anything is opened or registered. A change then runs against the
//! lifecycle it is admitted to: a stopped box only commits a declaration for
//! its next start; a running one records `Preparing` or `Detaching`, delivers
//! through the shim's `VmHandle` and the guest, and commits the
//! confirmation. Queries only read the store, on the blocking pool: no
//! lifecycle lock, no shim or guest exchange. Nothing here starts or restarts
//! the box.

use std::fs::File;
use std::future::Future;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use boxlite_shared::constants::{mount_tags::AGGREGATE, path_is_below, reserved_mount_target};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{BoxImpl, BoxRun};
use crate::db::{BoxStore, Mounts};
use crate::experimental::ExperimentalFeature;
use crate::litebox::mounts::{MountInfo, MountOptions, MountProgress, MountState, target_key};
use crate::lock::OwnedLockGuard;
use crate::portal::interfaces::ContainerInterface;
use crate::runtime::id::BoxID;
use crate::runtime::types::BoxStatus;
use crate::vmm::{MountRegistration, MountRequestId, VmHandle, VmmError, VmmResult};
use crate::volumes::LocalVolumeStore;

/// How long one guest mount or detach may take before its outcome is unknown.
const GUEST_STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// The running VM a change acts on, with the store that tracks its progress.
struct Running {
    store: BoxStore,
    /// The local volumes, for the mounts on record that name one.
    volumes: LocalVolumeStore,
    id: BoxID,
    /// The run every store write must still name.
    run: BoxRun,
    /// Control of the admitted run's shim. It refuses a shim that is not that run.
    vm: VmHandle,
    guest: ContainerInterface,
    container_id: String,
    /// The box's lifecycle lock, held until the change ends: no start or stop
    /// can replace the VM under it. Only its drop matters.
    _lifecycle: OwnedLockGuard,
}

impl Running {
    /// Run `change` inside one write transaction. The write is refused unless
    /// the box still runs the admitted run.
    fn update<T>(&self, change: impl FnOnce(&mut Mounts) -> BoxliteResult<T>) -> BoxliteResult<T> {
        let run = self.run;
        self.store.update_mounts(self.id.as_str(), |mounts| {
            mounts.ensure_run(run.pid, run.started_at)?;
            change(mounts)
        })
    }

    /// One exchange with the shim of the admitted run.
    async fn control<T>(
        &self,
        step: &'static str,
        request: impl Future<Output = VmmResult<T>>,
    ) -> BoxliteResult<T> {
        request.await.map_err(|error| shim_error(step, error))
    }

    /// Retire the export at the shim. One that is already gone stays gone.
    async fn retire(&self, export: &str) -> BoxliteResult<()> {
        self.control("retire the export", self.vm.remove_mount(export))
            .await
    }

    /// Have the guest bind the export at `target`. A refusal, see [`refusal`],
    /// means the guest refused before touching the container.
    async fn mount(&mut self, export: &str, target: &str, read_only: bool) -> BoxliteResult<()> {
        guest_step(
            "mount",
            target,
            self.guest
                .mount_aggregate(&self.container_id, export, AGGREGATE, target, read_only),
        )
        .await
    }

    /// Have the guest lazily detach the mount identity `export`.
    async fn detach(&mut self, export: &str, target: &str) -> BoxliteResult<()> {
        guest_step(
            "detach",
            target,
            self.guest.detach(&self.container_id, target, export),
        )
        .await
    }

    /// The export the shim registered for `request_id`, if any.
    async fn registered_export(&self, request_id: MountRequestId) -> BoxliteResult<Option<String>> {
        let record = self
            .control(
                "find the registration",
                self.vm.find_registered_mount(request_id),
            )
            .await?;
        Ok(record.map(|record| record.export))
    }

    /// Drop the reservation of a request that left nothing behind. A later
    /// request's entry at the target stays.
    fn release(&self, target: &str, request_id: MountRequestId) -> BoxliteResult<()> {
        self.update(|mounts| {
            if owned(mounts, target, request_id).is_some() {
                mounts.progress.remove(target);
            }
            Ok(())
        })
    }

    /// Commit the end of a removal: drop the declaration together with this
    /// request's entry. A later request's entry at the target stays.
    fn end(&self, target: &str, request_id: MountRequestId) -> BoxliteResult<()> {
        self.update(|mounts| {
            if owned(mounts, target, request_id).is_some() {
                mounts.forget(target);
                mounts.progress.remove(target);
            }
            Ok(())
        })
    }

    /// Report a refusal to detach this request's mount. The guest touched
    /// nothing, so its entry returns to `found`, the state the removal found.
    /// An outcome the guest did not report leaves the entry `Detaching` for a
    /// retry.
    fn refused(
        &self,
        target: &str,
        request_id: MountRequestId,
        found: MountState,
        error: BoxliteError,
    ) -> BoxliteError {
        if !refusal(&error) {
            return error;
        }
        let restored = self.update(|mounts| {
            if let Some(entry) = owned(mounts, target, request_id) {
                entry.state = found;
            }
            Ok(())
        });
        match restored {
            Err(stopped @ BoxliteError::Stopped(_)) => stopped,
            _ => error,
        }
    }

    /// End a failed change that left nothing behind: release its reservation
    /// and report why it failed.
    fn settle(self, target: &str, request_id: MountRequestId, error: BoxliteError) -> BoxliteError {
        match self.release(target, request_id) {
            Ok(()) => error,
            Err(release) => unconverged(error, release),
        }
    }

    /// Undo a failed add: bring its export to "no mount, no export", then
    /// release the entry. The entry leaves the store only once the cleanup is
    /// confirmed; otherwise it stays listed for a remove, and the original
    /// error is kept.
    async fn undo(
        mut self,
        target: &str,
        request_id: MountRequestId,
        export: &str,
        error: BoxliteError,
        detach: bool,
    ) -> BoxliteError {
        let cleanup = async {
            if detach {
                self.detach(export, target).await?;
            }
            self.retire(export).await
        }
        .await;
        match cleanup {
            Ok(()) => self.settle(target, request_id, error),
            Err(cleanup) => unconverged(error, cleanup),
        }
    }
}

/// One guest step under its deadline. An outcome the guest does not report in
/// time is unknown, the guest may have acted, so it is no refusal.
async fn guest_step<T>(
    step: &'static str,
    target: &str,
    call: impl Future<Output = BoxliteResult<T>>,
) -> BoxliteResult<T> {
    tokio::time::timeout(GUEST_STEP_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| {
            Err(BoxliteError::Rpc(format!(
                "guest {step} of {target} did not finish within {GUEST_STEP_TIMEOUT:?}"
            )))
        })
}

/// The entry of `request_id` at `target`. Another request's entry, or none,
/// is not this request's to change.
fn owned<'a>(
    mounts: &'a mut Mounts,
    target: &str,
    request_id: MountRequestId,
) -> Option<&'a mut MountProgress> {
    mounts
        .progress
        .get_mut(target)
        .filter(|entry| entry.request_id == request_id)
}

/// A request as the shim, the guest and the store take it: the directory to
/// open, and the target as every plane records it.
#[derive(Clone)]
struct CheckedRequest {
    /// The host directory as given, or the opened directory path of
    /// `managed_volume` (including `sub_path`) once `open` resolved it.
    source: String,
    target: String,
    read_only: bool,
    /// The volume to deliver instead of `source`: its id or name as given,
    /// and its id once `open` resolved it.
    managed_volume: Option<String>,
    /// Optional relative subdirectory inside `managed_volume`.
    sub_path: Option<String>,
}

impl CheckedRequest {
    /// The request to keep as a declaration and as progress. A volume is
    /// kept by its id: every delivery resolves its payload again.
    fn request(&self) -> MountOptions {
        MountOptions {
            source: if self.managed_volume.is_some() {
                PathBuf::new()
            } else {
                PathBuf::from(&self.source)
            },
            target: PathBuf::from(&self.target),
            read_only: self.read_only,
            managed_volume: self.managed_volume.clone(),
            sub_path: self.sub_path.clone(),
        }
    }

    /// The request as callers see it in `state`.
    fn info(&self, state: MountState) -> MountInfo {
        self.request().info(state)
    }

    /// What messages call the directory: the host path, or the volume's id
    /// once resolved. The store's layout stays out of them.
    fn name(&self) -> String {
        match &self.managed_volume {
            Some(volume) => format!("volume {volume}"),
            None => format!("source {}", self.source),
        }
    }

    /// Resolve the volume, then open the directory to deliver and report
    /// the canonical root used for overlap checks (volume payload root for
    /// managed volumes, or opened directory for host binds).
    fn open(&self, volumes: &LocalVolumeStore) -> BoxliteResult<(Self, File, PathBuf)> {
        let mut request = self.clone();
        if let Some(volume) = &request.managed_volume {
            let (id, directory, payload_dir) =
                volumes.open_mount(volume, request.sub_path.as_deref())?;
            request.managed_volume = Some(id);
            let opened_path =
                std::fs::canonicalize(format!("/proc/self/fd/{}", directory.as_raw_fd())).map_err(
                    |error| BoxliteError::Storage(format!("resolve {}: {error}", request.name())),
                )?;
            request.source = opened_path.to_string_lossy().into_owned();
            let payload_root = payload_dir.canonicalize().unwrap_or(payload_dir);
            return Ok((request, directory, payload_root));
        }
        if let Some(sub_path) = request.sub_path.as_deref() {
            let directory = crate::volumes::open_sub_path_with_create(
                Path::new(&request.source),
                sub_path,
                !request.read_only,
            )?;
            let root = std::fs::canonicalize(format!("/proc/self/fd/{}", directory.as_raw_fd()))
                .map_err(|error| {
                    BoxliteError::Storage(format!("resolve {}: {error}", request.name()))
                })?;
            return Ok((request, directory, root));
        }
        let (directory, root) = open_source(Path::new(&request.source), &request.name())?;
        Ok((request, directory, root))
    }
}

/// Validate a request. Invalid input stops here, before any descriptor, record
/// or declaration exists.
fn checked_request(request: &MountOptions) -> BoxliteResult<CheckedRequest> {
    let (source, managed_volume) = match (
        request.managed_volume.as_deref(),
        request.source.as_os_str().is_empty(),
    ) {
        (Some(_), false) => {
            return Err(BoxliteError::InvalidArgument(
                "a mount takes a host directory or a managed volume, not both".into(),
            ));
        }
        (None, true) => {
            return Err(BoxliteError::InvalidArgument(
                "a mount takes a host directory or a managed volume".into(),
            ));
        }
        (Some(volume), true) => (String::new(), Some(volume.to_owned())),
        (None, false) => {
            if !request.source.is_absolute() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "source must be an absolute host path: {:?}",
                    request.source
                )));
            }
            let source = request.source.to_str().ok_or_else(|| {
                BoxliteError::InvalidArgument(format!(
                    "source must be valid UTF-8: {:?}",
                    request.source
                ))
            })?;
            (source.to_owned(), None)
        }
    };
    let sub_path = match request.sub_path.as_deref() {
        Some(sub_path) => {
            crate::volumes::validate_sub_path_syntax(sub_path)?;
            Some(sub_path.to_owned())
        }
        None => None,
    };
    let target = target_key(&request.target)?;
    // The runtime mounts its own filesystems before any user mount applies,
    // so a directory there, above or below one would hide it.
    if let Some(root) = reserved_mount_target(&target) {
        return Err(BoxliteError::InvalidArgument(format!(
            "mount target {target} is reserved for the container's own mount at {root}"
        )));
    }
    Ok(CheckedRequest {
        source,
        target,
        read_only: request.read_only,
        managed_volume,
        sub_path,
    })
}

/// Open a directory without following a symbolic link in its final component,
/// and report where it really is. `name` is what errors call it.
fn open_source(source: &Path, name: &str) -> BoxliteResult<(File, PathBuf)> {
    // A trailing slash or dot makes Linux follow the preceding component even
    // with O_NOFOLLOW. Strip that spelling while preserving `..` resolution.
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(source.components().as_path())
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ENOENT) => BoxliteError::NotFound(format!("{name} does not exist")),
            Some(libc::ENOTDIR | libc::ELOOP) => {
                BoxliteError::InvalidArgument(format!("{name} is not a directory"))
            }
            _ => BoxliteError::Storage(format!("open {name}: {error}")),
        })?;
    // The descriptor names the directory the kernel opened, whichever way the
    // path spells it.
    let root = std::fs::canonicalize(format!("/proc/self/fd/{}", directory.as_raw_fd()))
        .map_err(|error| BoxliteError::Storage(format!("resolve {name}: {error}")))?;
    Ok((directory, root))
}

/// Refuse a target that already has a mount on any plane, one with a mount
/// below it, or one below a file the box was created with: a directory applied
/// last would cover that mount, and a file's mount leaves no path to mount at.
fn require_free(mounts: &Mounts, target: &str) -> BoxliteResult<()> {
    if mounts.occupied(target) {
        return Err(BoxliteError::InvalidState(format!(
            "a mount already exists at {target}"
        )));
    }
    if let Some(below) = mounts.below(target) {
        return Err(BoxliteError::InvalidState(format!(
            "a mount at {below} sits below {target} and would be covered"
        )));
    }
    if let Some(file) = mounts.files.iter().find(|file| path_is_below(target, file)) {
        return Err(BoxliteError::InvalidState(format!(
            "a file the box was created with is mounted at {file}; no directory can sit below it"
        )));
    }
    Ok(())
}

/// A target that has no mount to remove.
fn missing(target: &str) -> BoxliteError {
    BoxliteError::NotFound(format!("no mount at {target}"))
}

/// Whether the guest refused a step before it touched the container. The guest
/// reports each such refusal with its own code; anything else, a deadline
/// included, leaves the outcome unknown.
fn refusal(error: &BoxliteError) -> bool {
    matches!(
        error,
        BoxliteError::InvalidState(_)
            | BoxliteError::InvalidArgument(_)
            | BoxliteError::Unsupported(_)
    )
}

/// A failed shim exchange. Refusals keep their category; everything else is a
/// transport failure, whose outcome may be unknown.
fn shim_error(step: &str, error: VmmError) -> BoxliteError {
    match error {
        VmmError::Io(error) => {
            let message = format!("{step}: {error}");
            match error.raw_os_error() {
                Some(libc::EBUSY) => BoxliteError::InvalidState(message),
                Some(libc::EINVAL) => BoxliteError::InvalidArgument(message),
                Some(libc::ENOSPC) => BoxliteError::ResourceExhausted(message),
                _ => BoxliteError::Storage(message),
            }
        }
        // No shim listens at the control socket.
        VmmError::Unavailable(error) => BoxliteError::Storage(format!("{step}: {error}")),
        VmmError::Unsupported(reason) => BoxliteError::Unsupported(format!("{step}: {reason}")),
        VmmError::PauseCancelled(message) => BoxliteError::Storage(format!("{step}: {message}")),
        VmmError::Runtime(BoxliteError::InvalidArgument(message)) => {
            BoxliteError::InvalidArgument(format!("{step}: {message}"))
        }
        // The admitted run's shim is gone. Nothing reached the one that took its place.
        VmmError::Runtime(BoxliteError::InvalidState(message)) => {
            BoxliteError::Stopped(format!("{step}: {message}"))
        }
        VmmError::Runtime(BoxliteError::Engine(message)) => {
            BoxliteError::Storage(format!("{step}: {message}"))
        }
        VmmError::Runtime(error) => error,
        VmmError::Worker(error) => BoxliteError::Internal(format!("{step} task: {error}")),
    }
}

/// The change's own error, plus what an unfinished cleanup leaves behind.
fn unconverged(error: BoxliteError, cleanup: BoxliteError) -> BoxliteError {
    match cleanup {
        stopped @ BoxliteError::Stopped(_) => stopped,
        cleanup => BoxliteError::InvalidState(format!(
            "{error}; removal is unconfirmed ({cleanup}), the record stays listed: retry remove"
        )),
    }
}

/// Run `work` against the store of box `id` on the blocking pool: the store
/// reads and writes SQLite, and its declarations name host paths.
async fn on_mount_store<T: Send + 'static>(
    store: &BoxStore,
    id: &str,
    work: impl FnOnce(&BoxStore, &str) -> BoxliteResult<T> + Send + 'static,
) -> BoxliteResult<T> {
    let (store, id) = (store.clone(), id.to_owned());
    tokio::task::spawn_blocking(move || work(&store, &id))
        .await
        .map_err(|error| BoxliteError::Internal(format!("mount store task: {error}")))?
}

/// Refuse a source that is, holds or lies inside the directory of another
/// mount on record, a volume on record counted at its payload directory. The
/// next start delivers every declaration as its own share, and refuses two
/// shares whose roots overlap. The record at `target` itself is left to the
/// target's own check.
fn require_disjoint_source(
    volumes: &LocalVolumeStore,
    mounts: &Mounts,
    request: &CheckedRequest,
    root: &Path,
) -> BoxliteResult<()> {
    let on_record = mounts.declarations.iter().chain(
        mounts
            .progress
            .iter()
            .map(|(other, entry)| (other, &entry.request)),
    );
    for (other, on_record) in on_record {
        if other == &request.target {
            continue;
        }
        if request.managed_volume.is_some() && on_record.managed_volume == request.managed_volume {
            return Err(BoxliteError::InvalidState(format!(
                "{} is already mounted at {other}; a start could not deliver both",
                request.name()
            )));
        }
        let local;
        let resolved = if let Some(volume) = on_record.managed_volume.as_deref() {
            let payload = volumes.payload_dir(volume);
            local = payload.canonicalize().unwrap_or(payload);
            &local
        } else if mounts.is_cloud_target(other) {
            // The guest selects the subdirectory. Compare the whole export root
            // lexically so a stalled backend cannot hold the lifecycle lock.
            &on_record.source
        } else {
            let subdir = on_record
                .sub_path
                .as_ref()
                .map(|sub| on_record.source.join(sub));
            let candidate = subdir.as_ref().unwrap_or(&on_record.source);
            // A host directory that cannot be resolved is named by the next start.
            let Ok(path) = candidate.canonicalize() else {
                continue;
            };
            local = path;
            &local
        };
        if resolved.starts_with(root) || root.starts_with(resolved) {
            return Err(BoxliteError::InvalidState(format!(
                "{} overlaps the directory mounted at {other}; a start could not deliver both",
                request.name()
            )));
        }
    }
    Ok(())
}

impl BoxImpl {
    /// Admission shared by every mount operation: the `native-vmm`
    /// experimental opt-in and an engine that mounts at run time. Neither
    /// starts the box.
    fn require_runtime_mounts(&self) -> BoxliteResult<()> {
        self.runtime
            .experimental_features
            .require(ExperimentalFeature::NativeVmm)?;
        if !VmHandle::engine_capabilities(self.config.engine_kind).hot_mounts {
            return Err(BoxliteError::Unsupported(format!(
                "runtime directory mounts need the native VMM; box {} runs {:?}",
                self.id(),
                self.config.engine_kind
            )));
        }
        Ok(())
    }

    /// Aggregate delivery needs a mount namespace the workload cannot modify.
    /// A stopped change follows the same admission: a declaration saved for a
    /// box that cannot deliver it could never take effect.
    fn require_aggregate_mounts(&self) -> BoxliteResult<()> {
        if self.config.options.advanced.permits_aggregate_mounts() {
            Ok(())
        } else {
            Err(BoxliteError::Unsupported(format!(
                "runtime directory mounts need a container without CAP_SYS_ADMIN; box {} keeps \
                 its configured capabilities",
                self.id()
            )))
        }
    }

    /// Deliver a host directory or a managed volume into the container, or
    /// save it for the next start of a stopped box.
    pub(crate) async fn mount_add(&self, options: MountOptions) -> BoxliteResult<MountInfo> {
        self.require_runtime_mounts()?;
        self.require_aggregate_mounts()?;
        let request = checked_request(&options)?;
        // The host filesystem may sit on slow storage.
        let volumes = self.runtime.local_volume_store.clone();
        let (request, directory, root) =
            tokio::task::spawn_blocking(move || request.open(&volumes))
                .await
                .map_err(|error| BoxliteError::Internal(format!("open source task: {error}")))??;
        self.mount_change(
            |lifecycle| self.add_while_stopped(lifecycle, &request, &root),
            |run| {
                Self::add_while_running(
                    run,
                    request.clone(),
                    directory,
                    root.clone(),
                    !self.config.options.mounts.is_empty(),
                )
            },
        )
        .await
    }

    /// Remove the mount at `target`: a running box detaches it first, a
    /// stopped one only drops the declaration.
    pub(crate) async fn mount_remove(&self, target: &Path) -> BoxliteResult<()> {
        self.require_runtime_mounts()?;
        self.require_aggregate_mounts()?;
        let target = target_key(target)?;
        self.mount_change(
            |lifecycle| self.remove_while_stopped(lifecycle, &target),
            |run| Self::remove_while_running(run, target.clone()),
        )
        .await
    }

    /// Effective declarations and the current run's committed progress, from
    /// the store.
    pub(crate) async fn mount_list(&self) -> BoxliteResult<Vec<MountInfo>> {
        self.require_runtime_mounts()?;
        Ok(self.mounts().await?.visible())
    }

    /// The entry at `target`, or `None` when nothing is declared or in
    /// progress there.
    pub(crate) async fn mount_get(&self, target: &Path) -> BoxliteResult<Option<MountInfo>> {
        self.require_runtime_mounts()?;
        let target = target_key(target)?;
        Ok(self.mounts().await?.lookup(&target))
    }

    /// The declarations and progress from the store.
    async fn mounts(&self) -> BoxliteResult<Mounts> {
        on_mount_store(
            self.runtime.box_manager.store(),
            self.id().as_str(),
            |store, id| store.mounts(id),
        )
        .await
    }

    /// Run a change under the box's lifecycle lock, from the admission to the
    /// end: a stopped box commits under it, so a start cannot pass a write in
    /// flight, and a running one keeps its VM for the whole change.
    async fn mount_change<T, S, F, R>(
        &self,
        stopped: S,
        running: impl FnOnce(Running) -> R,
    ) -> BoxliteResult<T>
    where
        S: FnOnce(OwnedLockGuard) -> F,
        F: Future<Output = BoxliteResult<T>>,
        R: Future<Output = BoxliteResult<T>> + Send + 'static,
        T: Send + 'static,
    {
        let lock_id = self.state.read().lock_id.ok_or_else(|| {
            BoxliteError::Internal(format!("box {} is missing lock_id", self.id()))
        })?;
        let lifecycle =
            OwnedLockGuard::new_async(self.runtime.lock_manager.retrieve(lock_id)?).await;
        let current = self.refresh_state()?;
        match current.status {
            BoxStatus::Paused => Err(BoxliteError::InvalidState(format!(
                "Box {} is paused; its mounts stay in place until it resumes or stops",
                self.id()
            ))),
            BoxStatus::Running => {
                let Some(pid) = current.pid else {
                    return Err(BoxliteError::Internal(format!(
                        "box {} is running without a pid",
                        self.id()
                    )));
                };
                let run = self
                    .running(
                        lifecycle,
                        BoxRun {
                            pid,
                            started_at: current.started_at,
                        },
                    )
                    .await?;
                self.owned_mount(running(run)).await
            }
            BoxStatus::Configured | BoxStatus::Stopped | BoxStatus::Failed => {
                stopped(lifecycle).await
            }
            status => Err(BoxliteError::InvalidState(format!(
                "Cannot change mounts of box {} while it is {status}",
                self.id()
            ))),
        }
    }

    /// The running VM of a change. The caller holds the box's lifecycle lock
    /// until the change ends, so no start or stop can replace the VM under it.
    async fn running(&self, lifecycle: OwnedLockGuard, run: BoxRun) -> BoxliteResult<Running> {
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "Mount cancelled during shutdown".into(),
            ));
        }
        // The guest mounts into the namespace of the container's init, so the
        // container runs first. The caller holds the lifecycle lock, so an
        // adopted VM is initialized under it.
        let live = self.existing_live_state_locked().await?;
        self.ensure_container_started(live).await?;
        let guest = live.guest_session.container().await?;
        Ok(Running {
            volumes: self.runtime.local_volume_store.clone(),
            store: self.runtime.box_manager.store().clone(),
            id: self.id().clone(),
            run,
            vm: live.vm.clone(),
            _lifecycle: lifecycle,
            guest,
            container_id: self.container_id().to_owned(),
        })
    }

    /// Save the declaration for the next start. The source only has to be a
    /// directory now: every delivery opens it again.
    async fn add_while_stopped(
        &self,
        lifecycle: OwnedLockGuard,
        request: &CheckedRequest,
        root: &Path,
    ) -> BoxliteResult<MountInfo> {
        let (request, root) = (request.clone(), root.to_owned());
        let (stored, info) = (request.request(), request.info(MountState::Configured));
        let typed_creation = !self.config.options.mounts.is_empty();
        // The overlap check reads the store before the transaction: two stopped
        // adds that pass it together are named by the next start.
        let volumes = self.runtime.local_volume_store.clone();
        on_mount_store(
            self.runtime.box_manager.store(),
            self.id().as_str(),
            move |store, id| {
                // Hold the box lifecycle lock until the registry + SQLite
                // transaction finishes, even if the awaiting future is cancelled.
                let _lifecycle = lifecycle;
                volumes.with_mount_reference(request.managed_volume.as_deref(), || {
                    require_disjoint_source(&volumes, &store.mounts(id)?, &request, &root)?;
                    store.update_mounts(id, |mounts| {
                        require_free(mounts, &request.target)?;
                        mounts.check_add(typed_creation, &stored)?;
                        mounts.declare(stored);
                        Ok(())
                    })
                })
            },
        )
        .await?;
        Ok(info)
    }

    /// Drop the declaration at `target`. The host source plays no part, so a
    /// declaration whose source is gone still goes.
    async fn remove_while_stopped(
        &self,
        lifecycle: OwnedLockGuard,
        target: &str,
    ) -> BoxliteResult<()> {
        let target = target.to_owned();
        on_mount_store(
            self.runtime.box_manager.store(),
            self.id().as_str(),
            move |store, id| {
                // Hold the box lifecycle lock until the SQLite transaction
                // finishes, even if the awaiting future is cancelled.
                let _lifecycle = lifecycle;
                store.update_mounts(id, |mounts| {
                    if !mounts.declarations.contains_key(&target) {
                        return Err(missing(&target));
                    }
                    mounts.forget(&target);
                    Ok(())
                })
            },
        )
        .await
    }

    /// Keep a running change running after its caller gives up: a cancelled
    /// add could leave the guest holding a mount the store does not know
    /// about. The box's own shutdown still ends it.
    async fn owned_mount<T: Send + 'static>(
        &self,
        operation: impl Future<Output = BoxliteResult<T>> + Send + 'static,
    ) -> BoxliteResult<T> {
        let shutdown = self.shutdown_token.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => Err(BoxliteError::Stopped(
                    "the box stopped during a mount operation".into(),
                )),
                result = operation => result,
            }
        });
        task.await.unwrap_or_else(|error| {
            Err(BoxliteError::Internal(format!(
                "mount operation failed: {error}"
            )))
        })
    }

    /// Deliver `directory` at the request's target in the admitted run.
    /// Succeeds only once the guest confirmed the mount and the declaration
    /// with its `Mounted` progress are committed.
    async fn add_while_running(
        mut run: Running,
        request: CheckedRequest,
        directory: File,
        root: PathBuf,
        typed_creation: bool,
    ) -> BoxliteResult<MountInfo> {
        let target = request.target.clone();
        let stored = request.request();
        let request_id: MountRequestId = uuid::Uuid::new_v4().into_bytes();
        let (volumes, checked, admitted) = (run.volumes.clone(), request.clone(), run.run);
        // Reserve the target under the registry lock. Its progress retains the
        // volume after the lock is released, including an unknown delivery outcome.
        on_mount_store(&run.store, run.id.as_str(), move |store, id| {
            volumes.with_mount_reference(checked.managed_volume.as_deref(), || {
                require_disjoint_source(&volumes, &store.mounts(id)?, &checked, &root)?;
                store.update_mounts(id, |mounts| {
                    mounts.ensure_run(admitted.pid, admitted.started_at)?;
                    require_free(mounts, &checked.target)?;
                    let pending = checked.request();
                    mounts.check_add(typed_creation, &pending)?;
                    mounts.progress.insert(
                        checked.target.clone(),
                        MountProgress {
                            request: pending,
                            state: MountState::Preparing,
                            request_id,
                            export: None,
                            delivered_at_start: false,
                        },
                    );
                    Ok(())
                })
            })
        })
        .await?;
        let registration = MountRegistration {
            source: request.source.clone(),
            target: target.clone(),
            read_only: request.read_only,
            request_id,
        };
        let registered = run
            .control(
                "register the directory",
                run.vm.register_mount(registration, directory),
            )
            .await;
        let export = match registered {
            Ok(record) => record.export,
            // A transport failure can hide either a registration or a refusal.
            // Only this request's ID finds a registration whose reply was lost.
            Err(error @ (BoxliteError::Storage(_) | BoxliteError::Internal(_))) => {
                match run.registered_export(request_id).await {
                    Ok(Some(export)) => export,
                    // Nothing was registered, so nothing is mounted.
                    Ok(None) => return Err(run.settle(&target, request_id, error)),
                    Err(stopped @ BoxliteError::Stopped(_)) => return Err(stopped),
                    // The shim cannot say: the entry stays listed for a remove.
                    Err(_) => return Err(error),
                }
            }
            // The run ended; the entry ends with it.
            Err(error @ BoxliteError::Stopped(_)) => return Err(error),
            // Refused, so nothing was registered: an invalid source or target,
            // a repeated request, or a full record list.
            Err(error) => return Err(run.settle(&target, request_id, error)),
        };

        if let Err(error) = run.mount(&export, &target, request.read_only).await {
            // A refusal means the guest refused before touching the container,
            // so nothing needs detaching. Any other outcome is unknown: the
            // guest may have mounted without reporting it.
            let detach = !refusal(&error);
            return Err(run.undo(&target, request_id, &export, error, detach).await);
        }
        let committed = run.update(|mounts| {
            // Another request's entry, a removed one, or one a removal is
            // detaching means the mount is no longer the add's.
            let entry = owned(mounts, &target, request_id)
                .filter(|entry| entry.state == MountState::Preparing)
                .ok_or_else(|| {
                    BoxliteError::InvalidState(format!(
                        "the mount at {target} was removed while being added"
                    ))
                })?;
            entry.state = MountState::Mounted;
            entry.export = Some(export.clone());
            mounts.declare(stored);
            Ok(())
        });
        match committed {
            Ok(()) => Ok(request.info(MountState::Mounted)),
            // The guest holds a mount that is not on record. Only undoing it
            // keeps the store truthful.
            Err(stopped @ BoxliteError::Stopped(_)) => Err(stopped),
            Err(error) => Err(run.undo(&target, request_id, &export, error, true).await),
        }
    }

    /// Remove this run's mount at `target`: detach its identity in the guest,
    /// retire its export, then commit the removal of the declaration.
    async fn remove_while_running(mut run: Running, target: String) -> BoxliteResult<()> {
        // Refuse what could not be detached, then publish `Detaching`, both
        // before anything changes in the guest.
        let (request_id, named, delivered, found) = run.update(|mounts| {
            // A mount below the target would leave the container with it.
            if let Some(below) = mounts.below(&target) {
                return Err(BoxliteError::InvalidState(format!(
                    "remove the mount at {below} first; one the box was created with needs a stop"
                )));
            }
            let entry = mounts.progress.get_mut(&target).ok_or_else(|| {
                if mounts.declarations.contains_key(&target) {
                    BoxliteError::InvalidState(format!(
                        "the mount at {target} has no committed identity in this VM run; stop the box before removing its declaration"
                    ))
                } else {
                    missing(&target)
                }
            })?;
            let delivered = entry.delivered_at_start;
            let found = entry.state;
            entry.state = MountState::Detaching;
            Ok((entry.request_id, entry.export.clone(), delivered, found))
        })?;
        let (key, exported) = match named {
            Some(export) => (export, true),
            None if delivered => (uuid::Uuid::from_bytes(request_id).to_string(), false),
            // An add whose export was never committed: its registration names it.
            None => match run.registered_export(request_id).await? {
                Some(export) => (export, true),
                // Nothing was registered, so nothing is mounted.
                None => return run.end(&target, request_id),
            },
        };
        if let Err(error) = run.detach(&key, &target).await {
            return Err(run.refused(&target, request_id, found, error));
        }
        if exported {
            run.retire(&key).await?;
        }
        run.end(&target, request_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::litebox::box_impl::ChildGuard;
    use crate::litebox::mounts::tests::Fixture;
    use crate::litebox::state::{BoxState, BoxStatus};
    use crate::vmm::VmmKind;
    use std::io;
    use tonic::transport::Endpoint;

    const WORK: &str = "/work";

    async fn running(fx: &Fixture, state: &BoxState) -> (Running, ChildGuard) {
        let layout = fx.handle().layout.clone();
        layout.prepare().unwrap();
        let (child, vm) = crate::vmm::controller::stand_in_shim(&layout, &fx.id, VmmKind::Native);
        let guest =
            ContainerInterface::new(Endpoint::from_static("http://127.0.0.1:1").connect_lazy());
        let run = Running {
            store: fx.runtime.box_manager.store().clone(),
            volumes: fx.runtime.local_volume_store.clone(),
            id: fx.id.clone(),
            run: BoxRun {
                pid: state.pid.expect("the fixture gives a running box a pid"),
                started_at: state.started_at,
            },
            vm,
            guest,
            container_id: fx.config.container.id.to_string(),
            _lifecycle: OwnedLockGuard::new_async(
                fx.runtime
                    .lock_manager
                    .retrieve(state.lock_id.unwrap())
                    .unwrap(),
            )
            .await,
        };
        (run, ChildGuard(child))
    }

    #[tokio::test]
    async fn incompatible_sub_path_is_refused_before_running_mount_registration() {
        let data = tempfile::tempdir_in("/tmp").unwrap();
        let fx = Fixture::with_mounts(
            BoxStatus::Running,
            vec![crate::runtime::options::MountSpec::bind_mount(
                data.path().to_str().unwrap(),
                "/data",
            )],
        );
        let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
        let (run, _shim) = running(&fx, &state).await;
        let (request, directory, root) = checked_request(&MountOptions {
            sub_path: Some("team".into()),
            ..fx.request()
        })
        .unwrap()
        .open(&run.volumes)
        .unwrap();
        let result = BoxImpl::add_while_running(run, request, directory, root, true).await;
        assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
        assert_eq!(fx.handle().mount_get(Path::new(WORK)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_refused_removal_leaves_the_entry_as_it_found_it() {
        let fx = Fixture::new(BoxStatus::Running);
        let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
        let store = fx.runtime.box_manager.store().clone();
        // An add interrupted before its commit, then a committed mount.
        for (found, left) in [
            (MountState::Preparing, MountState::Preparing),
            (MountState::Mounted, MountState::Mounted),
        ] {
            let request_id: MountRequestId = [7; 16];
            store
                .update_mounts(fx.id.as_str(), |mounts| {
                    mounts.progress.insert(
                        WORK.into(),
                        MountProgress {
                            request: fx.request(),
                            state: found,
                            request_id,
                            export: None,
                            delivered_at_start: false,
                        },
                    );
                    Ok(())
                })
                .unwrap();
            let (run, _shim) = running(&fx, &state).await;
            let refused = run.refused(
                WORK,
                request_id,
                found,
                BoxliteError::InvalidState("detach descendant mounts first".into()),
            );
            drop(run);

            assert!(
                matches!(refused, BoxliteError::InvalidState(_)),
                "the caller still reports the refusal: {refused}"
            );
            assert_eq!(
                store.mounts(fx.id.as_str()).unwrap().progress[WORK].state,
                left,
                "an entry the removal found {found:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_volume_deleted_after_open_cannot_be_declared() {
        for status in [BoxStatus::Configured, BoxStatus::Stopped] {
            let fx = Fixture::new(status);
            let volumes = &fx.runtime.local_volume_store;
            let volume = volumes.create(Some("data")).unwrap();
            let options = MountOptions {
                source: PathBuf::new(),
                managed_volume: Some(volume.id.clone()),
                ..fx.request()
            };
            let (request, _directory, root) = checked_request(&options)
                .unwrap()
                .open(&fx.runtime.local_volume_store)
                .unwrap();

            // Pause the add after opening its source, and let removal finish first.
            volumes.remove(&volume.id, false).unwrap();
            let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
            let lifecycle = OwnedLockGuard::new_async(
                fx.runtime
                    .lock_manager
                    .retrieve(state.lock_id.unwrap())
                    .unwrap(),
            )
            .await;
            let result = fx
                .handle()
                .add_while_stopped(lifecycle, &request, &root)
                .await;
            assert!(
                matches!(result, Err(BoxliteError::NotFound(_))),
                "a deleted volume must not become a saved mount: {result:?}"
            );
            assert!(fx.handle().mount_list().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_volume_in_flight_is_protected_only_for_its_vm_run() {
        for progress in [MountState::Preparing, MountState::Detaching] {
            for finish in ["cleanup", "stop", "next-pid", "next-start"] {
                let fx = Fixture::new(BoxStatus::Running);
                let volumes = &fx.runtime.local_volume_store;
                let volume = volumes.create(Some("data")).unwrap();
                let mut state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
                let (run, _shim) = running(&fx, &state).await;
                let request_id = [9; 16];
                run.update(|mounts| {
                    mounts.progress.insert(
                        WORK.into(),
                        MountProgress {
                            request: MountOptions {
                                source: PathBuf::new(),
                                managed_volume: Some(volume.id.clone()),
                                ..fx.request()
                            },
                            state: progress,
                            request_id,
                            export: None,
                            delivered_at_start: false,
                        },
                    );
                    Ok(())
                })
                .unwrap();

                let result = volumes.remove(&volume.id, false);
                assert!(
                    matches!(&result, Err(BoxliteError::InvalidState(message)) if message.contains(fx.id.as_str())),
                    "{progress:?} must retain its volume until {finish}: {result:?}"
                );
                assert_eq!(volumes.get(&volume.id).unwrap().id, volume.id);

                match finish {
                    "cleanup" => run.release(WORK, request_id).unwrap(),
                    "stop" => {
                        state.status = BoxStatus::Stopped;
                        state.set_pid(None);
                    }
                    "next-pid" => state.set_pid(Some(4243)),
                    "next-start" => state.started_at = Some(chrono::Utc::now()),
                    _ => unreachable!(),
                }
                if finish != "cleanup" {
                    run.store.update_state(fx.id.as_str(), &state).unwrap();
                }
                volumes.remove(&volume.id, false).unwrap();
                assert!(matches!(
                    volumes.get(&volume.id),
                    Err(BoxliteError::NotFound(_))
                ));
            }
        }
    }

    #[tokio::test]
    async fn a_volume_reference_commit_excludes_removal() {
        let fx = Fixture::new(BoxStatus::Stopped);
        let volumes = &fx.runtime.local_volume_store;
        let volume = volumes.create(Some("data")).unwrap();
        let options = MountOptions {
            source: PathBuf::new(),
            managed_volume: Some(volume.id.clone()),
            ..fx.request()
        };
        let payload = volumes.payload_dir(&volume.id);
        let registry = payload
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(".registry.lock");
        let probe = File::options()
            .read(true)
            .write(true)
            .open(registry)
            .unwrap();
        volumes
            .with_mount_reference(Some(&volume.id), || {
                // Probe the same exclusive lock removal needs, without scheduler timing.
                let locked = unsafe {
                    libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
                };
                let error = io::Error::last_os_error();
                assert!(
                    locked == -1 && error.kind() == io::ErrorKind::WouldBlock,
                    "deletion could acquire the registry before the reference commit: {locked}, {error}"
                );
                fx.runtime.box_manager.store().update_mounts(fx.id.as_str(), |mounts| {
                    mounts.declare(options);
                    Ok(())
                })
            })
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "the reference commit must release the registry lock"
        );
        drop(probe);
        assert!(matches!(
            volumes.remove(&volume.id, false),
            Err(BoxliteError::InvalidState(_))
        ));
        assert_eq!(volumes.get(&volume.id).unwrap().id, volume.id);
    }

    #[test]
    fn mount_errors_preserve_refusal_and_transport_categories() {
        let error = |errno| shim_error("register", io::Error::from_raw_os_error(errno).into());
        assert!(matches!(error(libc::EBUSY), BoxliteError::InvalidState(_)));
        assert!(matches!(
            error(libc::EINVAL),
            BoxliteError::InvalidArgument(_)
        ));
        assert!(matches!(
            error(libc::ENOSPC),
            BoxliteError::ResourceExhausted(_)
        ));
        assert!(matches!(error(libc::EACCES), BoxliteError::Storage(_)));
    }

    #[tokio::test]
    async fn admission_refuses_unsupported_engines_before_the_source_is_opened() {
        let mut fx = Fixture::new(BoxStatus::Stopped);
        let mut request = fx.request();
        request.source = fx.source.join("missing");
        fx.config.engine_kind = VmmKind::Libkrun;
        for refused in [
            matches!(
                fx.handle().mount_add(request.clone()).await,
                Err(BoxliteError::Unsupported(_))
            ),
            matches!(
                fx.handle().mount_remove(Path::new(WORK)).await,
                Err(BoxliteError::Unsupported(_))
            ),
            matches!(
                fx.handle().mount_list().await,
                Err(BoxliteError::Unsupported(_))
            ),
        ] {
            assert!(
                refused,
                "an engine without run-time mounts refuses the operation"
            );
        }
        // The same request on an engine that mounts at run time opens the
        // source, and reports the missing directory.
        fx.config.engine_kind = VmmKind::Native;
        let error = fx.handle().mount_add(request).await.unwrap_err();
        assert!(matches!(error, BoxliteError::NotFound(_)), "{error}");
        assert!(
            fx.handle().mount_list().await.unwrap().is_empty(),
            "nothing was saved"
        );
    }
}
