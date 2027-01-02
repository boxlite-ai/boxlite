//! End-to-end nested KVM through the native shim, guest and OCI workload.
#![cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]

use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder, nested_virtualization};
use boxlite::runtime::options::{BoxliteOptions, NetworkSpec, RootfsSpec};
use boxlite::{
    BoxCommand, BoxStatus, BoxliteError, BoxliteRuntime, ExecutionInfo, ExportOptions,
    FullCheckpointManifest, LiteBox, VmmKind,
};
use boxlite_hypervisor::{
    MAX_NESTED_STATE_BYTES, NESTED_STATE_FLAG_GUEST_MODE, NESTED_STATE_FORMAT_SVM,
    NESTED_STATE_FORMAT_VMX, NESTED_STATE_HEADER_BYTES, NESTED_STATE_VMCS_BYTES,
};
use boxlite_test_utils::home::PerTestBoxHome;
use futures::StreamExt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

// Mirrors `src/vmm/src/snapshot/image.rs`.
const SNAPSHOT_MAGIC: &[u8; 8] = b"BXLVMST1";
const SNAPSHOT_VERSION_V5: u32 = 5;
const SNAPSHOT_VERSION_V6: u32 = 6;
const SNAPSHOT_HEADER_LEN: usize = 32;
const EXPECTED_VCPUS: usize = 2;

fn nested_runtime(home: &PerTestBoxHome) -> BoxliteRuntime {
    RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::CustomKernel)
    .enable(ExperimentalFeature::NestedVirtualization)
    .build()
    .unwrap()
}

fn nested_box_options(jailer_enabled: bool) -> boxlite::BoxOptions {
    let mut options = boxlite::BoxOptions {
        rootfs: RootfsSpec::RootfsPath(std::env::var("NESTED_BUNDLE").unwrap()),
        network: NetworkSpec::Disabled,
        cpus: Some(EXPECTED_VCPUS as f64),
        memory_mib: Some(768),
        auto_delete: Some(0),
        ..Default::default()
    };
    options.advanced.security.jailer_enabled = jailer_enabled;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(std::env::var_os("VMM_KERNEL").unwrap()).with_format(KernelFormat::Elf),
    );
    options.advanced.vmm = Some(VmmKind::Native);
    nested_virtualization::configure(&mut options);
    options
}

fn read_console_log(home: &PerTestBoxHome, bx: &LiteBox) -> String {
    let log = home
        .path
        .join("boxes")
        .join(bx.id().as_str())
        .join("logs/console.log");
    std::fs::read_to_string(log).unwrap_or_default()
}

async fn start_or_panic(home: &PerTestBoxHome, bx: &LiteBox, label: &str) {
    if let Err(err) = bx.start().await {
        panic!(
            "start {label} failed: {err:?}\n{}",
            read_console_log(home, bx)
        );
    }
    assert_eq!(
        bx.info().await.expect("get box info").status,
        BoxStatus::Running
    );
}

async fn assert_nested_linux_works(bx: &LiteBox) {
    let output = run(bx, BoxCommand::new("/probe").args(["on"])).await;
    assert!(output.contains("KVM_RUN exit=5"), "{output}");
    let serial = run(bx, BoxCommand::new("/child")).await;
    assert!(serial.contains("BOXLITE_L2_LINUX_READY cpus=2"), "{serial}");
}

