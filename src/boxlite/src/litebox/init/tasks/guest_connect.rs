//! Task: Guest Connect - Connect to the guest gRPC session.
//!
//! Creates a GuestSession for communicating with the guest init process.
//! This task is reusable across spawn, restart, and reconnect paths.
//!
//! IMPORTANT: Must wait for guest to be ready before creating session.
//! Races guest readiness against shim process death for fast failure detection.

use super::{InitCtx, log_task_error, task_start};
use crate::litebox::CrashReport;
use crate::pipeline::PipelineTask;
use crate::portal::GuestSession;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::util::{HostDiagnostic, ProcessExit, ProcessMonitor};
use async_trait::async_trait;
use boxlite_shared::BoxTransport;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::path::Path;
use std::time::Duration;
use tokio::net::UnixListener;

pub struct GuestConnectTask;

#[async_trait]
impl PipelineTask<InitCtx> for GuestConnectTask {
    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "box.guest_connect",
        skip_all
    )]
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (
            transport,
            ready_listener,
            skip_guest_wait,
            skip_ready_wait,
            is_checkpoint_restore,
            shim_pid,
            exit_file,
            console_log,
            stderr_file,
        ) = {
            let mut ctx = ctx.lock().await;
            // Use pipeline layout if available, otherwise construct from box_home
            // (reattach scenario: layout not set because FilesystemTask didn't run)
            let fallback_layout;
            let layout = match ctx.layout.as_ref() {
                Some(l) => l,
                None => {
                    fallback_layout = BoxFilesystemLayout::new(
                        ctx.config.box_home.clone(),
                        FsLayoutConfig::without_bind_mount(),
                        false,
                    );
                    &fallback_layout
                }
            };
            let exit_file = layout.exit_file_path();
            let console_log = layout.console_output_path();
            let stderr_file = layout.stderr_file_path();
            // Self-heal: the macOS /tmp cleaner can reap the binding symlink
            // of a box idle for days; re-ensuring here (cheap, idempotent)
            // covers reattach, where FilesystemTask::prepare never runs.
            layout.sockets().ensure()?;
            // Reattach, checkpoint restore, and already-verified app snapshot
            // restores have no ready listener left to wait on.
            let ready_listener = if ctx.skip_guest_wait
                || ctx.skip_ready_wait
                || ctx.checkpoint_restore
            {
                None
            } else {
                Some(ctx.ready_listener.take().ok_or_else(|| {
                    BoxliteError::Internal("vmm_spawn must bind the guest ready listener".into())
                })?)
            };
            (
                ctx.config.transport(),
                ready_listener,
                ctx.skip_guest_wait,
                ctx.skip_ready_wait,
                ctx.checkpoint_restore,
                ctx.guard.vm_pid(),
                exit_file,
                console_log,
                stderr_file,
            )
        };

        let guest_session = if skip_guest_wait {
            // Skip for reattach (Running status) - guest already signaled ready at boot
            tracing::debug!(box_id = %box_id, "Skipping guest ready wait (reattach)");
            GuestSession::new(transport)
        } else if skip_ready_wait {
            // VmmSpawnTask already waited on ready.sock for an app snapshot restore;
            // preconnect immediately so the gRPC channel is warm.
            tracing::debug!(box_id = %box_id, "Skipping duplicate ready wait (app snapshot restore)");
            let session = GuestSession::new(transport);
            session.preconnect();
            session
        } else if is_checkpoint_restore {
            // Restored guests do not emit a cold-boot ready signal on ready.sock.
            // Poll Guest.Ping over box.sock instead, racing against shim exit.
            tracing::debug!(box_id = %box_id, "Waiting for restored guest via ping");
            let session = GuestSession::new(transport);
            wait_for_restored_guest_ready(
                &session,
                shim_pid,
                &exit_file,
                &console_log,
                &stderr_file,
                box_id.as_str(),
                GUEST_READY_TIMEOUT,
            )
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            session
        } else {
            let listener = ready_listener.ok_or_else(|| {
                BoxliteError::Internal("vmm_spawn must bind the guest ready listener".into())
            })?;
            tracing::debug!(box_id = %box_id, "Waiting for guest to be ready");
            wait_for_guest_ready(
                listener,
                shim_pid,
                &exit_file,
                &console_log,
                &stderr_file,
                box_id.as_str(),
                GUEST_READY_TIMEOUT,
            )
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
            let session = GuestSession::new(transport);
            // Warm the channel immediately after ready so handshake overlaps with GuestInitTask.
            session.preconnect();
            session
        };

        tracing::debug!(box_id = %box_id, "Guest is ready, creating session");

        let mut ctx = ctx.lock().await;
        ctx.guest_session = Some(guest_session);

        Ok(())
    }

    fn name(&self) -> &str {
        "guest_connect"
    }
}

