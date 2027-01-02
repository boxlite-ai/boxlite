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
use boxlite::runtime::options::{BoxliteOptions, PortSpec, VolumeSpec};
use boxlite::{
    BoxCommand, BoxStatus, BoxliteRuntime, ExportOptions, LiteBox, NetworkSpec, PortProtocol,
    ResizeOptions, VmmKind,
};
use boxlite_test_utils::home::PerTestBoxHome;
use futures::StreamExt;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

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

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, cgroup v2, user namespaces, VMM_KERNEL and a boxlite-shim built with native"]
async fn force_remove_removes_jailed_box_cgroup_directory() {
    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);
    let mut options = native_kernel_opts();
    options.advanced.security.jailer_enabled = true;

    let bx = runtime
        .create(options, Some("cgroup-cleanup".to_string()))
        .await
        .expect("create jailed box");
    let box_id = bx.id().to_string();
    bx.start().await.expect("start jailed box");

    let cgroup_dir = box_cgroup_procs_path(&box_id)
        .parent()
        .expect("cgroup.procs must have a box directory")
        .to_path_buf();
    assert!(
        cgroup_dir.is_dir(),
        "jailed box must have a cgroup directory while running: {}",
        cgroup_dir.display()
    );

    runtime
        .remove(&box_id, true)
        .await
        .expect("force remove jailed box");

    assert!(
        !cgroup_dir.exists(),
        "force remove must remove the per-box cgroup directory: {}",
        cgroup_dir.display()
    );
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, cgroup v2, user namespaces, VMM_KERNEL and a boxlite-shim built with native"]
async fn natural_exit_removes_auto_deleted_jailed_box_cgroup_directory() {
    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);
    let mut options = native_kernel_opts();
    options.advanced.security.jailer_enabled = true;
    options.auto_delete = Some(1);
    options.detach = false;
    options.entrypoint = Some(vec!["/bin/sh".to_string()]);
    options.cmd = Some(vec!["-c".to_string(), "sleep 1".to_string()]);

    let bx = runtime
        .create(options, Some("natural-exit-cgroup-cleanup".to_string()))
        .await
        .expect("create jailed box");
    let box_id = bx.id().to_string();
    bx.start().await.expect("start jailed box");

    let cgroup_dir = box_cgroup_procs_path(&box_id)
        .parent()
        .expect("cgroup.procs must have a box directory")
        .to_path_buf();
    assert!(
        cgroup_dir.is_dir(),
        "jailed box must have a cgroup directory while running: {}",
        cgroup_dir.display()
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let cgroup_removed = !cgroup_dir.exists();
        let box_removed = runtime.list_info().await.expect("list boxes").is_empty();
        if cgroup_removed && box_removed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "natural exit cleanup did not finish for cgroup directory {}",
            cgroup_dir.display(),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn native_kernel_opts() -> boxlite::runtime::options::BoxOptions {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let mut options = common::alpine_opts();
    options.advanced.security.jailer_enabled = false;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options.advanced.vmm = Some(VmmKind::Native);
    options
}

async fn start_box_or_panic(home: &PerTestBoxHome, bx: &LiteBox, label: &str) {
    if let Err(err) = bx.start().await {
        let console = read_console_tail(home, bx);
        panic!("start {label} failed: {err}\nconsole:\n{console}");
    }
    assert_eq!(
        bx.info().await.expect("get box info").status,
        BoxStatus::Running
    );
}

async fn guest_mem_total_bytes(bx: &LiteBox) -> u64 {
    let kib = shell_output(bx, "awk '/^MemTotal:/ {print $2}' /proc/meminfo").await;
    kib.trim().parse::<u64>().expect("parse MemTotal KiB") << 10
}

async fn guest_cgroup_memory_max(bx: &LiteBox) -> String {
    shell_output(
        bx,
        r#"group=$(sed -n 's/^0:://p' /proc/self/cgroup); cat "/sys/fs/cgroup$group/memory.max""#,
    )
    .await
    .trim()
    .to_string()
}

fn single_container_id(shared_dir: &std::path::Path) -> String {
    let containers_dir = shared_dir.join("containers");
    let mut names: Vec<String> = std::fs::read_dir(&containers_dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", containers_dir.display()))
        .map(|entry| {
            entry
                .expect("read container dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names.len(),
        1,
        "expected exactly 1 container dir under {}, got {names:?}",
        containers_dir.display()
    );
    names.pop().unwrap()
}

async fn wait_for_exit_json_code(path: &std::path::Path, expected_code: i64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or_else(|err| {
                panic!("invalid exit.json at {}: {err}: {raw}", path.display())
            });
            assert_eq!(
                parsed["exit_code"].as_i64(),
                Some(expected_code),
                "unexpected exit.json at {}: {raw}",
                path.display()
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for exit.json at {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn published_tcp_port(bx: &LiteBox) -> u16 {
    let info = bx.info().await.expect("get box info");
    let ports = info
        .network
        .as_ref()
        .and_then(|network| network.published_ports.as_deref())
        .expect("published_ports must be present");
    assert_eq!(ports.len(), 1, "expected 1 published port, got {ports:?}");
    assert_eq!(ports[0].host_ip, "127.0.0.1");
    ports[0].host_port
}

async fn read_tcp_line_with_retry(port: u16, expected_prefix: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let last_err = match tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await?;
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&buf).trim().to_string())
        })
        .await
        {
            Ok(Ok(reply)) if reply == expected_prefix => return reply,
            Ok(Ok(reply)) => format!("unexpected reply: {reply:?}"),
            Ok(Err(err)) => err.to_string(),
            Err(_) => "timed out reading TCP reply".to_string(),
        };
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected_prefix:?} on 127.0.0.1:{port}: {last_err}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn full_checkpoint_preserves_and_resizes_virtio_mem() {
    for max_cpus in [2, 4] {
        restore_and_resize(max_cpus).await;
    }
}

async fn restore_and_resize(max_cpus: u8) {
    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);

    let mut options = native_kernel_opts();
    options.memory_mib = Some(512);
    options.cpus = Some(2.0);
    options.max_cpus = Some(max_cpus);
    let source = runtime
        .create(options, Some("ckpt-mem-source".to_string()))
        .await
        .expect("create mem source box");
    start_box_or_panic(&home, &source, "mem source box").await;

    let initial_guest_bytes = guest_mem_total_bytes(&source).await;
    assert_eq!(guest_cgroup_memory_max(&source).await, "536870912");

    // Grow Box A: 512 -> 768 MiB.
    let grown_a = source
        .resize(ResizeOptions {
            memory_mib: Some(768),
            ..Default::default()
        })
        .await
        .expect("grow source box memory to 768 MiB");
    assert_eq!(grown_a.memory_mib, Some(768));
    assert_eq!(grown_a.requested_memory_mib, Some(768));
    assert_eq!(grown_a.plugged_hotplug_memory_mib, Some(256));
    assert_eq!(grown_a.pending_memory_mib, None);
    let grown_guest_bytes = guest_mem_total_bytes(&source).await;
    assert_eq!(grown_guest_bytes - initial_guest_bytes, 256 << 20);
    assert_eq!(guest_cgroup_memory_max(&source).await, "805306368");

    // Export full checkpoint and restore into Box B.
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");
    let archive = source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export full checkpoint with grown virtio-mem");
    let restored = runtime
        .import_box(archive, Some("ckpt-mem-restored".to_string()))
        .await
        .expect("import full checkpoint with grown virtio-mem");
    start_box_or_panic(&home, &restored, "mem restored box").await;
    let online = "cat /sys/devices/system/cpu/online";
    assert_eq!(shell_output(&restored, online).await.trim(), "0-1");

    // Box B must keep the grown memory and expose a live baseline for further resize.
    assert_eq!(guest_mem_total_bytes(&restored).await, grown_guest_bytes);
    assert_eq!(guest_cgroup_memory_max(&restored).await, "805306368");
    let queried_b = restored
        .resize(ResizeOptions::default())
        .await
        .expect("query memory resize state on restored box");
    assert_eq!(queried_b.memory_mib, Some(768));
    assert_eq!(queried_b.requested_memory_mib, Some(768));
    assert_eq!(queried_b.plugged_hotplug_memory_mib, Some(256));
    assert_eq!(queried_b.pending_memory_mib, None);
    assert_eq!(queried_b.max_cpus, max_cpus);
    assert_eq!(queried_b.cpus.unwrap().cores(), 2.0);
    if max_cpus == 4 {
        for (cores, ids) in [(4.0, "0-3"), (2.0, "0-1")] {
            restored
                .resize(ResizeOptions {
                    cpus: Some(cores),
                    ..Default::default()
                })
                .await
                .expect("resize restored CPUs");
            assert_eq!(shell_output(&restored, online).await.trim(), ids);
        }
    }

    // Resize Box B upward: 768 -> 896 MiB.
    let grown_b = restored
        .resize(ResizeOptions {
            memory_mib: Some(896),
            ..Default::default()
        })
        .await
        .expect("grow restored box memory to 896 MiB");
    assert_eq!(grown_b.memory_mib, Some(896));
    assert_eq!(grown_b.requested_memory_mib, Some(896));
    assert_eq!(grown_b.plugged_hotplug_memory_mib, Some(384));
    assert_eq!(grown_b.pending_memory_mib, None);
    assert_eq!(
        guest_mem_total_bytes(&restored).await - initial_guest_bytes,
        384 << 20
    );
    assert_eq!(guest_cgroup_memory_max(&restored).await, "939524096");

    // Touch newly available memory inside Box B via tmpfs write + verify.
    let alloc_ok = shell_output(
        &restored,
        "dd if=/dev/zero of=/dev/shm/ckpt_mem_alloc bs=1M count=64 2>/dev/null && \
         wc -c < /dev/shm/ckpt_mem_alloc && rm -f /dev/shm/ckpt_mem_alloc",
    )
    .await;
    assert_eq!(alloc_ok.trim(), (64u64 << 20).to_string());

    // Shrink Box B back: 896 -> 768 MiB.
    let shrunk_b = restored
        .resize(ResizeOptions {
            memory_mib: Some(768),
            ..Default::default()
        })
        .await
        .expect("shrink restored box memory back to 768 MiB");
    assert_eq!(shrunk_b.memory_mib, Some(768));
    assert_eq!(shrunk_b.plugged_hotplug_memory_mib, Some(256));
    assert_eq!(guest_mem_total_bytes(&restored).await, grown_guest_bytes);
    assert_eq!(guest_cgroup_memory_max(&restored).await, "805306368");

    restored.stop().await.expect("stop restored box");
    source.stop().await.expect("stop source box");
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
async fn full_checkpoint_rebinds_shared_and_user_virtiofs_volumes() {
    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);

    // 1. Pure private SHARED root rebind and bidirectional host/guest isolation.
    let mut options = native_kernel_opts();
    options.cmd = Some(vec![
        "sh".to_string(),
        "-c".to_string(),
        "while [ ! -e /tmp/exit_code ]; do sleep 0.05; done; exit \"$(cat /tmp/exit_code)\""
            .to_string(),
    ]);
    let source = runtime
        .create(options, Some("ckpt-fs-source".to_string()))
        .await
        .expect("create fs source box");
    start_box_or_panic(&home, &source, "fs source box").await;

    let src_shared = home
        .path
        .join("boxes")
        .join(source.id().as_str())
        .join("shared");
    assert!(src_shared.is_dir(), "source shared dir must exist");
    let container_id = single_container_id(&src_shared);
    let src_exit = src_shared
        .join("containers")
        .join(&container_id)
        .join("exit.json");
    assert!(!src_exit.exists(), "source exit.json must not exist yet");
    std::fs::write(src_shared.join("source-only.txt"), "source-fs").expect("write source marker");

    let export_dir = TempDir::new_in("/tmp").expect("create export dir");
    let archive = source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export full checkpoint with private SHARED root");
    let restored = runtime
        .import_box(archive, Some("ckpt-fs-restored".to_string()))
        .await
        .expect("import full checkpoint with private SHARED root");
    start_box_or_panic(&home, &restored, "fs restored box").await;

    let dst_shared = home
        .path
        .join("boxes")
        .join(restored.id().as_str())
        .join("shared");
    assert_ne!(src_shared, dst_shared);
    assert!(dst_shared.is_dir(), "restored shared dir must exist");
    assert!(
        !dst_shared.join("source-only.txt").exists(),
        "source shared dir marker must not leak into restored box"
    );
    std::fs::write(dst_shared.join("restored-only.txt"), "restored-fs")
        .expect("write restored marker");
    assert!(
        !src_shared.join("restored-only.txt").exists(),
        "restored shared dir marker must not appear in source box"
    );

    let dst_exit = dst_shared
        .join("containers")
        .join(&container_id)
        .join("exit.json");
    // Box B guest writes its exit.json through rebound BoxLiteShared (/run/boxlite/shared).
    shell_output(&restored, "printf '42' > /tmp/exit_code").await;
    wait_for_exit_json_code(&dst_exit, 42).await;
    assert!(
        !src_exit.exists(),
        "restored guest write to BoxLiteShared must not touch source shared dir"
    );

    // Box A guest still writes only to its own boxes/{src_id}/shared dir.
    shell_output(&source, "printf '17' > /tmp/exit_code").await;
    wait_for_exit_json_code(&src_exit, 17).await;
    wait_for_exit_json_code(&dst_exit, 42).await;

    restored.stop().await.expect("stop restored fs box");
    source.stop().await.expect("stop source fs box");
    runtime
        .remove(restored.id().as_str(), true)
        .await
        .expect("remove restored fs box");
    runtime
        .remove(source.id().as_str(), true)
        .await
        .expect("remove source fs box");

    // 2. Read-only bind mount (simulating /opt/boxlite/agents): full checkpoint
    //    preserves live process and memory state, keeps the mount readable, and
    //    survives stop/start cold restart.
    let ro_vol_dir = TempDir::new_in("/tmp").expect("create read-only volume dir");
    std::fs::write(ro_vol_dir.path().join("agent.txt"), "agent-ro-v1")
        .expect("write read-only marker");
    let mut ro_vol = VolumeSpec::bind_mount(
        ro_vol_dir.path().to_str().expect("utf-8 ro volume path"),
        "/opt/boxlite/agents",
    );
    ro_vol.read_only = true;
    let mut ro_options = native_kernel_opts();
    ro_options.volumes = vec![ro_vol];
    let ro_source = runtime
        .create(ro_options, Some("ckpt-ro-vol-source".to_string()))
        .await
        .expect("create read-only volume box");
    start_box_or_panic(&home, &ro_source, "read-only volume source box").await;

    assert_eq!(
        shell_output(&ro_source, "cat /opt/boxlite/agents/agent.txt").await,
        "agent-ro-v1"
    );
    let ro_write_check = shell_output(
        &ro_source,
        "if touch /opt/boxlite/agents/should_fail 2>/dev/null; then printf 'writable'; else printf 'readonly'; fi",
    )
    .await;
    assert_eq!(ro_write_check, "readonly");

    let ro_ram_path = "/dev/shm/ckpt_ro_ram_sentinel";
    let ro_ram_val = "ro-ram-state-v1";
    let ro_setup = format!(
        "printf '%s' '{ro_ram_val}' > {ro_ram_path} && \
         sh -c 'echo $$ > {PID_FILE}; i=0; while true; do i=$((i+1)); echo \"$i\" > {TICK_FILE}.tmp && mv {TICK_FILE}.tmp {TICK_FILE}; sleep 0.2; done' \
         </dev/null >/dev/null 2>&1 &"
    );
    shell_output(&ro_source, &ro_setup).await;
    let ro_wait = format!(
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
    let ro_snapshot_state = shell_output(&ro_source, &ro_wait).await;
    let mut ro_parts = ro_snapshot_state.split_whitespace();
    let ro_pid: u64 = ro_parts
        .next()
        .expect("ro worker pid")
        .parse()
        .expect("parse ro worker pid");
    let ro_tick_before: u64 = ro_parts
        .next()
        .expect("ro worker tick")
        .parse()
        .expect("parse ro worker tick");

    let ro_archive = ro_source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export full checkpoint with read-only bind mount");
    let ro_restored = runtime
        .import_box(ro_archive, Some("ckpt-ro-vol-restored".to_string()))
        .await
        .expect("import full checkpoint with read-only bind mount");
    start_box_or_panic(&home, &ro_restored, "read-only volume restored box").await;

    let ro_state = shell_output(&ro_restored, &worker_liveness_script(ro_pid)).await;
    assert_ne!(ro_state.trim(), "Z", "restored ro worker must stay alive");
    assert_eq!(
        shell_output(&ro_restored, &format!("cat {ro_ram_path}")).await,
        ro_ram_val
    );
    let ro_tick_base: u64 = shell_output(&ro_restored, &format!("cat {TICK_FILE}"))
        .await
        .trim()
        .parse()
        .expect("parse ro post-restore tick baseline");
    assert!(
        ro_tick_base >= ro_tick_before,
        "expected ro tick baseline >= {ro_tick_before}, got {ro_tick_base}"
    );
    let ro_tick_after: u64 = shell_output(
        &ro_restored,
        &format!(
            "i=0; while [ \"$i\" -lt 50 ]; do \
               tick=$(cat {TICK_FILE}); \
               if [ \"$tick\" -gt {ro_tick_base} ]; then printf '%s' \"$tick\"; exit 0; fi; \
               i=$((i+1)); sleep 0.1; \
             done; \
             exit 1"
        ),
    )
    .await
    .trim()
    .parse()
    .expect("parse ro tick after restore");
    assert!(
        ro_tick_after > ro_tick_base,
        "expected ro worker tick to advance past {ro_tick_base}, got {ro_tick_after}"
    );
    assert_eq!(
        shell_output(&ro_restored, "cat /opt/boxlite/agents/agent.txt").await,
        "agent-ro-v1"
    );
    let ro_restored_write_check = shell_output(
        &ro_restored,
        "if touch /opt/boxlite/agents/write-check 2>/dev/null; then printf 'writable'; else printf 'readonly'; fi",
    )
    .await;
    assert_eq!(
        ro_restored_write_check, "readonly",
        "restored ro mount must remain read-only"
    );

    // Cold restart on the restored box keeps the read-only mount readable and
    // non-writable. A spent handle cannot boot another VM, so look up a fresh
    // handle after stop.
    let ro_restored_id = ro_restored.id().to_string();
    ro_restored.stop().await.expect("stop restored ro box");
    drop(ro_restored);
    let ro_restarted = runtime
        .get(&ro_restored_id)
        .await
        .expect("lookup restored ro box")
        .expect("restored ro box exists");
    start_box_or_panic(&home, &ro_restarted, "read-only volume cold restart").await;
    assert_eq!(
        shell_output(&ro_restarted, "cat /opt/boxlite/agents/agent.txt").await,
        "agent-ro-v1"
    );
    let ro_restarted_write_check = shell_output(
        &ro_restarted,
        "if touch /opt/boxlite/agents/write-check 2>/dev/null; then printf 'writable'; else printf 'readonly'; fi",
    )
    .await;
    assert_eq!(
        ro_restarted_write_check, "readonly",
        "cold-restarted ro mount must remain read-only"
    );

    ro_restarted
        .stop()
        .await
        .expect("stop cold-restarted ro box");
    ro_source.stop().await.expect("stop source ro box");
    runtime
        .remove(&ro_restored_id, true)
        .await
        .expect("remove restored ro box");
    runtime
        .remove(ro_source.id().as_str(), true)
        .await
        .expect("remove source ro box");

    // 3. Writable bind mount with a host-deleted file before restore: snapshot
    //    restore succeeds, untouched files stay readable, path lookup returns
    //    ESTALE/ENOENT, open-fd read returns ESTALE, and the VM remains healthy.
    let rw_vol_dir = TempDir::new_in("/tmp").expect("create writable volume dir");
    std::fs::write(rw_vol_dir.path().join("keep.txt"), "keep-from-host").expect("write keep.txt");
    let vanish_path = rw_vol_dir.path().join("vanish.txt");
    std::fs::write(&vanish_path, "vanish-from-host").expect("write vanish.txt");
    let mut rw_options = native_kernel_opts();
    rw_options.volumes = vec![VolumeSpec::bind_mount(
        rw_vol_dir.path().to_str().expect("utf-8 rw volume path"),
        "/mnt/rwvol",
    )];
    let rw_source = runtime
        .create(rw_options, Some("ckpt-rw-vol-source".to_string()))
        .await
        .expect("create writable volume box");
    start_box_or_panic(&home, &rw_source, "writable volume source box").await;

    // Prove the mount is writable while leaving vanish.txt unread so its page
    // cache stays empty when the holder reads through the open fd after restore.
    shell_output(
        &rw_source,
        "printf 'guest-write-ok' > /mnt/rwvol/guest_ok.txt && sync",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(rw_vol_dir.path().join("guest_ok.txt"))
            .expect("read guest_ok.txt on host"),
        "guest-write-ok"
    );
    shell_output(
        &rw_source,
        "sh -c 'exec 3</mnt/rwvol/vanish.txt; echo $$ > /tmp/vanish_holder_pid; \
                while [ ! -e /tmp/probe_vanish ]; do sleep 0.05; done; \
                if cat <&3 >/tmp/vanish_fd_out 2>/tmp/vanish_fd_err; then \
                  echo 0 > /tmp/vanish_fd_rc; \
                else \
                  echo $? > /tmp/vanish_fd_rc; \
                fi; \
                while true; do sleep 0.2; done' \
         </dev/null >/dev/null 2>&1 &",
    )
    .await;
    let holder_pid: u64 = shell_output(
        &rw_source,
        "i=0; while [ \"$i\" -lt 50 ]; do \
           if [ -s /tmp/vanish_holder_pid ]; then \
             pid=$(cat /tmp/vanish_holder_pid); \
             if [ -e \"/proc/$pid/fd/3\" ]; then printf '%s' \"$pid\"; exit 0; fi; \
           fi; \
           i=$((i+1)); sleep 0.1; \
         done; \
         exit 1",
    )
    .await
    .trim()
    .parse()
    .expect("parse vanish holder pid");

    let rw_archive = rw_source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export full checkpoint with writable bind mount");
    std::fs::remove_file(&vanish_path).expect("remove vanish.txt on host before restore");

    let rw_restored = runtime
        .import_box(rw_archive, Some("ckpt-rw-vol-restored".to_string()))
        .await
        .expect("import full checkpoint with deleted file on writable bind mount");
    start_box_or_panic(&home, &rw_restored, "writable volume restored box").await;

    assert_eq!(
        shell_output(&rw_restored, "cat /mnt/rwvol/keep.txt").await,
        "keep-from-host"
    );
    assert_eq!(
        shell_output(&rw_restored, "cat /mnt/rwvol/guest_ok.txt").await,
        "guest-write-ok"
    );

    let vanish_path_probe = shell_output(
        &rw_restored,
        "out=$(cat /mnt/rwvol/vanish.txt 2>&1); rc=$?; printf 'rc=%d err=%s' \"$rc\" \"$out\"",
    )
    .await;
    assert!(
        !vanish_path_probe.starts_with("rc=0 ")
            && (vanish_path_probe.contains("Stale file handle")
                || vanish_path_probe.contains("No such file or directory")),
        "expected ESTALE/ENOENT reading deleted vanish.txt by path, got: {vanish_path_probe:?}"
    );

    shell_output(&rw_restored, "touch /tmp/probe_vanish").await;
    let vanish_fd_probe = shell_output(
        &rw_restored,
        "i=0; while [ \"$i\" -lt 50 ]; do \
           if [ -s /tmp/vanish_fd_rc ]; then \
             printf 'rc=%s err=%s' \"$(cat /tmp/vanish_fd_rc)\" \"$(cat /tmp/vanish_fd_err)\"; \
             exit 0; \
           fi; \
           i=$((i+1)); sleep 0.1; \
         done; \
         exit 1",
    )
    .await;
    assert!(
        !vanish_fd_probe.starts_with("rc=0 ") && vanish_fd_probe.contains("Stale file handle"),
        "expected ESTALE reading deleted vanish.txt through fd {holder_pid}/3, got: {vanish_fd_probe:?}"
    );
    assert_eq!(
        shell_output(&rw_restored, "printf 'healthy'").await,
        "healthy"
    );

    rw_restored.stop().await.expect("stop restored rw box");
    rw_source.stop().await.expect("stop source rw box");
    runtime
        .remove(rw_restored.id().as_str(), true)
        .await
        .expect("remove restored rw box");
    runtime
        .remove(rw_source.id().as_str(), true)
        .await
        .expect("remove source rw box");
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn full_checkpoint_network_roundtrips_with_fresh_gvproxy_after_source_removed() {
    restore_network_after_removal(false).await;
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn full_checkpoint_network_preserves_hot_denial_until_explicit_clear() {
    restore_network_after_removal(true).await;
}

async fn restore_network_after_removal(deny: bool) {
    use boxlite::runtime::options::OutboundNetworkConfig;

    let home = PerTestBoxHome::isolated();
    let runtime = native_runtime(&home);

    // Offline host echo server reachable from guest via gvproxy HOST_IP (192.168.127.254).
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral host listener");
    let host_port = listener.local_addr().expect("listener local addr").port();
    let echo_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut line = String::new();
                let mut reader = BufReader::new(reader);
                if reader.read_line(&mut line).await.is_ok() {
                    let reply = format!("host-ack:{}\n", line.trim());
                    let _ = writer.write_all(reply.as_bytes()).await;
                    let _ = writer.flush().await;
                    let _ = writer.shutdown().await;
                }
            });
        }
    });

    let mut options = native_kernel_opts();
    options.network = NetworkSpec::Enabled {
        allow_net: Vec::new(),
    };
    options.ports = vec![PortSpec {
        host_port: None,
        guest_port: 18080,
        protocol: PortProtocol::Tcp,
        host_ip: Some("127.0.0.1".to_string()),
    }];
    let source = runtime
        .create(options, Some("ckpt-net-source".to_string()))
        .await
        .expect("create net source box");
    let src_id = source.id().as_str().to_owned();
    start_box_or_panic(&home, &source, "net source box").await;

    // Start an offline TCP responder inside Box A and verify both directions.
    shell_output(
        &source,
        "printf 'box-a' > /tmp/net_tag && \
         sh -c 'while true; do (printf \"guest-ok:%s\\n\" \"$(cat /tmp/net_tag)\"; sleep 0.2) | nc -l -p 18080 >/dev/null 2>&1; done' \
         </dev/null >/dev/null 2>&1 &",
    )
    .await;
    let host_port_a = published_tcp_port(&source).await;
    assert_eq!(
        read_tcp_line_with_retry(host_port_a, "guest-ok:box-a", Duration::from_secs(10)).await,
        "guest-ok:box-a"
    );
    let out_a = shell_output(
        &source,
        &format!("(printf 'hello-box-a\\n'; sleep 0.5) | nc -w 5 192.168.127.254 {host_port}"),
    )
    .await;
    assert_eq!(out_a.trim(), "host-ack:hello-box-a");
    let rule = format!("192.168.127.254:{host_port}");
    let blocked_probe =
        format!("(printf 'probe\\n'; sleep 0.5) | nc -w 2 192.168.127.254 {host_port} || true");
    if deny {
        source
            .network()
            .update_outbound(OutboundNetworkConfig {
                deny_net: Some(vec![rule.clone()]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(shell_output(&source, &blocked_probe).await.is_empty());
    }

    // Export full checkpoint, then stop and completely remove Box A before starting Box B.
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");
    let archive = source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export full checkpoint with virtio-net");
    source.stop().await.expect("stop source net box");
    runtime
        .remove(&src_id, true)
        .await
        .expect("remove source net box");
    assert!(
        runtime
            .get_info(&src_id)
            .await
            .expect("query removed source box")
            .is_none()
    );

    // Import and start Box B with a brand-new gvproxy instance.
    let restored = runtime
        .import_box(archive, Some("ckpt-net-restored".to_string()))
        .await
        .expect("import full checkpoint with virtio-net");
    start_box_or_panic(&home, &restored, "net restored box").await;

    if deny {
        let reopened = runtime.get(restored.id().as_str()).await.unwrap().unwrap();
        assert_eq!(
            reopened
                .info()
                .await
                .unwrap()
                .network
                .unwrap()
                .outbound
                .deny_net,
            Some(vec![rule])
        );
        assert!(shell_output(&reopened, &blocked_probe).await.is_empty());
        reopened
            .network()
            .update_outbound(OutboundNetworkConfig {
                deny_net: Some(vec![]),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    shell_output(&restored, "printf 'box-b' > /tmp/net_tag").await;
    let out_b = shell_output(
        &restored,
        &format!("(printf 'hello-box-b\\n'; sleep 0.5) | nc -w 5 192.168.127.254 {host_port}"),
    )
    .await;
    assert_eq!(out_b.trim(), "host-ack:hello-box-b");

    let host_port_b = published_tcp_port(&restored).await;
    assert_eq!(
        read_tcp_line_with_retry(host_port_b, "guest-ok:box-b", Duration::from_secs(10)).await,
        "guest-ok:box-b"
    );

    restored.stop().await.expect("stop restored net box");
    runtime
        .remove(restored.id().as_str(), true)
        .await
        .expect("remove restored net box");
    echo_task.abort();
}
