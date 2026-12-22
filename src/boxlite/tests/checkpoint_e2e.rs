//! End-to-end full memory checkpoint export and cross-box restore on KVM.
//!
//! Run on Linux x86_64 with `/dev/kvm` and `VMM_KERNEL`:
//! ```sh
//! cargo test -p boxlite --features native --test checkpoint_e2e -- --ignored --test-threads=1
//! ```
#![cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]

mod common;

use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder};
use boxlite::runtime::options::BoxliteOptions;
use boxlite::{BoxCommand, BoxStatus, BoxliteRuntime, ExportOptions, LiteBox, VmmKind};
use boxlite_test_utils::home::PerTestBoxHome;
use futures::StreamExt;
use tempfile::TempDir;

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

fn native_runtime(home: &PerTestBoxHome) -> BoxliteRuntime {
    RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::CustomKernel)
    .build()
    .expect("create the native runtime")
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

fn box_cgroup_procs_path(box_id: &str) -> std::path::PathBuf {
    // SAFETY: `getuid()` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let base = if uid == 0 {
        std::path::PathBuf::from("/sys/fs/cgroup")
    } else {
        let user_base = std::path::PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
        ));
        if user_base.exists() {
            user_base
        } else {
            std::path::PathBuf::from("/sys/fs/cgroup")
        }
    };
    base.join("boxlite").join(box_id).join("cgroup.procs")
}

fn read_cgroup_procs(box_id: &str) -> Option<String> {
    match std::fs::read_to_string(box_cgroup_procs_path(box_id)) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => panic!("failed to read cgroup.procs for box {box_id}: {err}"),
    }
}

async fn run_full_checkpoint_export_and_cross_box_restore(jailer_enabled: bool) {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    // Avoid SharedResources warm-up, which boots a jailed default-engine box
    // and fails on hosts that restrict unprivileged user namespaces.
    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);

    let mut options = common::alpine_opts();
    options.advanced.security.jailer_enabled = jailer_enabled;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options.advanced.vmm = Some(VmmKind::Native);

    // 1. Start Native VMM Box A.
    let source = runtime
        .create(options, Some("ckpt-source".to_string()))
        .await
        .expect("create source box");
    if let Err(err) = source.start().await {
        let console = read_console_tail(&home, &source);
        panic!("start source box failed: {err}\nconsole:\n{console}");
    }
    let source_info = source.info().await.expect("get source box info");
    assert_eq!(source_info.status, BoxStatus::Running);

    // 2. Confirm /dev/shm is tmpfs, then establish disk state, RAM state, and a live ticking process.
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

    // 3. Export a full memory checkpoint from running Box A.
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");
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

    // 4. Verify source Box A remains running and responsive after Pause -> Save -> Resume.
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

    // 5. Import into a new Box B and start it via 4-stage Native restore.
    let restored = runtime
        .import_box(archive, Some("restored-box".to_string()))
        .await
        .expect("import full checkpoint archive");
    let restored_info = restored.info().await.expect("get restored box info");
    assert_ne!(restored_info.id, source_info.id);
    assert_eq!(restored_info.name.as_deref(), Some("restored-box"));
    if let Err(err) = restored.start().await {
        let console = read_console_tail(&home, &restored);
        panic!("start restored box failed: {err}\nconsole:\n{console}");
    }
    assert_eq!(
        restored
            .info()
            .await
            .expect("get restored info after start")
            .status,
        BoxStatus::Running
    );

    // 6. Verify memory state, process liveness, tmpfs, disk state, and isolation on Box B.
    let restored_state = shell_output(&restored, &worker_liveness_script(src_pid)).await;
    assert_ne!(
        restored_state.trim(),
        "Z",
        "restored worker must not be a zombie"
    );
    let restored_pid: u64 = shell_output(&restored, &format!("cat {PID_FILE}"))
        .await
        .trim()
        .parse()
        .expect("parse restored pid");
    assert_eq!(restored_pid, src_pid);

    let restored_ram = shell_output(&restored, &format!("cat {RAM_SENTINEL_PATH}")).await;
    assert_eq!(restored_ram, RAM_SENTINEL);

    let restored_disk = shell_output(&restored, &format!("cat {DISK_SENTINEL_PATH}")).await;
    assert_eq!(restored_disk, DISK_SENTINEL);

    // Sample the tick after restore completes so advancement proves live execution post-restore.
    let post_restore_tick_base: u64 = shell_output(&restored, &format!("cat {TICK_FILE}"))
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
    let tick_after_restore: u64 = shell_output(&restored, &tick_advance_script)
        .await
        .trim()
        .parse()
        .expect("parse restored tick");
    assert!(
        tick_after_restore > post_restore_tick_base,
        "expected restored tick > {post_restore_tick_base}, got {tick_after_restore}"
    );

    // New writes must stay isolated in both directions (Box B -> Box A and Box A -> Box B).
    shell_output(
        &restored,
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
    let restored_isolation = shell_output(
        &restored,
        &format!(
            "test ! -e {SOURCE_DISK_MARKER} && \
             test ! -e {SOURCE_RAM_MARKER} && \
             cat {DISK_SENTINEL_PATH}"
        ),
    )
    .await;
    assert_eq!(restored_isolation, DISK_SENTINEL);

    // 7. Confirm jailed restored box runs inside its cgroup, then stop and verify cleanup.
    if jailer_enabled {
        let procs = read_cgroup_procs(restored.id().as_str())
            .expect("jailed restored box must have a cgroup.procs while running");
        assert!(
            !procs.trim().is_empty(),
            "jailed restored box cgroup.procs must be non-empty while running"
        );
    }

    restored.stop().await.expect("stop restored box");
    source.stop().await.expect("stop source box");

    if jailer_enabled {
        for id in [restored.id().as_str(), source.id().as_str()] {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let empty = read_cgroup_procs(id).is_none_or(|p| p.trim().is_empty());
                if empty {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "cgroup.procs for box {id} remained non-empty after stop"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }

    runtime
        .remove(restored.id().as_str(), true)
        .await
        .expect("remove restored box");
    runtime
        .remove(source.id().as_str(), true)
        .await
        .expect("remove source box");
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn unjailed_full_checkpoint_export_and_cross_box_restore() {
    run_full_checkpoint_export_and_cross_box_restore(false).await;
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, cgroup v2, user namespaces, VMM_KERNEL and a boxlite-shim built with native"]
async fn jailed_full_checkpoint_export_and_cross_box_restore() {
    run_full_checkpoint_export_and_cross_box_restore(true).await;
}
