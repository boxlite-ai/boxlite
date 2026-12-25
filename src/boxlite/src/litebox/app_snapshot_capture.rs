//! Explicit app-level post-bootstrap snapshot capture primitives.
//!
//! Captures a running, warmed-up builder VM into a dual-file checkpoint
//! (`state`, `memory`) alongside a paused-state copy of its `disk.qcow2`, then
//! atomically publishes the template while holding the template key lock.

#![cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]

use std::path::PathBuf;

use boxlite_shared::errors::BoxliteError;

use crate::litebox::init::tasks::snapshot_template::TemplateLockGuard;

/// Target location and exclusive lock for publishing one app-level snapshot template.
pub(crate) struct AppSnapshotCaptureTarget {
    pub key: String,
    pub template_root: PathBuf,
    pub base_disk_path: PathBuf,
    pub guest_rootfs_path: Option<PathBuf>,
    pub lock: TemplateLockGuard,
}

/// Failure outcome from explicit app-level snapshot capture.
pub(crate) enum AppSnapshotCaptureError {
    /// Failure where the builder VM is not left unexpectedly paused.
    Failed(BoxliteError),
    /// `vmm_socket::resume` failed or could not confirm the VM is running after pause.
    ResumeFailed(BoxliteError),
}

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
mod inner {
    use std::path::Path;
    use std::time::Duration;

    use boxlite_shared::errors::{BoxliteError, BoxliteResult};

    use super::{AppSnapshotCaptureError, AppSnapshotCaptureTarget};
    use crate::litebox::init::tasks::snapshot_template::{self, AppTemplateMeta};
    use crate::portal::GuestSession;
    use crate::runtime::id::BoxID;
    use crate::vmm::vmm_socket;

    #[derive(Debug)]
    pub(super) enum QuiesceThawFailure {
        /// Provably unfrozen error from quiesce with zero filesystems thawed.
        Unfrozen(BoxliteError),
        /// Guest filesystem thaw failed, was uncertain, or thawed fewer filesystems than quiesce froze.
        ThawFailed(BoxliteError),
    }

    impl From<QuiesceThawFailure> for AppSnapshotCaptureError {
        fn from(err: QuiesceThawFailure) -> Self {
            match err {
                QuiesceThawFailure::Unfrozen(e) | QuiesceThawFailure::ThawFailed(e) => {
                    Self::Failed(e)
                }
            }
        }
    }

    pub(super) enum PauseOutcome {
        Paused,
        NotPaused(BoxliteError),
        Unknown(BoxliteError),
    }

    pub(super) fn classify_pause_exchange(
        result: std::io::Result<vmm_socket::ControlResponse>,
    ) -> PauseOutcome {
        use vmm_socket::{ControlError, ControlReply, VmReply};

        match result {
            Ok(Ok(ControlReply::Vm(VmReply::Paused))) => PauseOutcome::Paused,
            Ok(Ok(other)) => PauseOutcome::Unknown(BoxliteError::Engine(format!(
                "unexpected shim reply for pause: {other:?}"
            ))),
            Ok(Err(error)) => {
                let not_paused = matches!(
                    error,
                    ControlError::Unsupported(_)
                        | ControlError::InvalidInput(_)
                        | ControlError::PauseCancelled(_)
                );
                let mapped = match error {
                    ControlError::Unsupported(msg) => BoxliteError::Unsupported(msg),
                    ControlError::InvalidInput(msg) => BoxliteError::InvalidArgument(msg),
                    ControlError::InvalidState(msg) => BoxliteError::InvalidState(msg),
                    ControlError::TimedOut(msg) => {
                        BoxliteError::Engine(format!("timed out: {msg}"))
                    }
                    ControlError::PauseCancelled(msg)
                    | ControlError::Failed(msg)
                    | ControlError::ShimShutdown(msg) => BoxliteError::Engine(msg),
                    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
                    ControlError::Mount(errno) => {
                        BoxliteError::Engine(format!("mount control errno {errno}"))
                    }
                };
                if not_paused {
                    PauseOutcome::NotPaused(mapped)
                } else {
                    PauseOutcome::Unknown(mapped)
                }
            }
            Err(io_err) => {
                let not_reached = matches!(
                    io_err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                );
                let mapped = BoxliteError::from(io_err);
                if not_reached {
                    PauseOutcome::NotPaused(mapped)
                } else {
                    PauseOutcome::Unknown(mapped)
                }
            }
        }
    }