/// Production timeout for the guest-ready handshake.
///
/// Exposed as a constant so tests can call `wait_for_guest_ready` with a
/// short timeout and exercise the real timeout branch (including its
/// diagnostic-collection logic) without waiting 30s.
const GUEST_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Bind the host side of the one-shot guest-ready notification before VM start.
pub(super) fn bind_ready_listener(ready_transport: &BoxTransport) -> BoxliteResult<UnixListener> {
    let ready_socket_path = match ready_transport {
        BoxTransport::Unix { socket_path } => socket_path,
        _ => {
            return Err(BoxliteError::Engine(
                "ready transport must be Unix socket".into(),
            ));
        }
    };

    match std::fs::remove_file(ready_socket_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BoxliteError::Engine(format!(
                "Failed to remove stale ready socket {}: {}",
                ready_socket_path.display(),
                e
            )));
        }
    }

    let listener = UnixListener::bind(ready_socket_path).map_err(|e| {
        BoxliteError::Engine(format!(
            "Failed to bind ready socket {}: {}",
            ready_socket_path.display(),
            e
        ))
    })?;

    tracing::debug!(
        socket = %ready_socket_path.display(),
        "Listening for guest ready notification"
    );
    Ok(listener)
}

/// Wait for guest to signal readiness, racing against shim process death.
///
/// Uses `tokio::select!` to detect three conditions:
/// 1. Guest connects to ready socket (success)
/// 2. Shim process exits unexpectedly (fast failure with diagnostic)
/// 3. `timeout` expires (slow failure fallback with on-host evidence)
#[tracing::instrument(
    target = "boxlite.boot",
    level = "debug",
    name = "guest.wait_ready",
    skip_all
)]
pub(super) async fn wait_for_guest_ready(
    listener: UnixListener,
    shim_pid: Option<u32>,
    exit_file: &Path,
    console_log: &Path,
    stderr_file: &Path,
    box_id: &str,
    timeout: Duration,
) -> BoxliteResult<()> {
    let local_addr = listener.local_addr().ok();
    let ready_socket_path = local_addr.as_ref().and_then(|addr| addr.as_pathname());
    // Race: guest ready signal vs shim death vs timeout
    await_ready_or_exit(
        async {
            listener
                .accept()
                .await
                .map(|(_stream, _addr)| {
                    tracing::debug!("Guest signaled ready via socket connection");
                })
                .map_err(|e| BoxliteError::Engine(format!("Ready socket accept failed: {e}")))
        },
        shim_pid,
        ready_socket_path,
        (exit_file, console_log, stderr_file),
        box_id,
        timeout,
    )
    .await
}

/// Wait for a checkpoint-restored guest to answer `Guest.Ping` over `box.sock`,
/// racing against shim process exit.
async fn wait_for_restored_guest_ready(
    guest_session: &GuestSession,
    shim_pid: Option<u32>,
    exit_file: &Path,
    console_log: &Path,
    stderr_file: &Path,
    box_id: &str,
    timeout: Duration,
) -> BoxliteResult<()> {
    let poll_ping = async {
        let mut backoff = Duration::from_millis(10);
        loop {
            match tokio::time::timeout(Duration::from_secs(2), async {
                let mut guest = guest_session.guest().await?;
                guest.ping().await
            })
            .await
            {
                Ok(Ok(())) => {
                    tracing::debug!(box_id = %box_id, "Restored guest responded to ping");
                    return Ok(());
                }
                Ok(Err(err)) => {
                    tracing::debug!(box_id = %box_id, error = %err, "Restored guest ping failed, retrying");
                }
                Err(_) => {
                    tracing::debug!(box_id = %box_id, "Restored guest ping timed out, retrying");
                }
            }
            guest_session.reset().await;
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_millis(200));
        }
    };

    await_ready_or_exit(
        poll_ping,
        shim_pid,
        None,
        (exit_file, console_log, stderr_file),
        box_id,
        timeout,
    )
    .await
}