async fn capture_session(bx: &LiteBox, execution_id: &str) -> ExecutionInfo {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let live = bx.executions().list().await.expect("list executions");
        if let Some(info) = live
            .into_iter()
            .find(|info| info.execution_id == execution_id)
        {
            return info;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for execution {execution_id} in live inventory"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn capture_main_and_marker_sessions(
    bx: &LiteBox,
    marker_id: &str,
) -> (ExecutionInfo, ExecutionInfo) {
    let live = bx.executions().list().await.expect("list executions");
    let main = live
        .into_iter()
        .find(|info| info.is_main_session)
        .expect("main session must be discoverable");
    let marker = capture_session(bx, marker_id).await;
    assert!(!marker.is_main_session);
    assert_eq!(marker.argv, ["/probe", "idle"]);
    (main, marker)
}

async fn assert_sessions_preserved(
    bx: &LiteBox,
    expected_main: &ExecutionInfo,
    expected_marker: &ExecutionInfo,
) {
    let live = bx.executions().list().await.expect("list executions");
    let main = live
        .iter()
        .find(|info| info.execution_id == expected_main.execution_id)
        .expect("main session missing after restore");
    assert!(main.is_main_session);
    assert_eq!(main.started_at, expected_main.started_at);

    let marker = live
        .iter()
        .find(|info| info.execution_id == expected_marker.execution_id)
        .expect("marker session missing after restore");
    assert!(!marker.is_main_session);
    assert_eq!(marker.argv, expected_marker.argv);
    assert_eq!(marker.started_at, expected_marker.started_at);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NestedStateSummary {
    flags: u16,
    format: u16,
    len: usize,
}

fn read_archive_manifest_and_state(archive_path: &Path) -> (FullCheckpointManifest, Vec<u8>) {
    let file = std::fs::File::open(archive_path).expect("open exported archive");
    let decoder = zstd::Decoder::new(file).expect("create zstd decoder");
    let mut archive = tar::Archive::new(decoder);
    let mut manifest = None;
    let mut state = None;

    for entry in archive.entries().expect("read tar entries") {
        let mut entry = entry.expect("read tar entry");
        let path = entry.path().expect("entry path").into_owned();
        if path == Path::new("manifest.json") {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read manifest.json");
            manifest = Some(
                FullCheckpointManifest::from_json_slice(&bytes)
                    .expect("parse full checkpoint manifest"),
            );
        } else if path == Path::new("state") {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read state member");
            state = Some(bytes);
        }
        if manifest.is_some() && state.is_some() {
            break;
        }
    }

    let manifest = manifest.expect("archive missing manifest.json");
    let state = state.expect("archive missing state member");
    (manifest, state)
}

fn decode_postcard_u64(mut bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = rest;
        if shift >= u64::BITS || (shift == u64::BITS - 1 && byte & 0x7f > 1) {
            return None;
        }
        let low = u64::from(byte & 0x7f);
        value |= low.checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some((value, bytes));
        }
        shift += 7;
    }
    None
}

fn decode_postcard_usize(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (value, rest) = decode_postcard_u64(bytes)?;
    Some((usize::try_from(value).ok()?, rest))
}

fn parse_nested_states(
    bytes: &[u8],
    expected_count: usize,
) -> Option<(Vec<NestedStateSummary>, &[u8])> {
    let (count, mut tail) = decode_postcard_usize(bytes)?;
    if count != expected_count {
        return None;
    }
    let mut states = Vec::with_capacity(count);
    for _ in 0..count {
        let (len, rest) = decode_postcard_usize(tail)?;
        if !(NESTED_STATE_HEADER_BYTES..=MAX_NESTED_STATE_BYTES).contains(&len) || rest.len() < len
        {
            return None;
        }
        let (raw, next) = rest.split_at(len);
        let flags = u16::from_le_bytes([raw[0], raw[1]]);
        let format = u16::from_le_bytes([raw[2], raw[3]]);
        let header_size = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        if header_size != len
            || !matches!(format, NESTED_STATE_FORMAT_VMX | NESTED_STATE_FORMAT_SVM)
        {
            return None;
        }
        if flags & NESTED_STATE_FLAG_GUEST_MODE != 0
            && len < NESTED_STATE_HEADER_BYTES + NESTED_STATE_VMCS_BYTES
        {
            return None;
        }
        states.push(NestedStateSummary { flags, format, len });
        tail = next;
    }
    Some((states, tail))
}

fn parse_ssp_states_tail(bytes: &[u8], expected_count: usize) -> Option<Vec<Option<u64>>> {
    let (count, mut tail) = decode_postcard_usize(bytes)?;
    if count != expected_count {
        return None;
    }
    let mut ssps = Vec::with_capacity(count);
    for _ in 0..count {
        let (&tag, rest) = tail.split_first()?;
        match tag {
            0 => {
                ssps.push(None);
                tail = rest;
            }
            1 => {
                let (ssp, rest) = decode_postcard_u64(rest)?;
                ssps.push(Some(ssp));
                tail = rest;
            }
            _ => return None,
        }
    }
    tail.is_empty().then_some(ssps)
}

