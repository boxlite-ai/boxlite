//! End-to-end CLI full memory checkpoint import and cross-box restore on KVM.
//!
//! Runs automatically under `make test:integration:cli` on Linux x86_64 hosts
//! with read/write `/dev/kvm` and `VMM_KERNEL` set to an ELF kernel; skips
//! cleanly when those runtime prerequisites are absent.

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn cli_full_checkpoint_import_and_cross_box_restore() {
    eprintln!("SKIP: CLI full memory checkpoint E2E requires Linux x86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod common;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_e2e {
    use std::fs::OpenOptions;
    use std::panic::AssertUnwindSafe;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
    use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder};
    use boxlite::runtime::options::BoxliteOptions;
    use boxlite::{
        BoxCommand, BoxOptions, BoxStatus, BoxliteRuntime, ExportOptions, LiteBox, RootfsSpec,
        VmmKind,
    };
    use boxlite_test_utils::home::PerTestBoxHome;
    use futures::{FutureExt, StreamExt};
    use tempfile::TempDir;
    use tokio::process::Command;
    use tokio::time::timeout;

    use super::common;

    const EXPERIMENTAL_FEATURES: &str = "custom-kernel";
    const RESTORED_BOX_NAME: &str = "restored-box";
    const DISK_SENTINEL_PATH: &str = "/var/tmp/ckpt_disk_sentinel";
    const RAM_MOUNT_PATH: &str = "/dev/shm";
    const RAM_SENTINEL_PATH: &str = "/dev/shm/ckpt_ram_sentinel";
    const PID_FILE: &str = "/tmp/ckpt_pid";
    const TICK_FILE: &str = "/tmp/ckpt_tick";
    const RESTORED_DISK_MARKER: &str = "/var/tmp/ckpt_restored_only";
    const RESTORED_RAM_MARKER: &str = "/dev/shm/ckpt_ram_restored_only";
    const SOURCE_DISK_MARKER: &str = "/var/tmp/ckpt_source_only";
    const SOURCE_RAM_MARKER: &str = "/dev/shm/ckpt_ram_source_only";

    const DISK_SENTINEL: &str = "disk-sentinel-v1";
    const RAM_SENTINEL: &str = "ram-sentinel-v1";
    const CLI_TIMEOUT: Duration = Duration::from_secs(120);

    fn check_prerequisites() -> Result<PathBuf, String> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|err| format!("/dev/kvm is not read/write accessible: {err}"))?;

        let kernel = std::env::var_os("VMM_KERNEL")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "VMM_KERNEL is not set".to_string())?;
        let kernel_path = PathBuf::from(kernel);
        if !kernel_path.is_file() {
            return Err(format!(
                "VMM_KERNEL does not point to a regular file: {}",
                kernel_path.display()
            ));
        }

        Ok(kernel_path)
    }

    fn native_runtime(home: &PerTestBoxHome) -> BoxliteRuntime {
        RuntimeBuilder::new(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: boxlite_test_utils::test_registries(),
            ..Default::default()
        })
        .enable(ExperimentalFeature::CustomKernel)
        .build()
        .expect("create the native source runtime")
    }

    async fn shell_output(bx: &LiteBox, script: &str) -> String {
        let mut execution = bx
            .exec(BoxCommand::new("sh").args(["-c", script]))
            .await
            .unwrap_or_else(|e| panic!("exec failed for {script:?}: {e}"));
        let mut output = String::new();
        if let Some(mut stdout) = execution.stdout() {
            while let Some(chunk) = stdout.next().await {
                output.push_str(&chunk);
            }
        }
        let result = execution.wait().await.expect("wait for exec");
        assert_eq!(
            result.exit_code, 0,
            "script failed (exit {}): {script}\nstdout: {output}",
            result.exit_code
        );
        output
    }

    fn worker_liveness_script(pid: u64) -> String {
        format!(
            "stat_line=$(cat /proc/{pid}/stat) && \
             state=${{stat_line##*) }} && \
             state=${{state%% *}} && \
             test -n \"$state\" && test \"$state\" != \"Z\" && \
             cmdline=$(tr '\\0' ' ' < /proc/{pid}/cmdline) && \
             case \"$cmdline\" in *{PID_FILE}*{TICK_FILE}*) printf '%s' \"$state\" ;; *) echo \"unexpected cmdline: $cmdline\"; exit 1 ;; esac"
        )
    }

    fn read_console_tail(home: &PerTestBoxHome, bx: &LiteBox) -> String {
        let console_log = home
            .path
            .join("boxes")
            .join(bx.id().as_str())
            .join("logs")
            .join("console.log");
        std::fs::read_to_string(&console_log).unwrap_or_default()
    }

    async fn run_cli_raw(home: &Path, config: &Path, args: &[&str]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_boxlite"));
        command
            .env("BOXLITE_EXPERIMENTAL", EXPERIMENTAL_FEATURES)
            .env_remove("BOXLITE_REST_URL")
            .env_remove("BOXLITE_REST_PATH_PREFIX")
            .arg("--context")
            .arg("embedded")
            .arg("--home")
            .arg(home)
            .arg("--config")
            .arg(config)
            .args(args)
            .kill_on_drop(true);

        timeout(CLI_TIMEOUT, command.output())
            .await
            .unwrap_or_else(|_| panic!("{args:?}: CLI process timed out"))
            .unwrap_or_else(|err| panic!("{args:?}: failed to spawn boxlite CLI: {err}"))
    }

    async fn cli_stdout(home: &Path, config: &Path, args: &[&str]) -> String {
        let result = run_cli_raw(home, config, args).await;
        assert!(
            result.status.success(),
            "{args:?} failed (status {:?})\nstdout: {}\nstderr: {}",
            result.status.code(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout)
            .unwrap_or_else(|err| panic!("{args:?}: non-UTF-8 stdout: {err}"))
    }

    async fn cli_exec_shell(home: &Path, config: &Path, script: &str) -> String {
        cli_stdout(
            home,
            config,
            &["exec", RESTORED_BOX_NAME, "--", "sh", "-c", script],
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cli_full_checkpoint_import_and_cross_box_restore() {
        let kernel = match check_prerequisites() {
            Ok(path) => path,
            Err(reason) => {
                eprintln!("SKIP: CLI full memory checkpoint E2E skipped: {reason}");
                return;
            }
        };

        // Keep source runtime and CLI subprocesses on separate homes to avoid flock contention.
        let source_home = PerTestBoxHome::isolated();
        let source_runtime = native_runtime(&source_home);
        let cli_home = PerTestBoxHome::isolated();
        let cli_config = common::write_registry_config(&cli_home.path);
        let export_dir = TempDir::new_in("/tmp").expect("create export dir");

        let mut options = BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            // Preserve the imported box running across separate `boxlite exec` invocations.
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        };
        custom_kernel::configure(
            &mut options,
            KernelOptions::new(kernel).with_format(KernelFormat::Elf),
        );
        options.advanced.vmm = Some(VmmKind::Native);

        let source = source_runtime
            .create(options, Some("ckpt-source".to_string()))
            .await
            .expect("create source box");
        let source_id = source.id().to_string();

        let outcome = AssertUnwindSafe(async {
            // 1. Start Native VMM Source Box A.
            if let Err(err) = source.start().await {
                let console = read_console_tail(&source_home, &source);
                panic!("start source box failed: {err}\nconsole:\n{console}");
            }
            let source_info = source.info().await.expect("get source box info");
            assert_eq!(source_info.status, BoxStatus::Running);

            // 2. Verify /dev/shm is tmpfs, then seed disk, RAM, and ticking worker state.
            let ram_mount_check = format!(
                "found=0; \
                 while read -r _ mnt fstype _; do \
                   if [ \"$mnt\" = \"{RAM_MOUNT_PATH}\" ] && [ \"$fstype\" = \"tmpfs\" ]; then \
                     found=1; break; \
                   fi; \
                 done < /proc/mounts; \
                 test \"$found\" -eq 1"
            );
            shell_output(&source, &ram_mount_check).await;

            let setup_script = format!(
                "printf '%s' '{DISK_SENTINEL}' > {DISK_SENTINEL_PATH} && sync && \
                 printf '%s' '{RAM_SENTINEL}' > {RAM_SENTINEL_PATH} && \
                 sh -c 'echo $$ > {PID_FILE}; i=0; while true; do i=$((i+1)); echo \"$i\" > {TICK_FILE}.tmp && mv {TICK_FILE}.tmp {TICK_FILE}; sleep 0.2; done' \
                 </dev/null >/dev/null 2>&1 &"
            );
            shell_output(&source, &setup_script).await;

            let wait_script = format!(
                "i=0; while [ \"$i\" -lt 50 ]; do \
                   if [ -s {PID_FILE} ] && [ -s {TICK_FILE} ]; then \
                     pid=$(cat {PID_FILE}); tick=$(cat {TICK_FILE}); \
                     if [ -d \"/proc/$pid\" ] && [ \"$tick\" -ge 2 ]; then \
                       printf '%s %s' \"$pid\" \"$tick\"; exit 0; \
                     fi; \
                   fi; \
                   i=$((i+1)); sleep 0.1; \
                 done; \
                 exit 1"
            );
            let snapshot_state = shell_output(&source, &wait_script).await;
            let mut parts = snapshot_state.split_whitespace();
            let src_pid: u64 = parts
                .next()
                .expect("source pid")
                .parse()
                .expect("parse source pid");
            let tick_before_export: u64 = parts
                .next()
                .expect("source tick")
                .parse()
                .expect("parse source tick");
            assert!(
                tick_before_export >= 2,
                "expected tick >= 2, got {tick_before_export}"
            );

            let src_state = shell_output(&source, &worker_liveness_script(src_pid)).await;
            assert_ne!(src_state.trim(), "Z", "source worker must not be a zombie");

            // 3. Export a full memory checkpoint and confirm Source Box A stays live.
            let archive = source
                .export(ExportOptions::full(), export_dir.path())
                .await
                .expect("export full memory checkpoint");
            assert!(archive.path().exists(), "archive path must exist");
            assert!(
                archive.path().extension().is_some_and(|e| e == "boxlite"),
                "unexpected archive extension: {}",
                archive.path().display()
            );
            let archive_len = std::fs::metadata(archive.path())
                .expect("stat checkpoint archive")
                .len();
            assert!(archive_len > 0, "checkpoint archive must be non-empty");

            assert_eq!(
                source
                    .info()
                    .await
                    .expect("get source info after export")
                    .status,
                BoxStatus::Running
            );
            let src_after_export = shell_output(&source, &worker_liveness_script(src_pid)).await;
            assert_ne!(
                src_after_export.trim(),
                "Z",
                "source worker must not be a zombie after export"
            );

            // 4. Import and start the restored box through the real CLI binary.
            let archive_str = archive
                .path()
                .to_str()
                .expect("checkpoint archive path must be valid UTF-8");
            let restored_id = cli_stdout(
                &cli_home.path,
                &cli_config,
                &["import", archive_str, "--name", RESTORED_BOX_NAME],
            )
            .await;
            let restored_id = restored_id.trim();
            assert!(!restored_id.is_empty(), "imported box ID must be non-empty");
            assert_ne!(
                restored_id, source_id,
                "restored box ID must differ from source box ID"
            );

            cli_stdout(&cli_home.path, &cli_config, &["start", RESTORED_BOX_NAME]).await;

            // 5. Verify PID liveness, RAM/disk sentinels, and live tick advancement via `boxlite exec`.
            let restored_state = cli_exec_shell(
                &cli_home.path,
                &cli_config,
                &worker_liveness_script(src_pid),
            )
            .await;
            assert_ne!(
                restored_state.trim(),
                "Z",
                "restored worker must not be a zombie"
            );
            let restored_pid: u64 =
                cli_exec_shell(&cli_home.path, &cli_config, &format!("cat {PID_FILE}"))
                    .await
                    .trim()
                    .parse()
                    .expect("parse restored pid");
            assert_eq!(restored_pid, src_pid);

            let restored_ram = cli_exec_shell(
                &cli_home.path,
                &cli_config,
                &format!("cat {RAM_SENTINEL_PATH}"),
            )
            .await;
            assert_eq!(restored_ram, RAM_SENTINEL);

            let restored_disk = cli_exec_shell(
                &cli_home.path,
                &cli_config,
                &format!("cat {DISK_SENTINEL_PATH}"),
            )
            .await;
            assert_eq!(restored_disk, DISK_SENTINEL);

            let post_restore_tick_base: u64 =
                cli_exec_shell(&cli_home.path, &cli_config, &format!("cat {TICK_FILE}"))
                    .await
                    .trim()
                    .parse()
                    .expect("parse post-restore tick baseline");
            assert!(
                post_restore_tick_base >= tick_before_export,
                "expected post-restore tick >= {tick_before_export}, got {post_restore_tick_base}"
            );

            let tick_advance_script = format!(
                "i=0; while [ \"$i\" -lt 50 ]; do \
                   tick=$(cat {TICK_FILE}); \
                   if [ \"$tick\" -gt {post_restore_tick_base} ]; then \
                     printf '%s' \"$tick\"; exit 0; \
                   fi; \
                   i=$((i+1)); sleep 0.1; \
                 done; \
                 exit 1"
            );
            let tick_after_restore: u64 =
                cli_exec_shell(&cli_home.path, &cli_config, &tick_advance_script)
                    .await
                    .trim()
                    .parse()
                    .expect("parse restored tick");
            assert!(
                tick_after_restore > post_restore_tick_base,
                "expected restored tick > {post_restore_tick_base}, got {tick_after_restore}"
            );

            // 6. Verify bidirectional disk and RAM isolation between restored and source boxes.
            cli_exec_shell(
                &cli_home.path,
                &cli_config,
                &format!(
                    "printf 'restored-only' > {RESTORED_DISK_MARKER} && sync && \
                     printf 'restored-only' > {RESTORED_RAM_MARKER}"
                ),
            )
            .await;
            let source_isolation = shell_output(
                &source,
                &format!(
                    "test ! -e {RESTORED_DISK_MARKER} && \
                     test ! -e {RESTORED_RAM_MARKER} && \
                     cat {DISK_SENTINEL_PATH}"
                ),
            )
            .await;
            assert_eq!(source_isolation, DISK_SENTINEL);

            shell_output(
                &source,
                &format!(
                    "printf 'source-only' > {SOURCE_DISK_MARKER} && sync && \
                     printf 'source-only' > {SOURCE_RAM_MARKER}"
                ),
            )
            .await;
            let restored_isolation = cli_exec_shell(
                &cli_home.path,
                &cli_config,
                &format!(
                    "test ! -e {SOURCE_DISK_MARKER} && \
                     test ! -e {SOURCE_RAM_MARKER} && \
                     cat {DISK_SENTINEL_PATH}"
                ),
            )
            .await;
            assert_eq!(restored_isolation, DISK_SENTINEL);

            // 7. Cleanly stop and remove the restored box through the CLI.
            cli_stdout(&cli_home.path, &cli_config, &["stop", RESTORED_BOX_NAME]).await;
            cli_stdout(
                &cli_home.path,
                &cli_config,
                &["rm", "--force", RESTORED_BOX_NAME],
            )
            .await;
        })
        .catch_unwind()
        .await;

        if outcome.is_err() {
            let _ = run_cli_raw(&cli_home.path, &cli_config, &["stop", RESTORED_BOX_NAME]).await;
            let _ = run_cli_raw(
                &cli_home.path,
                &cli_config,
                &["rm", "--force", RESTORED_BOX_NAME],
            )
            .await;
        }

        let _ = source.stop().await;
        let _ = source_runtime.remove(&source_id, true).await;
        let _ = source_runtime.shutdown(None).await;

        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
    }
}
