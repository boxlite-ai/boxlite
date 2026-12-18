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
use crate::vmm::exit_info::ExitErrorKind;
use async_trait::async_trait;
use boxlite_shared::BoxTransport;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use std::path::Path;
use std::time::Duration;

pub struct GuestConnectTask;

#[async_trait]
impl PipelineTask<InitCtx> for GuestConnectTask {
    async fn run(self: Box<Self>, ctx: InitCtx) -> BoxliteResult<()> {
        let task_name = self.name();
        let box_id = task_start(&ctx, task_name).await;

        let (
            transport,
            ready_transport,
            skip_guest_wait,
            guest_ready_timeout,
            shim_pid,
            exit_file,
            console_log,
            stderr_file,
        ) = {
            let ctx = ctx.lock().await;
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
            (
                ctx.config.transport(),
                ctx.config.ready_transport(),
                ctx.skip_guest_wait,
                ctx.runtime.guest_ready_timeout,
                ctx.guard.handler_pid(),
                exit_file,
                console_log,
                stderr_file,
            )
        };

        // Wait for guest to be ready before creating session
        // Skip for reattach (Running status) - guest already signaled ready at boot
        if skip_guest_wait {
            tracing::debug!(box_id = %box_id, "Skipping guest ready wait (reattach)");
        } else {
            tracing::debug!(box_id = %box_id, "Waiting for guest to be ready");
            wait_for_guest_ready(
                &ready_transport,
                shim_pid,
                &exit_file,
                &console_log,
                &stderr_file,
                box_id.as_str(),
                guest_ready_timeout,
            )
            .await
            .inspect_err(|e| log_task_error(&box_id, task_name, e))?;
        }

        tracing::debug!(box_id = %box_id, "Guest is ready, creating session");
        let guest_session = GuestSession::new(transport);

        let _released_permit = {
            let mut ctx = ctx.lock().await;
            ctx.guest_session = Some(guest_session);
            ctx.guard.take_startup_permit()
        };

        Ok(())
    }

    fn name(&self) -> &str {
        "guest_connect"
    }
}

/// Format a timeout duration for error messages without rounding sub-second
/// timeouts down to `0s`.
fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("{}s", timeout.as_secs())
    } else if timeout.as_secs() == 0 {
        format!("{}ms", timeout.as_millis().max(1))
    } else {
        format!("{:.2}s", timeout.as_secs_f64())
    }
}