async fn await_ready_or_exit<F>(
    ready_fut: F,
    shim_pid: Option<u32>,
    ready_socket_path: Option<&Path>,
    (exit_file, console_log, stderr_file): (&Path, &Path, &Path),
    box_id: &str,
    timeout: Duration,
) -> BoxliteResult<()>
where
    F: std::future::Future<Output = BoxliteResult<()>>,
{
    tokio::select! {
        result = tokio::time::timeout(timeout, ready_fut) => match result {
            Ok(inner) => inner,
            Err(_) => Err(timeout_error(shim_pid, ready_socket_path, console_log, box_id, timeout)),
        },
        exit_code = wait_for_process_exit(shim_pid) => {
            let _crash = boot_span!("guest.read_crash").entered();
            // Parse exit file and present user-friendly message
            let report = CrashReport::from_exit_file(
                exit_file,
                console_log,
                stderr_file,
                box_id,
                exit_code,
            );

            Err(report.into_start_error())
        }
    }
}

fn timeout_error(
    shim_pid: Option<u32>,
    ready_socket_path: Option<&Path>,
    console_log: &Path,
    box_id: &str,
    timeout: Duration,
) -> BoxliteError {
    let _diagnostics = boot_span!("guest.diagnose_timeout").entered();
    let shim_alive = shim_pid.map(crate::util::is_process_alive).unwrap_or(false);
    let console_bytes = std::fs::metadata(console_log).map(|m| m.len()).unwrap_or(0);
    let ready_socket_present = ready_socket_path.is_some_and(|p| p.exists());
    let console_tail = if console_bytes > 0 {
        read_tail(console_log, 1024).unwrap_or_default()
    } else {
        String::new()
    };
    let likely_cause = match (shim_alive, console_bytes > 0, ready_socket_path.is_some()) {
        (false, _, _) => "shim died silently (see stderr / exit file)",
        (true, false, true) => "guest agent never wrote to console (init or vsock plumbing broken)",
        (true, true, true) => "guest booted but agent did not connect to vsock READY port",
        (true, _, false) => "restored guest agent did not answer ping over vsock",
    };
    let tail_section = if console_tail.is_empty() {
        String::new()
    } else {
        format!(
            "\nConsole tail (last {} bytes):\n{}\n",
            console_tail.len(),
            console_tail
        )
    };
    let diagnostic = HostDiagnostic::new(
        format!(
            "The VM failed to start: timed out after {}s waiting for it to become ready.",
            timeout.as_secs()
        ),
        format!(
            "Box {box_id} failed to start: timeout after {}s\n\n\
             Evidence at T+{}s:\n\
             • shim_alive          = {shim_alive}\n\
             • console_bytes       = {console_bytes}\n\
             • ready_socket_exists = {ready_socket_present}\n\
             • likely_cause        = {likely_cause}\n\n\
             Common causes:\n\
             • Slow disk I/O during rootfs setup\n\
             • Network configuration issues\n\
             • Guest agent failed to start\n\n\
             Debug files:\n\
             • Console: {}\n\
             {tail_section}\n\
             Tip: Run with RUST_LOG=debug for more details",
            timeout.as_secs(),
            timeout.as_secs(),
            console_log.display(),
        ),
    );
    tracing::error!("{}", diagnostic.operator());
    BoxliteError::Engine(diagnostic.into_client())
}

/// Read at most `max_bytes` from the end of `path`, lossily as UTF-8.
/// Returns the trailing bytes, with a leading `…` marker if the file was
/// longer than `max_bytes`. Used only for human diagnostic strings — not for
/// machine parsing — so silently returns `None` on any IO error.
fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(max_bytes as usize);
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    let tail = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        Some(format!("…{}", tail))
    } else {
        Some(tail)
    }
}