    pub(super) async fn pause_vm_classified(vmm_sock: &Path, timeout: Duration) -> PauseOutcome {
        use vmm_socket::{ControlOp, VmCommand};

        let sock_path = vmm_sock.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            vmm_socket::exchange_retry(
                &sock_path,
                ControlOp::Vm {
                    command: VmCommand::Pause,
                },
                None,
                timeout,
            )
        })
        .await;
        match result {
            Ok(exchange) => classify_pause_exchange(exchange),
            Err(join_err) => PauseOutcome::Unknown(BoxliteError::Engine(format!(
                "pause task failed: {join_err}"
            ))),
        }
    }

    pub(super) fn is_provably_unfrozen_quiesce_error(err: &BoxliteError) -> bool {
        match err {
            BoxliteError::Unsupported(_)
            | BoxliteError::UnsupportedEngine
            | BoxliteError::InvalidArgument(_)
            | BoxliteError::Config(_) => true,
            BoxliteError::Rpc(msg) => [
                "status: Unimplemented",
                "status: InvalidArgument",
                "status: FailedPrecondition",
                "status: PermissionDenied",
                "status: Unauthenticated",
            ]
            .iter()
            .any(|prefix| msg.starts_with(prefix)),
            _ => false,
        }
    }

    pub(super) fn check_quiesce_thaw_counts(
        quiesce_result: BoxliteResult<u32>,
        thaw_result: BoxliteResult<u32>,
    ) -> Result<(), QuiesceThawFailure> {
        match quiesce_result {
            Ok(frozen) => match thaw_result {
                Ok(thawed) if thawed >= frozen => Ok(()),
                Ok(thawed) => Err(QuiesceThawFailure::ThawFailed(BoxliteError::Engine(
                    format!(
                        "app snapshot thaw incomplete: thawed {thawed} of {frozen} frozen filesystems"
                    ),
                ))),
                Err(err) => Err(QuiesceThawFailure::ThawFailed(BoxliteError::Engine(
                    format!("app snapshot thaw failed after freezing {frozen} filesystems: {err}"),
                ))),
            },
            Err(quiesce_err) => match thaw_result {
                Ok(0) if is_provably_unfrozen_quiesce_error(&quiesce_err) => {
                    Err(QuiesceThawFailure::Unfrozen(quiesce_err))
                }
                Ok(0) => Err(QuiesceThawFailure::ThawFailed(BoxliteError::Engine(
                    format!(
                        "app snapshot quiesce failed with uncertain freeze state ({quiesce_err}) and thaw reported 0 filesystems thawed"
                    ),
                ))),
                Ok(thawed) => Err(QuiesceThawFailure::ThawFailed(BoxliteError::Engine(
                    format!(
                        "app snapshot quiesce failed ({quiesce_err}) and thaw reported {thawed} filesystems thawed; count cannot be verified"
                    ),
                ))),
                Err(thaw_err) => Err(QuiesceThawFailure::ThawFailed(BoxliteError::Engine(
                    format!(
                        "app snapshot quiesce failed ({quiesce_err}) and thaw failed ({thaw_err})"
                    ),
                ))),
            },
        }
    }

    pub(super) const GUEST_QUIESCE_TIMEOUT: Duration = Duration::from_secs(5);
    pub(super) const GUEST_THAW_TIMEOUT: Duration = Duration::from_secs(5);

    pub(super) trait GuestFreezeOps {
        fn quiesce(&mut self) -> impl std::future::Future<Output = BoxliteResult<u32>> + Send;
        fn thaw(&mut self) -> impl std::future::Future<Output = BoxliteResult<u32>> + Send;
    }

    impl GuestFreezeOps for crate::portal::interfaces::GuestInterface {
        async fn quiesce(&mut self) -> BoxliteResult<u32> {
            Self::quiesce(self).await
        }

        async fn thaw(&mut self) -> BoxliteResult<u32> {
            Self::thaw(self).await
        }
    }

    pub(super) async fn quiesce_and_thaw_with_timeouts<G, AcquireFut>(
        box_id: &BoxID,
        acquire_guest: AcquireFut,
        quiesce_timeout: Duration,
        thaw_timeout: Duration,
    ) -> Result<(), QuiesceThawFailure>
    where
        G: GuestFreezeOps,
        AcquireFut: std::future::Future<Output = BoxliteResult<G>>,
    {
        let mut guest_interface = match tokio::time::timeout(quiesce_timeout, acquire_guest).await {
            Ok(Ok(guest)) => guest,
            Ok(Err(err)) => {
                tracing::warn!(
                    box_id = %box_id,
                    error = %err,
                    "App snapshot could not acquire guest handle for quiesce/thaw"
                );
                return Err(QuiesceThawFailure::Unfrozen(err));
            }
            Err(_) => {
                let err = BoxliteError::Engine(format!(
                    "app snapshot timed out after {}ms acquiring guest handle for quiesce/thaw",
                    quiesce_timeout.as_millis()
                ));
                tracing::warn!(
                    box_id = %box_id,
                    error = %err,
                    "App snapshot timed out acquiring guest handle for quiesce/thaw"
                );
                return Err(QuiesceThawFailure::Unfrozen(err));
            }
        };

        let quiesce_result =
            match tokio::time::timeout(quiesce_timeout, guest_interface.quiesce()).await {
                Ok(result) => result,
                Err(_) => Err(BoxliteError::Engine(format!(
                    "app snapshot guest quiesce RPC timed out after {}ms",
                    quiesce_timeout.as_millis()
                ))),
            };
        let thaw_result = match tokio::time::timeout(thaw_timeout, guest_interface.thaw()).await {
            Ok(result) => result,
            Err(_) => Err(BoxliteError::Engine(format!(
                "app snapshot guest thaw RPC timed out after {}ms",
                thaw_timeout.as_millis()
            ))),
        };
        check_quiesce_thaw_counts(quiesce_result, thaw_result)
    }

    pub(super) async fn quiesce_and_thaw_guest(
        box_id: &BoxID,
        guest_session: &GuestSession,
    ) -> Result<(), QuiesceThawFailure> {
        quiesce_and_thaw_with_timeouts(
            box_id,
            guest_session.guest(),
            GUEST_QUIESCE_TIMEOUT,
            GUEST_THAW_TIMEOUT,
        )
        .await
    }

    pub(super) fn cleanup_app_capture_artifacts(box_tmp_dir: &Path, root_qcow2_staging: &Path) {
        let capture_dir = crate::vmm::checkpoint::checkpoint_capture_dir(box_tmp_dir);
        let _ = crate::vmm::checkpoint::remove_capture_dir_ignore_not_found(&capture_dir);
        let _ = std::fs::remove_file(root_qcow2_staging);
    }

    /// Quiesce/thaw the guest, pause the builder VM, capture checkpoint state,
    /// memory, and a paused-state `disk.qcow2` copy, resume the VM, and
    /// atomically publish the template while holding `target.lock`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn capture_and_publish_app_snapshot(
        box_id: &BoxID,
        guest_session: GuestSession,
        target: AppSnapshotCaptureTarget,
        memory_mib: u32,
        vmm_sock: &Path,
        disk_path: &Path,
        box_tmp_dir: &Path,
        container_id: &str,
    ) -> Result<AppTemplateMeta, AppSnapshotCaptureError> {
        const SNAPSHOT_PAUSE_TIMEOUT: Duration = Duration::from_secs(10);
        const SNAPSHOT_RESUME_TIMEOUT: Duration = Duration::from_secs(10);
        const MAX_APP_CAPTURE_ATTEMPTS: usize = 6;
        const RETRY_DELAY: Duration = Duration::from_millis(50);
        const POST_RESET_DRAIN_DELAY: Duration = Duration::from_millis(20);

        // Flush ext4 dirty pages and journal into vda, then immediately thaw and
        // verify thawed >= frozen so the snapshot never captures a frozen filesystem.
        quiesce_and_thaw_guest(box_id, &guest_session)
            .await
            .map_err(AppSnapshotCaptureError::from)?;

        guest_session.reset().await;
        tokio::time::sleep(POST_RESET_DRAIN_DELAY).await;

        let save_timeout = vmm_socket::snapshot_save_timeout(memory_mib);
        let root_qcow2_staging = box_tmp_dir.join(format!(
            "app-snapshot-{}.root.qcow2.tmp",
            uuid::Uuid::new_v4().simple()
        ));

        let mut captured = false;
        let mut last_err = None;
        for attempt in 1..=MAX_APP_CAPTURE_ATTEMPTS {
            match pause_vm_classified(vmm_sock, SNAPSHOT_PAUSE_TIMEOUT).await {
                PauseOutcome::Paused => {}
                PauseOutcome::NotPaused(err) => {
                    if snapshot_template::is_retryable_snapshot_save_error(&err)
                        && attempt < MAX_APP_CAPTURE_ATTEMPTS
                    {
                        last_err = Some(err);
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                    return Err(AppSnapshotCaptureError::Failed(err));
                }
                PauseOutcome::Unknown(err) => {
                    // Ambiguous pause (e.g., timeout or broken connection): VMM may
                    // have accepted the pause after our deadline. Must confirm resume.
                    if let Err(resume_err) =
                        vmm_socket::resume(vmm_sock, SNAPSHOT_RESUME_TIMEOUT).await
                    {
                        cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                        return Err(AppSnapshotCaptureError::ResumeFailed(BoxliteError::Engine(
                            format!(
                                "pause result was ambiguous ({err}) and resume failed to confirm running VM ({resume_err})"
                            ),
                        )));
                    }
                    if snapshot_template::is_retryable_snapshot_save_error(&err)
                        && attempt < MAX_APP_CAPTURE_ATTEMPTS
                    {
                        last_err = Some(err);
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                    return Err(AppSnapshotCaptureError::Failed(err));
                }
            }

            // VM is now paused. Always call resume() regardless of save/copy outcome.
            let save_and_copy = async {
                vmm_socket::save(vmm_sock, save_timeout).await?;
                let src_disk = disk_path.to_path_buf();
                let dst_disk = root_qcow2_staging.clone();
                tokio::task::spawn_blocking(move || -> BoxliteResult<()> {
                    if let Some(parent) = dst_disk.parent() {
                        std::fs::create_dir_all(parent).map_err(|error| {
                            BoxliteError::Engine(format!(
                                "cannot create app snapshot staging dir {}: {error}",
                                parent.display()
                            ))
                        })?;
                    }
                    let copied = std::fs::copy(&src_disk, &dst_disk).map_err(|error| {
                        BoxliteError::Engine(format!(
                            "cannot copy app snapshot root disk {} -> {}: {error}",
                            src_disk.display(),
                            dst_disk.display()
                        ))
                    })?;
                    if copied == 0 {
                        return Err(BoxliteError::Engine(
                            "copied app snapshot root disk is empty".into(),
                        ));
                    }
                    if !crate::disk::qcow2::has_qcow2_magic(&dst_disk)? {
                        return Err(BoxliteError::Engine(format!(
                            "copied app snapshot root disk {} does not have QCOW2 magic",
                            dst_disk.display()
                        )));
                    }
                    Ok(())
                })
                .await
                .map_err(|error| {
                    BoxliteError::Engine(format!("app snapshot disk copy task failed: {error}"))
                })?
            }
            .await;

            let resume_result = vmm_socket::resume(vmm_sock, SNAPSHOT_RESUME_TIMEOUT).await;
            if let Err(resume_err) = resume_result {
                cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                return Err(AppSnapshotCaptureError::ResumeFailed(resume_err));
            }

            match save_and_copy {
                Ok(()) => {
                    captured = true;
                    break;
                }
                Err(err) => {
                    cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                    if snapshot_template::is_retryable_snapshot_save_error(&err)
                        && attempt < MAX_APP_CAPTURE_ATTEMPTS
                    {
                        tracing::debug!(
                            box_id = %box_id,
                            key = %target.key,
                            attempt,
                            error = %err,
                            "Retrying app-level snapshot save"
                        );
                        last_err = Some(err);
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    return Err(AppSnapshotCaptureError::Failed(err));
                }
            }
        }

        if !captured {
            cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
            return Err(AppSnapshotCaptureError::Failed(last_err.unwrap_or_else(
                || BoxliteError::Engine("app-level snapshot capture exhausted retries".into()),
            )));
        }

        // Move `target` (including `target.lock`) by value into the blocking task so
        // both the in-process mutex and cross-process flock stay held until
        // `publish_app_template` actually finishes, even if the async wait is cancelled.
        let tmp_dir = box_tmp_dir.to_path_buf();
        let staging = root_qcow2_staging.clone();
        let cid = container_id.to_owned();
        let publish_result = tokio::task::spawn_blocking(move || {
            let _lock = &target.lock;
            snapshot_template::publish_app_template(
                &target.template_root,
                &target.key,
                &tmp_dir,
                &staging,
                &cid,
                target.guest_rootfs_path.as_deref(),
                &target.base_disk_path,
            )
        })
        .await
        .map_err(|error| BoxliteError::Engine(format!("app snapshot publish task failed: {error}")))
        .and_then(|res| res);

        let meta = match publish_result {
            Ok(meta) => meta,
            Err(err) => {
                cleanup_app_capture_artifacts(box_tmp_dir, &root_qcow2_staging);
                return Err(AppSnapshotCaptureError::Failed(err));
            }
        };

        let _ = std::fs::remove_file(&root_qcow2_staging);
        Ok(meta)
    }
}

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(unused_imports)
)]
pub(crate) use inner::capture_and_publish_app_snapshot;