/// Wait for guest to signal readiness, racing against shim process death.
///
/// Uses `tokio::select!` to detect three conditions:
/// 1. Guest connects to ready socket (success)
/// 2. Shim process exits unexpectedly (fast failure with diagnostic)
/// 3. `timeout` expires (slow failure fallback with on-host evidence)
async fn wait_for_guest_ready(
    ready_transport: &BoxTransport,
    shim_pid: Option<u32>,
    exit_file: &Path,
    console_log: &Path,
    stderr_file: &Path,
    box_id: &str,
    timeout: Duration,
) -> BoxliteResult<()> {
    let ready_socket_path = match ready_transport {
        BoxTransport::Unix { socket_path } => socket_path,
        _ => {
            return Err(BoxliteError::Engine(
                "ready transport must be Unix socket".into(),
            ));
        }
    };

    // Remove stale socket if exists
    if ready_socket_path.exists() {
        let _ = std::fs::remove_file(ready_socket_path);
    }

    // Create listener for ready notification
    let listener = tokio::net::UnixListener::bind(ready_socket_path).map_err(|e| {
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

    // Race: guest ready signal vs shim death vs timeout
    tokio::select! {
        result = tokio::time::timeout(timeout, listener.accept()) => {
            match result {
                Ok(Ok((_stream, _addr))) => {
                    tracing::debug!("Guest signaled ready via socket connection");
                    Ok(())
                }
                Ok(Err(e)) => Err(BoxliteError::Engine(format!(
                    "Ready socket accept failed: {}", e
                ))),
                Err(_) => {
                    // Collect cheap diagnostics so the user/operator can tell
                    // *which* failure class hit (vs. the previous generic
                    // "Common causes:" list). Order: do not change semantics,
                    // just enrich the error body.
                    let shim_alive = shim_pid
                        .map(crate::util::is_process_alive)
                        .unwrap_or(false);
                    let console_bytes = std::fs::metadata(console_log)
                        .map(|m| m.len())
                        .unwrap_or(0);
                    let ready_socket_present = ready_socket_path.exists();
                    let console_tail = if console_bytes > 0 {
                        // Read the last ~1024 bytes of console.log. If the
                        // file is shorter, read the whole thing.
                        read_tail(console_log, 1024).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    // Likely-cause heuristic. The pattern we hit in production
                    // (shim alive, console empty, ready socket present) maps
                    // to "guest agent failed to connect over vsock".
                    let likely_cause = match (shim_alive, console_bytes > 0) {
                        (true, false) => "guest agent never wrote to console (init or vsock plumbing broken)",
                        (true, true) => "guest booted but agent did not connect to vsock READY port",
                        (false, _) => "shim died silently (see stderr / exit file)",
                    };
                    let timeout_display = format_timeout(timeout);
                    let diagnostic = HostDiagnostic::new(
                        format!(
                            "The VM failed to start: timed out after {} waiting for it to become ready.",
                            timeout_display
                        ),
                        format!(
                        "Box {box_id} failed to start: timeout after {}\n\n\
                         Evidence at T+{}:\n\
                         • shim_alive          = {}\n\
                         • console_bytes       = {}\n\
                         • ready_socket_exists = {}\n\
                         • likely_cause        = {}\n\n\
                         Common causes:\n\
                         • Slow disk I/O during rootfs setup\n\
                         • Network configuration issues\n\
                         • Guest agent failed to start\n\n\
                         Debug files:\n\
                         • Console: {}\n\
                         {}\n\
                         Tip: Run with RUST_LOG=debug for more details",
                        timeout_display,
                        timeout_display,
                        shim_alive,
                        console_bytes,
                        ready_socket_present,
                        likely_cause,
                        console_log.display(),
                        if console_tail.is_empty() {
                            String::new()
                        } else {
                            format!("\nConsole tail (last {} bytes):\n{}\n", console_tail.len(), console_tail)
                        }
                        ),
                    );
                    tracing::error!("{}", diagnostic.operator());
                    Err(BoxliteError::Engine(diagnostic.into_client()))
                }
            }
        }
        exit_code = wait_for_process_exit(shim_pid) => {
            // Parse exit file and present user-friendly message
            let report = CrashReport::from_exit_file(
                exit_file,
                console_log,
                stderr_file,
                box_id,
                exit_code,
            );

            // The full report — paths, shim stderr, exit code — goes to the
            // host log. Only the terse sentence reaches the caller.
            tracing::error!("Box crash details:\n{}", report.operator_report);

            Err(match report.error_kind {
                ExitErrorKind::Unsupported => BoxliteError::Unsupported(report.client_message),
                ExitErrorKind::Engine => BoxliteError::Engine(report.client_message),
            })
        }
    }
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
mod tests {
    use super::*;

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
        let transport = BoxTransport::unix(socket_path.clone());

        // Spawn a task that connects after a short delay
        let connect_path = socket_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tokio::net::UnixStream::connect(&connect_path).await;
        });

        // No shim PID to monitor (None = never triggers death branch)
        let result = wait_for_guest_ready(
            &transport,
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
        let dir = tempfile::tempdir().unwrap();
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");
        let transport = BoxTransport::Vsock { port: 2695 };

        let result = wait_for_guest_ready(
            &transport,
            None,
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_secs(1),
        )
        .await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("ready transport must be Unix socket"),
            "Unexpected error: {}",
            err
        );
    }

    /// Stale socket file is cleaned up before binding.
    #[tokio::test]
    async fn test_guest_ready_cleans_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ready.sock");
        let exit_file = dir.path().join("exit");
        let console_log = dir.path().join("console.log");
        let stderr_file = dir.path().join("shim.stderr");

        // Create a stale socket file
        std::fs::write(&socket_path, b"stale").unwrap();
        assert!(socket_path.exists());

        let transport = BoxTransport::unix(socket_path.clone());

        // Spawn connector
        let connect_path = socket_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tokio::net::UnixStream::connect(&connect_path).await;
        });

        let result = wait_for_guest_ready(
            &transport,
            None,
            &exit_file,
            &console_log,
            &stderr_file,
            "test-box",
            Duration::from_secs(5),
        )
        .await;
        assert!(
            result.is_ok(),
            "Expected success after stale cleanup, got: {:?}",
            result
        );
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
        let transport = BoxTransport::unix(socket_path);

        // Use a PID that doesn't exist — wait_for_process_exit will
        // detect it as dead on the first poll interval.
        let dead_pid = Some(999_999_999u32);

        let start = std::time::Instant::now();
        let result = wait_for_guest_ready(
            &transport,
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
        let transport = BoxTransport::unix(socket_path);

        std::fs::write(
            &exit_file,
            r#"{"type":"error","exit_code":1,"message":"nested virtualization is unavailable","error_kind":"unsupported"}"#,
        )
        .unwrap();

        let result = wait_for_guest_ready(
            &transport,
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
        let transport = BoxTransport::unix(socket_path);

        let result = wait_for_guest_ready(
            &transport,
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

    // ─────────────────────────────────────────────────────────────────────
    // startup admission semaphore & guest_ready_timeout tests
    // ─────────────────────────────────────────────────────────────────────

    fn make_test_init_ctx(
        runtime: crate::runtime::rt_impl::SharedRuntimeImpl,
        boxes_root: &std::path::Path,
        skip_guest_wait: bool,
    ) -> (InitCtx, std::path::PathBuf) {
        use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
        use crate::litebox::init::types::InitPipelineContext;
        use crate::runtime::id::BoxIDMint;
        use crate::runtime::options::BoxOptions;
        use crate::runtime::types::ContainerID;
        use crate::vmm::VmmKind;
        use chrono::Utc;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let id = BoxIDMint::mint();
        let box_home = boxes_root.join(id.as_str());
        let layout = BoxFilesystemLayout::new(
            box_home.clone(),
            FsLayoutConfig::without_bind_mount(),
            false,
        );
        layout.prepare().unwrap();
        let ready_socket_path = layout.ready_socket_path();

        let config = BoxConfig {
            id,
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: BoxOptions::default(),
            engine_kind: VmmKind::Native,
            box_home,
        };
        let mut ctx = InitPipelineContext::new(config, runtime, false, skip_guest_wait, None);
        ctx.layout = Some(layout);
        (Arc::new(Mutex::new(ctx)), ready_socket_path)
    }

    #[test]
    fn test_format_timeout() {
        assert_eq!(format_timeout(Duration::from_secs(30)), "30s");
        assert_eq!(format_timeout(Duration::from_secs(1)), "1s");
        assert_eq!(format_timeout(Duration::from_millis(200)), "200ms");
        assert_eq!(format_timeout(Duration::from_millis(1500)), "1.50s");
        assert_eq!(format_timeout(Duration::from_nanos(100)), "1ms");
    }

    /// Startup semaphore strictly bounds concurrent tasks in the spawn->ready
    /// critical section, and GuestConnectTask releases the permit on ready.
    #[tokio::test]
    async fn test_startup_semaphore_bounds_concurrency_and_releases_on_ready() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let limit = 2usize;
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: dir.path().join("home"),
                max_concurrent_starts: Some(limit),
                guest_ready_timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        for _ in 0..6 {
            let rt = runtime.clone();
            let boxes_root = dir.path().to_path_buf();
            let active = active.clone();
            let max_active = max_active.clone();

            handles.push(tokio::spawn(async move {
                let (ctx, ready_socket_path) = make_test_init_ctx(rt.clone(), &boxes_root, false);

                // Simulate VmmSpawnTask acquiring permit before spawn.
                let permit = rt.startup_semaphore.clone().acquire_owned().await.unwrap();
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                ctx.lock().await.guard.set_startup_permit(permit);

                // Simulate guest connecting after a short boot delay.
                let connect_path = ready_socket_path.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let _ = tokio::net::UnixStream::connect(&connect_path).await;
                });

                let res = Box::new(GuestConnectTask).run(ctx.clone()).await;
                active.fetch_sub(1, Ordering::SeqCst);
                res.expect("GuestConnectTask should succeed");

                let guard = ctx.lock().await;
                assert!(
                    !guard.guard.has_startup_permit(),
                    "GuestConnectTask must release startup_permit on ready"
                );
                assert!(guard.guest_session.is_some());
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        assert!(
            max_active.load(Ordering::SeqCst) <= limit,
            "max concurrent starts exceeded limit {limit}: {}",
            max_active.load(Ordering::SeqCst)
        );
        assert_eq!(runtime.startup_semaphore.available_permits(), limit);
    }

    /// Time spent queued waiting for a startup permit is not counted against
    /// `guest_ready_timeout`.
    #[tokio::test]
    async fn test_queue_wait_time_not_counted_toward_guest_ready_timeout() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let ready_timeout = Duration::from_millis(250);
        let queue_hold = Duration::from_millis(400);

        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: dir.path().join("home"),
                max_concurrent_starts: Some(1),
                guest_ready_timeout: Some(ready_timeout),
                ..Default::default()
            },
        )
        .unwrap();

        // Occupy the only startup slot longer than guest_ready_timeout.
        let holder_permit = runtime
            .startup_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(queue_hold).await;
            drop(holder_permit);
        });

        let start = std::time::Instant::now();
        let (ctx, ready_socket_path) = make_test_init_ctx(runtime.clone(), dir.path(), false);

        // Wait for permit (queued > guest_ready_timeout).
        let permit = runtime
            .startup_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        ctx.lock().await.guard.set_startup_permit(permit);

        // Guest becomes ready well within guest_ready_timeout once admitted.
        let connect_path = ready_socket_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tokio::net::UnixStream::connect(&connect_path).await;
        });

        Box::new(GuestConnectTask)
            .run(ctx.clone())
            .await
            .expect("queued box must succeed when ready within timeout after admission");

        releaser.await.unwrap();
        assert!(
            start.elapsed() >= queue_hold,
            "test must actually wait in queue longer than guest_ready_timeout"
        );
        assert!(!ctx.lock().await.guard.has_startup_permit());
        assert_eq!(runtime.startup_semaphore.available_permits(), 1);
    }

    /// On GuestConnectTask timeout failure or task cancellation, dropping
    /// `InitPipelineContext` releases the startup permit so queued waiters
    /// never deadlock.
    #[tokio::test]
    async fn test_startup_permit_released_on_failure_and_cancellation() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: dir.path().join("home"),
                max_concurrent_starts: Some(1),
                guest_ready_timeout: Some(Duration::from_millis(120)),
                ..Default::default()
            },
        )
        .unwrap();

        // 1. Timeout failure path: permit released when ctx drops after error.
        {
            let (ctx, _ready_socket_path) = make_test_init_ctx(runtime.clone(), dir.path(), false);
            let permit = runtime
                .startup_semaphore
                .clone()
                .acquire_owned()
                .await
                .unwrap();
            ctx.lock().await.guard.set_startup_permit(permit);
            assert_eq!(runtime.startup_semaphore.available_permits(), 0);

            let err = Box::new(GuestConnectTask)
                .run(ctx)
                .await
                .expect_err("expected guest ready timeout");
            let msg = err.to_string();
            assert!(
                msg.contains("timed out after 120ms"),
                "expected sub-second timeout formatting, got: {msg}"
            );
        }
        // Dropping ctx released the permit; next waiter acquires immediately.
        let next_permit = tokio::time::timeout(
            Duration::from_secs(1),
            runtime.startup_semaphore.clone().acquire_owned(),
        )
        .await
        .expect("permit must be released after failure")
        .unwrap();
        drop(next_permit);
        assert_eq!(runtime.startup_semaphore.available_permits(), 1);

        // 2. Cancellation path with a delayed-stop handler: aborting
        //    GuestConnectTask must hold startup_permit until the handler
        //    actually finishes stopping, then release the slot.
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        struct DelayedStopHandler {
            stop_delay: Duration,
            stop_started: Arc<AtomicBool>,
            stop_finished: Arc<AtomicBool>,
            semaphore: Arc<tokio::sync::Semaphore>,
            permits_during_stop: Arc<AtomicUsize>,
        }

        impl crate::vmm::controller::VmmHandler for DelayedStopHandler {
            fn stop(&mut self) -> BoxliteResult<()> {
                self.stop_started.store(true, Ordering::SeqCst);
                let available = self.semaphore.available_permits();
                self.permits_during_stop.store(available, Ordering::SeqCst);
                assert_eq!(
                    available, 0,
                    "startup_permit must still be held while handler::stop() is running"
                );
                std::thread::sleep(self.stop_delay);
                assert_eq!(
                    self.semaphore.available_permits(),
                    0,
                    "startup_permit must remain held until handler::stop() completes"
                );
                self.stop_finished.store(true, Ordering::SeqCst);
                Ok(())
            }
            fn metrics(&self) -> BoxliteResult<crate::vmm::controller::VmmMetrics> {
                Ok(Default::default())
            }
            fn is_running(&self) -> bool {
                !self.stop_finished.load(Ordering::SeqCst)
            }
            fn pid(&self) -> u32 {
                // Current process PID keeps wait_for_process_exit pending while testing cancellation.
                std::process::id()
            }
        }

        let runtime_cancel = crate::runtime::rt_impl::RuntimeImpl::new_for_test(
            crate::runtime::options::BoxliteOptions {
                home_dir: dir.path().join("home-cancel"),
                max_concurrent_starts: Some(1),
                guest_ready_timeout: Some(Duration::from_secs(30)),
                ..Default::default()
            },
        )
        .unwrap();

        let (ctx, _ready_socket_path) =
            make_test_init_ctx(runtime_cancel.clone(), dir.path(), false);
        let stop_started = Arc::new(AtomicBool::new(false));
        let stop_finished = Arc::new(AtomicBool::new(false));
        let permits_during_stop = Arc::new(AtomicUsize::new(usize::MAX));
        let permit = runtime_cancel
            .startup_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        {
            let mut locked = ctx.lock().await;
            locked.guard.set_handler(Box::new(DelayedStopHandler {
                stop_delay: Duration::from_millis(200),
                stop_started: Arc::clone(&stop_started),
                stop_finished: Arc::clone(&stop_finished),
                semaphore: Arc::clone(&runtime_cancel.startup_semaphore),
                permits_during_stop: Arc::clone(&permits_during_stop),
            }));
            locked.guard.set_startup_permit(permit);
        }
        assert_eq!(runtime_cancel.startup_semaphore.available_permits(), 0);

        let handle = tokio::spawn(async move {
            let _ = Box::new(GuestConnectTask).run(ctx).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();
        let _ = handle.await;

        // Permit must NOT be released before the handler finishes stopping.
        let waiter = runtime_cancel.startup_semaphore.clone().acquire_owned();
        let acquired = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("permit must be released after delayed handler stops")
            .unwrap();
        assert!(
            stop_started.load(Ordering::SeqCst) && stop_finished.load(Ordering::SeqCst),
            "startup_permit was released before handler finished stopping"
        );
        assert_eq!(
            permits_during_stop.load(Ordering::SeqCst),
            0,
            "expected 0 available permits during handler::stop()"
        );
        drop(acquired);
        assert_eq!(runtime_cancel.startup_semaphore.available_permits(), 1);
    }
}