/// Async poll until a process exits. Returns exit code when process terminates.
/// If pid is None, never resolves (lets other select! branches win).
async fn wait_for_process_exit(pid: Option<u32>) -> Option<i32> {
    let Some(pid) = pid else {
        // No PID to monitor — pend forever, let timeout branch handle it
        return std::future::pending().await;
    };

    let monitor = ProcessMonitor::new(pid);
    match monitor.wait_for_exit().await {
        ProcessExit::Code(code) => {
            tracing::warn!(
                pid = pid,
                exit_code = code,
                "VM subprocess exited unexpectedly during startup"
            );
            Some(code)
        }
        ProcessExit::Unknown => {
            tracing::warn!(
                pid = pid,
                "VM subprocess exited (not our child, exit code unknown)"
            );
            None
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::path::PathBuf;

    // ─────────────────────────────────────────────────────────────────────
    // wait_for_guest_ready tests
    // ─────────────────────────────────────────────────────────────────────

    /// Guest connects to the ready socket → success.
    #[tokio::test]
    async fn test_guest_ready_success() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");
        let listener = bind_ready_listener(&BoxTransport::unix(socket_path.clone())).unwrap();

        // Spawn a task that connects after a short delay
        let connect_path = socket_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tokio::net::UnixStream::connect(&connect_path).await;
        });

        // No shim PID to monitor (None = never triggers death branch)
        let result = wait_for_guest_ready(
            listener,
            None,
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_secs(5),
        )
        .await;
        assert!(result.is_ok(), "Expected success, got: {:?}", result);
    }

    /// Non-Unix transport should be rejected immediately.
    #[tokio::test]
    async fn test_guest_ready_rejects_non_unix_transport() {
        let err = bind_ready_listener(&BoxTransport::Vsock { port: 2695 })
            .expect_err("non-Unix Ready transport must fail")
            .to_string();
        assert!(
            err.contains("ready transport must be Unix socket"),
            "Unexpected error: {}",
            err
        );
    }

    /// A socket left behind by a previous VM start can be rebound.
    #[tokio::test]
    async fn test_guest_ready_cleans_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        drop(std::os::unix::net::UnixListener::bind(&socket_path).unwrap());
        assert!(socket_path.exists());

        let _listener = bind_ready_listener(&BoxTransport::unix(socket_path.clone())).unwrap();
        std::os::unix::net::UnixStream::connect(socket_path).unwrap();
    }

    #[tokio::test]
    async fn test_guest_ready_reports_bind_failure() {
        let dir = tempfile::tempdir().unwrap();
        let err = bind_ready_listener(&BoxTransport::unix(dir.path().join("missing/ready.sock")))
            .unwrap_err();
        assert!(
            matches!(err, BoxliteError::Engine(m) if m.contains("Failed to bind ready socket"))
        );
    }

    #[tokio::test]
    async fn test_bind_ready_listener_returns_engine_error_on_remove_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ready.sock");
        std::fs::create_dir(&path).unwrap();
        let err = bind_ready_listener(&BoxTransport::unix(path)).unwrap_err();
        assert!(
            matches!(err, BoxliteError::Engine(m) if m.contains("Failed to remove stale ready socket"))
        );
    }

    pub(crate) fn test_guest_connect_ctx(
        dir: &Path,
        skip_guest_wait: bool,
    ) -> (
        InitCtx,
        BoxFilesystemLayout,
        crate::litebox::config::BoxConfig,
    ) {
        use crate::litebox::{config::*, init::types::*};
        use crate::rootfs::guest::{GuestRootfs, Strategy};
        use crate::runtime::{id::BoxIDMint, options::*, rt_impl::RuntimeImpl};
        let opts = BoxliteOptions {
            home_dir: dir.join("rt"),
            ..Default::default()
        };
        let runtime = RuntimeImpl::new_for_test(opts).unwrap();
        let disk = dir.join("guest.ext4");
        let st = Strategy::Disk {
            disk_path: disk.clone(),
            device_path: None,
        };
        let _ = runtime
            .guest_rootfs
            .set(GuestRootfs::new(disk, st, None, None, vec![]).unwrap());
        let id = BoxIDMint::mint();
        let box_home = dir.join(id.as_str());
        let layout = BoxFilesystemLayout::new(
            box_home.clone(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let config = BoxConfig {
            id,
            name: None,
            created_at: chrono::Utc::now(),
            container: ContainerRuntimeConfig {
                id: crate::ContainerID::new(),
            },
            options: BoxOptions {
                network: NetworkSpec::Disabled,
                ..Default::default()
            },
            engine_kind: crate::vmm::VmmKind::Native,
            box_home,
        };
        let mut ctx =
            InitPipelineContext::new(config.clone(), runtime, false, skip_guest_wait, None);
        ctx.guard.disarm();
        ctx.layout = Some(layout.clone());
        ctx.boot_assets = Some(PreparedBootAssets::default());
        ctx.container_image_config = Some(Default::default());
        ctx.container_disk = Some(crate::disk::Disk::new(
            layout.disk_path(),
            crate::disk::DiskFormat::Qcow2,
            true,
        ));
        (
            std::sync::Arc::new(tokio::sync::Mutex::new(ctx)),
            layout,
            config,
        )
    }

    #[tokio::test]
    async fn test_guest_connect_requires_ready_listener_when_waiting() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let (ctx, layout, _) = test_guest_connect_ctx(dir.path(), false);
        let err = Box::new(GuestConnectTask).run(ctx).await.unwrap_err();
        layout.sockets().remove();
        assert!(matches!(err, BoxliteError::Internal(ref m) if m.contains("vmm_spawn must bind")));
    }

    #[tokio::test]
    async fn test_guest_connect_skips_wait_on_reattach() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let (ctx, layout, _) = test_guest_connect_ctx(dir.path(), true);
        let result = Box::new(GuestConnectTask).run(ctx.clone()).await;
        layout.sockets().remove();
        result.expect("reattach with skip_guest_wait=true must skip wait and succeed");
        assert!(ctx.lock().await.guest_session.is_some());
    }

    pub(crate) struct SocketCleanupGuard(BoxFilesystemLayout);
    impl Drop for SocketCleanupGuard {
        fn drop(&mut self) {
            self.0.sockets().remove();
        }
    }

    pub(crate) fn test_connect_ctx(
        skip_wait: bool,
    ) -> (tempfile::TempDir, InitCtx, SocketCleanupGuard, [PathBuf; 2]) {
        use crate::litebox::{config::*, init::types::InitPipelineContext};
        use crate::runtime::{id::BoxIDMint, options::*, rt_impl::RuntimeImpl, types::ContainerID};
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let opts = BoxliteOptions {
            home_dir: dir.path().join("rt"),
            ..Default::default()
        };
        let rt = RuntimeImpl::new_for_test(opts).unwrap();
        let id = BoxIDMint::mint();
        let container = ContainerRuntimeConfig {
            id: ContainerID::new(),
        };
        let cfg = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: chrono::Utc::now(),
            container,
            options: BoxOptions::default(),
            engine_kind: crate::vmm::VmmKind::Libkrun,
            box_home: rt.layout.boxes_dir().join(id.as_str()),
        };
        let fs = FsLayoutConfig::without_bind_mount();
        let layout = BoxFilesystemLayout::new(cfg.box_home.clone(), fs, false);
        layout.prepare().unwrap();
        let paths = [layout.ready_socket_path(), layout.socket_path()];
        let mut ctx = InitPipelineContext::new(cfg, rt, false, skip_wait, None);
        ctx.guard.disarm();
        ctx.layout = Some(layout.clone());
        let ctx = std::sync::Arc::new(tokio::sync::Mutex::new(ctx));
        (dir, ctx, SocketCleanupGuard(layout), paths)
    }

    #[tokio::test]
    async fn test_guest_connect_warms_transport_after_ready_signal() {
        use tokio::{net::*, time::*};
        let (_dir, ctx, _guard, [ready, guest]) = test_connect_ctx(false);
        let ready_listener = bind_ready_listener(&BoxTransport::unix(ready.clone())).unwrap();
        ctx.lock().await.ready_listener = Some(ready_listener);
        let listener = UnixListener::bind(&guest).unwrap();
        let task = tokio::spawn(Box::new(GuestConnectTask).run(ctx.clone()));
        let pre = timeout(Duration::from_millis(100), listener.accept()).await;
        assert!(pre.is_err(), "must not preconnect before ready");
        let _ready = UnixStream::connect(&ready).await.unwrap();
        task.await.unwrap().unwrap();
        let acc = timeout(Duration::from_secs(2), listener.accept()).await;
        acc.expect("must preconnect after ready").unwrap();
        assert!(ctx.lock().await.guest_session.take().is_some());
    }

    #[tokio::test]
    async fn test_guest_connect_reattach_skips_preconnect() {
        let (_dir, ctx, _guard, [_, guest]) = test_connect_ctx(true);
        let listener = tokio::net::UnixListener::bind(&guest).unwrap();
        Box::new(GuestConnectTask).run(ctx).await.unwrap();
        let acc = tokio::time::timeout(Duration::from_millis(150), listener.accept()).await;
        assert!(acc.is_err(), "reattach must not preconnect");
    }

    #[tokio::test]
    async fn test_guest_connect_skip_ready_wait_preconnects_without_ready_listener() {
        let (_dir, ctx, _guard, [_, guest]) = test_connect_ctx(false);
        ctx.lock().await.skip_ready_wait = true;
        let listener = tokio::net::UnixListener::bind(&guest).unwrap();
        Box::new(GuestConnectTask).run(ctx.clone()).await.unwrap();
        let acc = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
        acc.expect("skip_ready_wait must preconnect immediately")
            .unwrap();
        assert!(ctx.lock().await.guest_session.take().is_some());
    }

    /// When the shim process dies (invalid PID), the death branch fires
    /// before the 30s timeout, producing a diagnostic error.
    #[tokio::test]
    async fn test_guest_ready_detects_shim_death() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");
        let listener = bind_ready_listener(&BoxTransport::unix(socket_path)).unwrap();

        // Use a PID that doesn't exist — wait_for_process_exit will
        // detect it as dead on the first poll interval.
        let dead_pid = Some(999_999_999u32);

        let start = std::time::Instant::now();
        let result = wait_for_guest_ready(
            listener,
            dead_pid,
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_secs(30),
        )
        .await;
        let elapsed = start.elapsed();

        let err = result.expect_err("dead shim must fail guest readiness");
        assert!(
            matches!(err, BoxliteError::Engine(_)),
            "legacy shim failures must remain Engine errors, got: {err:?}"
        );
        let err = err.to_string();
        assert!(
            err.contains("The VM failed to start."),
            "Expected terse client message, got: {}",
            err
        );
        crate::util::assert_client_safe(&err, "test-box");

        // Should complete in ~500ms (one poll interval), not 30s
        assert!(
            elapsed < Duration::from_secs(5),
            "Should detect dead process quickly, took {:?}",
            elapsed
        );
    }

    /// A typed shim error must retain its public error category after crossing
    /// the exit-file boundary. The message is still enriched by CrashReport,
    /// but callers must be able to distinguish an unsupported host capability
    /// from a generic engine failure.
    #[tokio::test]
    async fn test_guest_ready_preserves_unsupported_shim_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");
        let listener = bind_ready_listener(&BoxTransport::unix(socket_path)).unwrap();

        std::fs::write(
            &exit_file,
            r#"{"type":"error","exit_code":1,"message":"nested virtualization is unavailable","error_kind":"unsupported"}"#,
        )
        .unwrap();

        let result = wait_for_guest_ready(
            listener,
            Some(999_999_999),
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_secs(5),
        )
        .await;

        match result {
            Err(BoxliteError::Unsupported(message)) => {
                assert!(message.contains("nested virtualization is unavailable"));
            }
            other => panic!("expected Unsupported from shim exit file, got: {other:?}"),
        }
    }

    // ─────────────────────────────────────────────────────────────────────
    // wait_for_process_exit tests
    // ─────────────────────────────────────────────────────────────────────

    /// None PID → future never resolves (pends forever).
    /// Verify by racing against a short timeout.
    #[tokio::test]
    async fn test_wait_for_process_exit_none_pid_pends() {
        let result =
            tokio::time::timeout(Duration::from_millis(200), wait_for_process_exit(None)).await;

        // Should timeout because None pid pends forever
        assert!(
            result.is_err(),
            "None pid should pend forever, but it resolved"
        );
    }

    /// Dead PID resolves within one poll interval (~500ms).
    #[tokio::test]
    async fn test_wait_for_process_exit_dead_pid_resolves() {
        let start = std::time::Instant::now();
        wait_for_process_exit(Some(999_999_999)).await;
        let elapsed = start.elapsed();

        // Should complete within ~600ms (500ms poll + small overhead)
        assert!(
            elapsed < Duration::from_secs(2),
            "Dead PID should resolve quickly, took {:?}",
            elapsed
        );
    }

    /// Live PID (current process) should NOT resolve within a short window.
    #[tokio::test]
    async fn test_wait_for_process_exit_live_pid_pends() {
        let current_pid = std::process::id();

        let result = tokio::time::timeout(
            Duration::from_millis(700),
            wait_for_process_exit(Some(current_pid)),
        )
        .await;

        // Current process is alive, so this should timeout
        assert!(result.is_err(), "Live PID should not resolve");
    }

    /// Zombie PID should resolve quickly (treated as not alive).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn test_wait_for_process_exit_zombie_pid_resolves() {
        struct PidReaper {
            pid: libc::pid_t,
        }

        impl Drop for PidReaper {
            fn drop(&mut self) {
                let mut status = 0;
                let _ = unsafe { libc::waitpid(self.pid, &mut status, 0) };
            }
        }

        let child_pid = unsafe { libc::fork() };
        assert!(child_pid >= 0, "fork() failed");
        if child_pid == 0 {
            unsafe { libc::_exit(0) };
        }
        let _reaper = PidReaper { pid: child_pid };

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_process_exit(Some(child_pid as u32)),
        )
        .await;

        assert!(
            result.is_ok(),
            "Zombie PID should resolve quickly, got timeout"
        );
    }

    /// Timeout branch fires the enriched diagnostic. The error string is
    /// produced by `wait_for_guest_ready` itself — the test asserts on what
    /// production code returns, not on its own format string.
    #[tokio::test]
    async fn test_guest_ready_timeout_branch_returns_enriched_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");
        // Pre-populate console.log so `console_bytes` is non-zero and
        // production code picks the "guest booted but agent did not connect"
        // likely-cause branch.
        std::fs::write(&console_log, b"early kernel boot...\n").unwrap();
        let listener = bind_ready_listener(&BoxTransport::unix(socket_path)).unwrap();

        let result = wait_for_guest_ready(
            listener,
            None, // no shim death branch
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_millis(100),
        )
        .await;

        let err = result.expect_err("timeout branch must fire").to_string();
        // The client message is terse and must not carry host internals. The
        // evidence block (shim_alive, console bytes, tail) is operator-only.
        assert!(err.contains("timed out"), "got: {err}");
        crate::util::assert_client_safe(&err, "test-box");
        assert!(!err.contains("Evidence at T+"), "got: {err}");
        assert!(!err.contains("shim_alive"), "got: {err}");
        assert!(!err.contains("Console tail"), "got: {err}");
    }

    // ─────────────────────────────────────────────────────────────────────
    // read_tail tests (used by the enriched timeout diagnostic)
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn test_read_tail_missing_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let nonexistent = dir.path().join("nope.log");
        assert!(read_tail(&nonexistent, 1024).is_none());
    }

    #[test]
    fn test_read_tail_short_file_returns_whole_content_no_ellipsis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.log");
        std::fs::write(&path, b"abc").unwrap();
        let tail = read_tail(&path, 1024).expect("read");
        assert_eq!(tail, "abc");
    }

    #[test]
    fn test_read_tail_long_file_returns_suffix_with_ellipsis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.log");
        // Content exceeds max_bytes; tail should start with '…' marker.
        let content = "x".repeat(1500);
        std::fs::write(&path, &content).unwrap();
        let tail = read_tail(&path, 100).expect("read");
        assert!(
            tail.starts_with('…'),
            "expected ellipsis marker, got: {:?}",
            &tail[..10]
        );
        // 100 bytes plus the leading '…' char (3 bytes UTF-8).
        assert!(tail.len() <= 1024);
    }
}