fn host_supports_shstk_snapshot() -> bool {
    boxlite_hypervisor::KvmVm::new()
        .expect("open KVM to query SHSTK snapshot support")
        .supports_shstk_snapshot()
}

fn assert_nested_archive(archive_path: &Path) -> Vec<NestedStateSummary> {
    let expected_version = if host_supports_shstk_snapshot() {
        SNAPSHOT_VERSION_V6
    } else {
        SNAPSHOT_VERSION_V5
    };
    let (manifest, state) = read_archive_manifest_and_state(archive_path);
    assert!(
        manifest.box_options.advanced.nested_virtualization,
        "exported manifest must preserve nested_virtualization=true"
    );
    assert!(
        state.len() > SNAPSHOT_HEADER_LEN,
        "state member too short: {}",
        state.len()
    );
    assert_eq!(&state[..8], SNAPSHOT_MAGIC, "unexpected snapshot magic");
    let version = u32::from_le_bytes(state[8..12].try_into().unwrap());
    let vcpus = u32::from_le_bytes(state[12..16].try_into().unwrap()) as usize;
    let ram_len = u64::from_le_bytes(state[16..24].try_into().unwrap());
    let machine_len = u64::from_le_bytes(state[24..32].try_into().unwrap()) as usize;
    assert_eq!(
        version, expected_version,
        "expected snapshot version {expected_version}"
    );
    assert_eq!(vcpus, EXPECTED_VCPUS, "unexpected snapshot vCPU count");
    assert!(ram_len > 0, "snapshot RAM length must be non-zero");
    assert_eq!(
        machine_len,
        state.len() - SNAPSHOT_HEADER_LEN,
        "snapshot machine_len must match state payload"
    );

    let (ssp_max, ssp_min) = if expected_version == SNAPSHOT_VERSION_V6 {
        (1 + vcpus * 11, 1 + vcpus)
    } else {
        (0, 0)
    };
    let max_tail = vcpus * (MAX_NESTED_STATE_BYTES + 4) + 4 + ssp_max;
    let min_tail = vcpus * (NESTED_STATE_HEADER_BYTES + 2) + 1 + ssp_min;
    let search_floor = state
        .len()
        .saturating_sub(max_tail)
        .max(SNAPSHOT_HEADER_LEN);
    let search_ceil = state.len().saturating_sub(min_tail);
    let (states, ssps) = (search_floor..=search_ceil)
        .rev()
        .find_map(|start| {
            let (states, tail) = parse_nested_states(&state[start..], vcpus)?;
            match expected_version {
                SNAPSHOT_VERSION_V5 => tail.is_empty().then_some((states, None)),
                SNAPSHOT_VERSION_V6 => {
                    let ssps = parse_ssp_states_tail(tail, vcpus)?;
                    Some((states, Some(ssps)))
                }
                _ => None,
            }
        })
        .expect("nested snapshot state must end with valid nested_states records");
    if let Some(ssps) = ssps {
        assert!(
            ssps.iter().all(Option::is_some),
            "V6 nested snapshot must record guest SSP for every vCPU: {ssps:?}"
        );
    }
    let format = states[0].format;
    assert!(
        states.iter().all(|s| s.format == format),
        "all vCPUs must share the same nested state format: {states:?}"
    );
    states
}