#[cfg(test)]
mod tests {
    use super::AppSnapshotCaptureError;
    use super::inner::{
        PauseOutcome, QuiesceThawFailure, check_quiesce_thaw_counts, classify_pause_exchange,
    };
    use crate::vmm::vmm_socket::{ControlError, ControlReply, VmReply};
    use boxlite_shared::errors::BoxliteError;

    #[test]
    fn classify_pause_exchange_separates_paused_not_paused_and_unknown() {
        assert!(matches!(
            classify_pause_exchange(Ok(Ok(ControlReply::Vm(VmReply::Paused)))),
            PauseOutcome::Paused
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::Unsupported("u".into())))),
            PauseOutcome::NotPaused(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::InvalidInput("i".into())))),
            PauseOutcome::NotPaused(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::PauseCancelled("c".into())))),
            PauseOutcome::NotPaused(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Err(std::io::Error::from(std::io::ErrorKind::NotFound))),
            PauseOutcome::NotPaused(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Err(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            ))),
            PauseOutcome::NotPaused(_)
        ));

        // Ambiguous outcomes MUST trigger resume verification.
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::TimedOut("t".into())))),
            PauseOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::InvalidState("s".into())))),
            PauseOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::Failed("f".into())))),
            PauseOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Ok(Err(ControlError::ShimShutdown("d".into())))),
            PauseOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Err(std::io::Error::from(std::io::ErrorKind::TimedOut))),
            PauseOutcome::Unknown(_)
        ));
        assert!(matches!(
            classify_pause_exchange(Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))),
            PauseOutcome::Unknown(_)
        ));
    }

    #[test]
    fn check_quiesce_thaw_counts_rejects_incomplete_or_failed_thaw() {
        assert!(check_quiesce_thaw_counts(Ok(2), Ok(2)).is_ok());
        assert!(check_quiesce_thaw_counts(Ok(1), Ok(2)).is_ok());
        assert!(matches!(
            check_quiesce_thaw_counts(Ok(2), Ok(1)),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(Ok(2), Err(BoxliteError::Engine("rpc fail".into()))),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        // Provably unfrozen errors + thaw=0 remain classified as Unfrozen.
        assert!(matches!(
            check_quiesce_thaw_counts(Err(BoxliteError::Unsupported("no freeze".into())), Ok(0)),
            Err(QuiesceThawFailure::Unfrozen(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(
                Err(BoxliteError::InvalidArgument("bad request".into())),
                Ok(0)
            ),
            Err(QuiesceThawFailure::Unfrozen(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(
                Err(BoxliteError::from(tonic::Status::unimplemented(
                    "not implemented"
                ))),
                Ok(0)
            ),
            Err(QuiesceThawFailure::Unfrozen(_))
        ));
        // Uncertain quiesce outcomes (timeout, transport, generic engine error) + thaw=0 must fail closed.
        assert!(matches!(
            check_quiesce_thaw_counts(Err(BoxliteError::Engine("q fail".into())), Ok(0)),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(Err(BoxliteError::RpcTransport("timeout".into())), Ok(0)),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(
                Err(BoxliteError::from(tonic::Status::deadline_exceeded(
                    "timed out"
                ))),
                Ok(0)
            ),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(Err(BoxliteError::Engine("q fail".into())), Ok(1)),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
        assert!(matches!(
            check_quiesce_thaw_counts(
                Err(BoxliteError::Engine("q fail".into())),
                Err(BoxliteError::Engine("t fail".into()))
            ),
            Err(QuiesceThawFailure::ThawFailed(_))
        ));
    }

    #[test]
    fn quiesce_thaw_failures_map_to_failed_capture_error_not_resume_failed() {
        let unfrozen = AppSnapshotCaptureError::from(QuiesceThawFailure::Unfrozen(
            BoxliteError::Unsupported("no freeze".into()),
        ));
        assert!(matches!(unfrozen, AppSnapshotCaptureError::Failed(_)));

        let thaw_failed = AppSnapshotCaptureError::from(QuiesceThawFailure::ThawFailed(
            BoxliteError::Engine("incomplete thaw".into()),
        ));
        assert!(matches!(thaw_failed, AppSnapshotCaptureError::Failed(_)));
    }

    #[tokio::test]
    async fn quiesce_and_thaw_times_out_on_hung_guest_acquire() {
        use std::time::Duration;

        struct UnusedGuest;
        impl super::inner::GuestFreezeOps for UnusedGuest {
            async fn quiesce(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                unreachable!("quiesce must not be called when guest acquire times out");
            }
            async fn thaw(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                unreachable!("thaw must not be called when guest acquire times out");
            }
        }

        let box_id = crate::BoxIDMint::mint();
        let timeout = Duration::from_millis(25);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            super::inner::quiesce_and_thaw_with_timeouts(
                &box_id,
                std::future::pending::<boxlite_shared::errors::BoxliteResult<UnusedGuest>>(),
                timeout,
                timeout,
            ),
        )
        .await
        .expect("guest acquire timeout must bound wait");

        assert!(matches!(result, Err(QuiesceThawFailure::Unfrozen(_))));
    }

    #[tokio::test]
    async fn quiesce_and_thaw_attempts_thaw_and_fails_closed_on_hung_quiesce() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        struct HungQuiesceGuest {
            thaw_called: Arc<AtomicBool>,
        }
        impl super::inner::GuestFreezeOps for HungQuiesceGuest {
            async fn quiesce(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                std::future::pending().await
            }
            async fn thaw(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                self.thaw_called.store(true, Ordering::SeqCst);
                Ok(0)
            }
        }

        let thaw_called = Arc::new(AtomicBool::new(false));
        let box_id = crate::BoxIDMint::mint();
        let timeout = Duration::from_millis(25);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            super::inner::quiesce_and_thaw_with_timeouts(
                &box_id,
                std::future::ready(Ok(HungQuiesceGuest {
                    thaw_called: Arc::clone(&thaw_called),
                })),
                timeout,
                timeout,
            ),
        )
        .await
        .expect("quiesce timeout must bound wait");

        assert!(
            thaw_called.load(Ordering::SeqCst),
            "thaw must still be attempted after quiesce times out"
        );
        assert!(matches!(result, Err(QuiesceThawFailure::ThawFailed(_))));
    }

    #[tokio::test]
    async fn quiesce_and_thaw_fails_closed_on_hung_thaw() {
        use std::time::Duration;

        struct HungThawGuest;
        impl super::inner::GuestFreezeOps for HungThawGuest {
            async fn quiesce(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                Ok(1)
            }
            async fn thaw(&mut self) -> boxlite_shared::errors::BoxliteResult<u32> {
                std::future::pending().await
            }
        }

        let box_id = crate::BoxIDMint::mint();
        let timeout = Duration::from_millis(25);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            super::inner::quiesce_and_thaw_with_timeouts(
                &box_id,
                std::future::ready(Ok(HungThawGuest)),
                timeout,
                timeout,
            ),
        )
        .await
        .expect("thaw timeout must bound wait");

        assert!(matches!(result, Err(QuiesceThawFailure::ThawFailed(_))));
    }
}