fn box_cgroup_procs_path(box_id: &str) -> PathBuf {
    // SAFETY: `getuid()` has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let base = if uid == 0 {
        PathBuf::from("/sys/fs/cgroup")
    } else {
        let user_base = PathBuf::from(format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
        ));
        if user_base.exists() {
            user_base
        } else {
            PathBuf::from("/sys/fs/cgroup")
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

async fn wait_for_cgroup_cleanup(box_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if read_cgroup_procs(box_id).is_none_or(|p| p.trim().is_empty()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cgroup.procs for box {box_id} remained non-empty after stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[ignore = "requires nested KVM, run make test:integration:vmm:nested"]
async fn nested_virtualization_runs_a_child_vcpu() {
    let home = PerTestBoxHome::isolated();
    let runtime = nested_runtime(&home);
    let mut boxes = vec![];
    for mode in ["off", "on"] {
        let mut options = boxlite::BoxOptions {
            rootfs: RootfsSpec::RootfsPath(std::env::var("NESTED_BUNDLE").unwrap()),
            network: NetworkSpec::Disabled,
            cpus: Some(EXPECTED_VCPUS as f64),
            memory_mib: Some(768),
            auto_delete: Some(0),
            ..Default::default()
        };
        custom_kernel::configure(
            &mut options,
            KernelOptions::new(std::env::var_os("VMM_KERNEL").unwrap())
                .with_format(KernelFormat::Elf),
        );
        options.advanced.vmm = Some(VmmKind::Native);
        if mode == "on" {
            nested_virtualization::configure(&mut options);
        }
        let bx = runtime.create(options, None).await.unwrap();
        start_or_panic(&home, &bx, mode).await;
        boxes.push((mode, bx));
    }
    for round in 0..2 {
        for (mode, bx) in &mut boxes {
            let output = run(bx, BoxCommand::new("/probe").args([*mode])).await;
            if *mode == "on" {
                assert!(output.contains("KVM_RUN exit=5"));
                let serial = run(bx, BoxCommand::new("/child")).await;
                assert!(serial.contains("BOXLITE_L2_LINUX_READY cpus=2"), "{serial}");
                if round == 0 {
                    let id = bx.id().to_string();
                    bx.stop().await.unwrap();
                    *bx = runtime.get(&id).await.unwrap().unwrap();
                    bx.start().await.unwrap();
                }
            }
        }
    }
    for (_, bx) in boxes {
        bx.stop().await.unwrap();
        runtime.remove(bx.id().as_str(), true).await.unwrap();
    }
}

async fn run(bx: &LiteBox, command: BoxCommand) -> String {
    let mut exec = bx.exec(command).await.unwrap();
    let mut output = String::new();
    let mut stdout = exec.stdout().unwrap();
    while let Some(chunk) = stdout.next().await {
        output.push_str(&chunk);
    }
    println!("{output}");
    assert_eq!(exec.wait().await.unwrap().exit_code, 0, "{output}");
    output
}

#[tokio::test]
#[ignore = "requires nested KVM, run make test:integration:vmm:nested"]
async fn nested_virtualization_full_checkpoint_roundtrips_twice_unjailed() {
    let home = PerTestBoxHome::isolated();
    let runtime = nested_runtime(&home);
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");

    // 1. Boot Box A, exercise VMXON/SVM and L2 Linux, and record live L1 memory sessions.
    let source = runtime
        .create(nested_box_options(false), Some("nested-ckpt-a".to_string()))
        .await
        .expect("create nested source box");
    let source_id = source.id().to_string();
    start_or_panic(&home, &source, "nested source box").await;
    assert_nested_linux_works(&source).await;

    let marker_exec = source
        .exec(BoxCommand::new("/probe").args(["idle"]))
        .await
        .expect("start marker process in L1");
    let marker_id = marker_exec.id().clone();
    let (main_session, marker_session) =
        capture_main_and_marker_sessions(&source, &marker_id).await;

    // 2. First export -> stop/remove Box A -> import & start Box B.
    let first_archive = source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export first nested full checkpoint");
    let first_nested = assert_nested_archive(first_archive.path());
    drop(marker_exec);
    source.stop().await.expect("stop nested source box");
    runtime
        .remove(&source_id, true)
        .await
        .expect("remove nested source box");
    assert!(
        runtime
            .get_info(&source_id)
            .await
            .expect("query removed source box")
            .is_none()
    );

    let restored_b = runtime
        .import_box(first_archive, Some("nested-ckpt-b".to_string()))
        .await
        .expect("import first nested full checkpoint");
    let restored_b_id = restored_b.id().to_string();
    assert_ne!(restored_b_id, source_id);
    start_or_panic(&home, &restored_b, "nested restored box B").await;
    assert_sessions_preserved(&restored_b, &main_session, &marker_session).await;
    assert_nested_linux_works(&restored_b).await;

    // 3. Second export from restored Box B -> stop/remove Box B -> import & start Box C.
    let second_archive = restored_b
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export second nested full checkpoint");
    let second_nested = assert_nested_archive(second_archive.path());
    assert_eq!(second_nested[0].format, first_nested[0].format);
    restored_b.stop().await.expect("stop nested restored box B");
    runtime
        .remove(&restored_b_id, true)
        .await
        .expect("remove nested restored box B");
    assert!(
        runtime
            .get_info(&restored_b_id)
            .await
            .expect("query removed box B")
            .is_none()
    );

    let restored_c = runtime
        .import_box(second_archive, Some("nested-ckpt-c".to_string()))
        .await
        .expect("import second nested full checkpoint");
    let restored_c_id = restored_c.id().to_string();
    assert_ne!(restored_c_id, restored_b_id);
    start_or_panic(&home, &restored_c, "nested restored box C").await;
    assert_sessions_preserved(&restored_c, &main_session, &marker_session).await;
    assert_nested_linux_works(&restored_c).await;

    restored_c.stop().await.expect("stop nested restored box C");
    runtime
        .remove(&restored_c_id, true)
        .await
        .expect("remove nested restored box C");
}

#[tokio::test]
#[ignore = "requires nested KVM, cgroup v2, user namespaces; run make test:integration:vmm:nested"]
async fn nested_virtualization_jailed_full_checkpoint_restore() {
    let home = PerTestBoxHome::isolated();
    let runtime = nested_runtime(&home);
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");

    let source = runtime
        .create(
            nested_box_options(true),
            Some("nested-jailed-src".to_string()),
        )
        .await
        .expect("create jailed nested source box");
    let source_id = source.id().to_string();
    start_or_panic(&home, &source, "jailed nested source box").await;
    assert_nested_linux_works(&source).await;

    let marker_exec = source
        .exec(BoxCommand::new("/probe").args(["idle"]))
        .await
        .expect("start marker process in jailed L1");
    let marker_id = marker_exec.id().clone();
    let (main_session, marker_session) =
        capture_main_and_marker_sessions(&source, &marker_id).await;

    let archive = source
        .export(ExportOptions::full(), export_dir.path())
        .await
        .expect("export jailed nested full checkpoint");
    assert_nested_archive(archive.path());
    drop(marker_exec);
    source.stop().await.expect("stop jailed nested source box");
    wait_for_cgroup_cleanup(&source_id).await;
    runtime
        .remove(&source_id, true)
        .await
        .expect("remove jailed nested source box");

    let restored = runtime
        .import_box(archive, Some("nested-jailed-dst".to_string()))
        .await
        .expect("import jailed nested full checkpoint");
    let restored_id = restored.id().to_string();
    assert_ne!(restored_id, source_id);
    start_or_panic(&home, &restored, "jailed nested restored box").await;

    let procs = read_cgroup_procs(&restored_id)
        .expect("jailed restored nested box must have a cgroup.procs while running");
    assert!(
        !procs.trim().is_empty(),
        "jailed restored nested box cgroup.procs must be non-empty while running"
    );

    assert_sessions_preserved(&restored, &main_session, &marker_session).await;
    assert_nested_linux_works(&restored).await;

    restored
        .stop()
        .await
        .expect("stop jailed nested restored box");
    wait_for_cgroup_cleanup(&restored_id).await;
    runtime
        .remove(&restored_id, true)
        .await
        .expect("remove jailed nested restored box");
}

#[tokio::test]
#[ignore = "requires nested KVM, run make test:integration:vmm:nested"]
async fn nested_virtualization_exports_and_restores_active_l2_guest() {
    let home = PerTestBoxHome::isolated();
    let runtime = nested_runtime(&home);
    let export_dir = TempDir::new_in("/tmp").expect("create export dir");

    let source = runtime
        .create(
            nested_box_options(false),
            Some("nested-active-l2-src".to_string()),
        )
        .await
        .expect("create nested active-L2 source box");
    let source_id = source.id().to_string();
    start_or_panic(&home, &source, "nested active-L2 source box").await;
    let probe = run(&source, BoxCommand::new("/probe").args(["on"])).await;
    assert!(probe.contains("KVM_RUN exit=5"), "{probe}");

    // `/child` exits immediately after L2 prints readiness and reboots, so stagger
    // export timing until the captured nested snapshot state actually has GUEST_MODE=1.
    let mut captured = None;
    for delay_ms in [100_u64, 250, 500, 800, 1200] {
        let marker_path = format!("/tmp/l2-ready-{delay_ms}.marker");
        let marker_token = format!("BOXLITE_L2_LINUX_READY cpus=2 delay={delay_ms}");
        let mut child = source
            .exec(BoxCommand::new("/child").args([&marker_path, &marker_token]))
            .await
            .expect("spawn /child in L1");
        let child_id = child.id().clone();
        let mut stdout = child.stdout().expect("child stdout");
        let drain = tokio::spawn(async move {
            let mut output = String::new();
            while let Some(chunk) = stdout.next().await {
                output.push_str(&chunk);
            }
            output
        });

        let attempt_dir = export_dir.path().join(format!("attempt-{delay_ms}"));
        std::fs::create_dir(&attempt_dir).expect("create attempt export dir");
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let archive = source
            .export(ExportOptions::full(), &attempt_dir)
            .await
            .expect("export full checkpoint during active L2");

        let serial = tokio::time::timeout(Duration::from_secs(35), drain)
            .await
            .expect("timed out draining source /child stdout after resume")
            .expect("join child stdout drain");
        let exit = tokio::time::timeout(Duration::from_secs(35), child.wait())
            .await
            .expect("timed out waiting for source /child after resume")
            .expect("wait for source /child");
        assert_eq!(exit.exit_code, 0, "source /child failed: {serial}");
        assert!(
            serial.contains("BOXLITE_L2_LINUX_READY cpus=2"),
            "source /child missing readiness marker: {serial}"
        );

        let nested_states = assert_nested_archive(archive.path());
        for (vcpu, state) in nested_states.iter().enumerate() {
            println!(
                "delay={delay_ms}ms vcpu={vcpu} format={} flags={:#x} len={}",
                state.format, state.flags, state.len
            );
        }
        if nested_states
            .iter()
            .any(|s| s.flags & NESTED_STATE_FLAG_GUEST_MODE != 0)
        {
            captured = Some((archive, child_id, marker_path, marker_token));
            break;
        }
        std::fs::remove_dir_all(&attempt_dir).expect("remove non-GUEST_MODE attempt archive");
    }

    let (archive, child_id, captured_marker_path, captured_marker_token) =
        captured.expect("failed to capture a nested snapshot with NESTED_STATE_FLAG_GUEST_MODE");

    source
        .stop()
        .await
        .expect("stop nested active-L2 source box");
    runtime
        .remove(&source_id, true)
        .await
        .expect("remove nested active-L2 source box");

    let restored = runtime
        .import_box(archive, Some("nested-active-l2-dst".to_string()))
        .await
        .expect("import active-L2 full checkpoint");
    let restored_id = restored.id().to_string();
    start_or_panic(&home, &restored, "nested active-L2 restored box").await;

    // Wait for the in-flight `/child` captured at GUEST_MODE=1 to finish if it is
    // still running, so the follow-up `/child` cannot race on `/tmp/init.cpio`.
    match restored.executions().get(&child_id).await {
        Ok(in_flight) => {
            let exit = tokio::time::timeout(Duration::from_secs(35), in_flight.wait())
                .await
                .expect("timed out waiting for restored in-flight /child")
                .expect("wait for restored in-flight /child");
            assert_eq!(exit.exit_code, 0, "restored in-flight /child failed");
        }
        Err(BoxliteError::NotFound(_)) => {}
        Err(err) => panic!("unexpected error inspecting in-flight /child {child_id}: {err}"),
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while restored
        .executions()
        .list()
        .await
        .expect("list executions on restored box")
        .iter()
        .any(|info| info.execution_id == child_id)
    {
        assert!(
            Instant::now() < deadline,
            "in-flight /child {child_id} remained live after exit"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Always verify the unique completion marker written after L2 exited with
    // readiness, whether `get()` returned a live handle or already hit NotFound.
    let marker = run(
        &restored,
        BoxCommand::new("/probe").args(["cat", &captured_marker_path]),
    )
    .await;
    assert!(
        marker.contains(&captured_marker_token),
        "restored in-flight /child missing completion marker {captured_marker_token:?} at {captured_marker_path}: {marker}"
    );

    assert_nested_linux_works(&restored).await;

    restored
        .stop()
        .await
        .expect("stop nested active-L2 restored box");
    runtime
        .remove(&restored_id, true)
        .await
        .expect("remove nested active-L2 restored box");
}
