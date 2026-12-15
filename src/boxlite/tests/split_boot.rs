//! Integration tests for two-phase VM boot (`boot_vm` -> `start_container`).
//!
//! Covers:
//! 1. Happy path two-phase lifecycle, state transitions, and outbound activation.
//! 2. Backward-compatible `start()` from `BoxStatus::VmReady`.
//! 3. Stage 2 `ContainerStartOptions` overrides without guest cmdline env leakage.
//! 4. Fixed-image rootfs mismatch rejects with `Unsupported`, keeps `VmReady` + same PID, and allows retry.
//! 5. Stage 2 guest failure destroys VM, persists `Failed` + `error_reason`, refuses retry, and allows `remove`.
//! 6. Data persistence across `stop`/`start` and `Stopped -> boot_vm -> start_container`, plus `VmReady` guards.

mod common;

use boxlite::net::OutboundApplicationState;
use boxlite::runtime::options::{
    BoxliteOptions, CloneOptions, ExportOptions, ImageRegistry, NetworkSpec, RootfsSpec,
    SnapshotOptions,
};
use boxlite::{
    BoxCommand, BoxState, BoxStatus, BoxliteError, BoxliteRuntime, ContainerStartOptions,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

fn create_local_oci_bundle(dir: &Path, cmd: &str) {
    let blobs_dir = dir.join("blobs").join("sha256");
    std::fs::create_dir_all(&blobs_dir).expect("create blobs dir");

    let config_bytes = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Cmd":["{cmd}"]}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
    )
    .into_bytes();
    let config_hex = hex::encode(Sha256::digest(&config_bytes));
    std::fs::write(blobs_dir.join(&config_hex), &config_bytes).expect("write config blob");

    let manifest_bytes = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}"),
            "size": config_bytes.len(),
        },
        "layers": [],
    })
    .to_string()
    .into_bytes();
    let manifest_hex = hex::encode(Sha256::digest(&manifest_bytes));
    std::fs::write(blobs_dir.join(&manifest_hex), &manifest_bytes).expect("write manifest blob");

    let index_bytes = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{manifest_hex}"),
            "size": manifest_bytes.len(),
        }],
    })
    .to_string()
    .into_bytes();
    std::fs::write(dir.join("index.json"), index_bytes).expect("write index.json");
    std::fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#)
        .expect("write oci-layout");
}

fn read_persisted_state(home: &Path, box_id: &str) -> BoxState {
    let db_path = home.join("db").join("boxlite.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open boxlite.db");
    let json: String = conn
        .query_row(
            "SELECT json FROM box_state WHERE id = ?1",
            [box_id],
            |row| row.get(0),
        )
        .expect("query box_state row");
    serde_json::from_str(&json).expect("deserialize BoxState")
}

fn new_runtime(home: &Path) -> BoxliteRuntime {
    BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.to_path_buf(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .expect("create runtime")
}

/// 1. Two-phase happy path: create -> boot_vm -> VmReady checks -> start_container(None) -> Running + exec + outbound Confirmed.
#[tokio::test]
async fn split_boot_two_phase_and_exec() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    // Stage 1: boot VM without starting container
    handle.boot_vm().await.unwrap();
    // Idempotent second call while VM is alive
    handle.boot_vm().await.unwrap();

    let info_vm_ready = handle.info().await.unwrap();
    assert_eq!(info_vm_ready.status, BoxStatus::VmReady);
    assert!(
        info_vm_ready.pid.is_some(),
        "VmReady box must have a live VM PID"
    );
    assert!(
        info_vm_ready.started_at.is_none(),
        "VmReady box must not set started_at before container start"
    );

    // exec must be rejected in VmReady
    let exec_err = handle
        .exec(BoxCommand::new("echo").args(["should-fail"]))
        .await
        .err()
        .expect("exec must fail in VmReady");
    assert!(
        matches!(exec_err, BoxliteError::InvalidState(_)),
        "expected InvalidState from exec in VmReady, got: {exec_err:?}"
    );

    // Stage 2: start container
    handle.start_container(None).await.unwrap();

    let info_running = handle.info().await.unwrap();
    assert_eq!(info_running.status, BoxStatus::Running);
    assert_eq!(info_running.pid, info_vm_ready.pid);
    assert!(
        info_running.started_at.is_some(),
        "Running box must record started_at"
    );

    let res = handle
        .exec_sync(BoxCommand::new("echo").args(["split-boot-ok"]))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout.trim(), "split-boot-ok");

    let outbound = handle.network().outbound_status().await.unwrap();
    assert_eq!(
        outbound.application_state,
        OutboundApplicationState::Confirmed,
        "Stage 2 must activate outbound network to Confirmed, got: {outbound:?}"
    );

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 2. Compatibility path: `boot_vm()` -> `start()` finishes Stage 2 and allows exec.
#[tokio::test]
async fn split_boot_start_from_vm_ready_compat() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::VmReady);

    handle.start().await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::Running);

    let res = handle
        .exec_sync(BoxCommand::new("echo").args(["compat-ok"]))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout.trim(), "compat-ok");

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 3. Stage 2 `ContainerStartOptions` overrides apply (`env`, `working_dir`, `entrypoint`),
///    preserving explicit `BoxOptions.cmd` without leaking `BoxOptions.env` or Stage 2 `env`
///    into `/proc/cmdline` or `/proc/1/cmdline`.
#[tokio::test]
async fn split_boot_stage2_overrides_and_no_cmdline_env_leak() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let box_env_key = "BOX_OPT_ENV_NO_CMDLINE";
    let box_env_val = "1";
    let stage2_key = "STAGE2_KEY";
    let stage2_val = "STAGE2_VAL";

    let mut box_opts = common::alpine_opts();
    box_opts
        .env
        .push((box_env_key.to_string(), box_env_val.to_string()));
    box_opts.cmd = Some(vec!["300".to_string()]);

    let handle = runtime.create(box_opts, None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();

    // Override entrypoint only (cmd: None) to verify explicit BoxOptions.cmd ("300") is preserved.
    let start_opts = ContainerStartOptions {
        env: vec![(stage2_key.to_string(), stage2_val.to_string())],
        entrypoint: Some(vec!["/bin/sleep".to_string()]),
        cmd: None,
        working_dir: Some("/tmp".to_string()),
        ..Default::default()
    };
    handle.start_container(Some(start_opts)).await.unwrap();

    let box_env_res = handle
        .exec_sync(BoxCommand::new("printenv").args([box_env_key]))
        .await
        .unwrap();
    assert_eq!(box_env_res.exit_code, 0);
    assert_eq!(box_env_res.stdout.trim(), box_env_val);

    let stage2_env_res = handle
        .exec_sync(BoxCommand::new("printenv").args([stage2_key]))
        .await
        .unwrap();
    assert_eq!(stage2_env_res.exit_code, 0);
    assert_eq!(stage2_env_res.stdout.trim(), stage2_val);

    let pwd_res = handle.exec_sync(BoxCommand::new("pwd")).await.unwrap();
    assert_eq!(pwd_res.exit_code, 0);
    assert_eq!(pwd_res.stdout.trim(), "/tmp");

    // Strictly read /proc/cmdline without `|| true` so a read failure cannot mask leakage.
    let kernel_cmdline = handle
        .exec_sync(BoxCommand::new("cat").args(["/proc/cmdline"]))
        .await
        .unwrap();
    assert_eq!(
        kernel_cmdline.exit_code, 0,
        "failed to read /proc/cmdline: stderr={}",
        kernel_cmdline.stderr
    );
    assert!(
        !kernel_cmdline.stdout.trim().is_empty(),
        "/proc/cmdline must not be empty"
    );
    assert!(
        !kernel_cmdline.stdout.contains(box_env_key)
            && !kernel_cmdline.stdout.contains(stage2_key)
            && !kernel_cmdline.stdout.contains(stage2_val),
        "container env must not leak into /proc/cmdline: {}",
        kernel_cmdline.stdout
    );

    // Strictly read /proc/1/cmdline and verify both no env leak AND preserved BoxOptions.cmd ("300").
    let pid1_cmdline = handle
        .exec_sync(BoxCommand::new("sh").args(["-c", "tr '\\0' ' ' < /proc/1/cmdline"]))
        .await
        .unwrap();
    assert_eq!(
        pid1_cmdline.exit_code, 0,
        "failed to read /proc/1/cmdline: stderr={}",
        pid1_cmdline.stderr
    );
    assert!(
        !pid1_cmdline.stdout.contains(box_env_key)
            && !pid1_cmdline.stdout.contains(stage2_key)
            && !pid1_cmdline.stdout.contains(stage2_val),
        "container env must not leak into /proc/1/cmdline: {}",
        pid1_cmdline.stdout
    );
    assert!(
        pid1_cmdline.stdout.contains("/bin/sleep") && pid1_cmdline.stdout.contains("300"),
        "expected /proc/1/cmdline to preserve BoxOptions.cmd ('300') under Stage 2 entrypoint ('/bin/sleep'), got: {}",
        pid1_cmdline.stdout
    );

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 4. Image/rootfs mismatch in Stage 2 returns `Unsupported`, keeps `VmReady` with same PID, and allows immediate retry with `None`.
#[tokio::test]
async fn split_boot_image_mismatch_errors_and_stays_vm_ready() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    let before = handle.info().await.unwrap();
    assert_eq!(before.status, BoxStatus::VmReady);
    let pid_before = before.pid.expect("VmReady PID");

    // Prepare a distinct local OCI bundle so mismatch validation does not depend on extra remote pulls.
    let other_bundle = tempfile::tempdir().expect("tempdir for mismatched OCI bundle");
    create_local_oci_bundle(other_bundle.path(), "/bin/sh");

    let mismatch_opts = ContainerStartOptions {
        rootfs: Some(RootfsSpec::RootfsPath(
            other_bundle.path().to_string_lossy().into_owned(),
        )),
        ..Default::default()
    };
    let err = handle
        .start_container(Some(mismatch_opts))
        .await
        .expect_err("mismatched rootfs must fail");
    assert!(
        matches!(err, BoxliteError::Unsupported(_)),
        "expected Unsupported for rootfs mismatch, got: {err:?}"
    );

    let after_mismatch = handle.info().await.unwrap();
    assert_eq!(after_mismatch.status, BoxStatus::VmReady);
    assert_eq!(
        after_mismatch.pid,
        Some(pid_before),
        "Phase A mismatch must keep the same live VM PID"
    );

    // Retry with None must succeed on the same VM
    handle.start_container(None).await.unwrap();
    let running = handle.info().await.unwrap();
    assert_eq!(running.status, BoxStatus::Running);
    assert_eq!(running.pid, Some(pid_before));

    let res = handle
        .exec_sync(BoxCommand::new("echo").args(["recovered-ok"]))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout.trim(), "recovered-ok");

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 5. Stage 2 failure (invalid entrypoint) destroys VM, marks `Failed` with `error_reason`, refuses another `start_container`, and permits `remove`.
#[tokio::test]
async fn split_boot_stage2_failure_destroys_vm_and_marks_failed() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::VmReady);

    let bad_opts = ContainerStartOptions {
        entrypoint: Some(vec!["/nonexistent-split-boot-entrypoint-xyz".to_string()]),
        ..Default::default()
    };
    let err = handle
        .start_container(Some(bad_opts))
        .await
        .expect_err("invalid entrypoint must fail Stage 2");
    assert!(
        !matches!(err, BoxliteError::Unsupported(_)),
        "invalid entrypoint should fail in Stage 2 guest init, got: {err:?}"
    );

    let failed_info = handle.info().await.unwrap();
    assert_eq!(failed_info.status, BoxStatus::Failed);
    assert!(failed_info.pid.is_none());

    let persisted = read_persisted_state(&home.path, box_id.as_str());
    assert_eq!(persisted.status, BoxStatus::Failed);
    assert!(
        persisted.error_reason.is_some(),
        "Failed box must persist error_reason"
    );

    let retry_err = handle
        .start_container(None)
        .await
        .expect_err("start_container must be rejected in Failed state");
    assert!(
        matches!(retry_err, BoxliteError::InvalidState(_)),
        "expected InvalidState when retrying start_container on Failed box, got: {retry_err:?}"
    );

    // Failed box must be removable without force
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 6. Data persistence across `stop` -> `start` and `Stopped -> boot_vm -> start_container`, plus `VmReady` guards for snapshot/clone/export/remove.
#[tokio::test]
async fn split_boot_stop_restart_preserves_data_and_guards() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    // Part A: write /data.txt after two-phase boot, then verify across stop -> start and stop -> boot_vm -> start_container.
    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    handle.start_container(None).await.unwrap();

    let write_res = handle
        .exec_sync(BoxCommand::new("sh").args(["-c", "echo persisted-split-data > /data.txt"]))
        .await
        .unwrap();
    assert_eq!(write_res.exit_code, 0);

    // stop -> normal start() preserves /data.txt
    handle.stop().await.unwrap();
    let handle2 = runtime
        .get(box_id.as_str())
        .await
        .unwrap()
        .expect("box exists after stop");
    handle2.start().await.unwrap();
    let read1 = handle2
        .exec_sync(BoxCommand::new("cat").args(["/data.txt"]))
        .await
        .unwrap();
    assert_eq!(read1.exit_code, 0);
    assert_eq!(read1.stdout.trim(), "persisted-split-data");

    // stop -> Stopped -> boot_vm -> start_container(None) preserves /data.txt
    handle2.stop().await.unwrap();
    let handle3 = runtime
        .get(box_id.as_str())
        .await
        .unwrap()
        .expect("box exists after second stop");
    assert_eq!(handle3.info().await.unwrap().status, BoxStatus::Stopped);

    handle3.boot_vm().await.unwrap();
    assert_eq!(handle3.info().await.unwrap().status, BoxStatus::VmReady);

    // Guards while in VmReady: snapshot, clone, export, remove(force=false) must all return InvalidState.
    let snap_err = handle3
        .snapshots()
        .create(SnapshotOptions::default(), "snap-in-vm-ready")
        .await
        .expect_err("snapshot must fail in VmReady");
    assert!(
        matches!(snap_err, BoxliteError::InvalidState(_)),
        "expected InvalidState for snapshot in VmReady, got: {snap_err:?}"
    );

    let clone_err = handle3
        .clone_box(CloneOptions::default(), None)
        .await
        .err()
        .expect("clone must fail in VmReady");
    assert!(
        matches!(clone_err, BoxliteError::InvalidState(_)),
        "expected InvalidState for clone in VmReady, got: {clone_err:?}"
    );

    let export_dir = tempfile::tempdir().expect("export tempdir");
    let export_err = handle3
        .export(ExportOptions::default(), export_dir.path())
        .await
        .expect_err("export must fail in VmReady");
    assert!(
        matches!(export_err, BoxliteError::InvalidState(_)),
        "expected InvalidState for export in VmReady, got: {export_err:?}"
    );

    let remove_err = runtime
        .remove(box_id.as_str(), false)
        .await
        .expect_err("remove(force=false) must fail in VmReady");
    assert!(
        matches!(remove_err, BoxliteError::InvalidState(_)),
        "expected InvalidState for remove(force=false) in VmReady, got: {remove_err:?}"
    );

    // Finish Stage 2 and verify /data.txt is still preserved
    handle3.start_container(None).await.unwrap();
    let read2 = handle3
        .exec_sync(BoxCommand::new("cat").args(["/data.txt"]))
        .await
        .unwrap();
    assert_eq!(read2.exit_code, 0);
    assert_eq!(read2.stdout.trim(), "persisted-split-data");

    handle3.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();

    // Part B: stop() directly from VmReady cleans up cleanly, and remove(force=true) from VmReady also cleans up.
    let stop_handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let stop_id = stop_handle.id().clone();
    stop_handle.boot_vm().await.unwrap();
    stop_handle.stop().await.unwrap();
    assert_eq!(stop_handle.info().await.unwrap().status, BoxStatus::Stopped);
    runtime.remove(stop_id.as_str(), false).await.unwrap();

    let force_handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let force_id = force_handle.id().clone();
    force_handle.boot_vm().await.unwrap();
    runtime.remove(force_id.as_str(), true).await.unwrap();
    assert!(!runtime.exists(force_id.as_str()).await.unwrap());

    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 7. Calling `start_container()` from `Configured`, `Running`, or `Stopped` returns `InvalidState`.
#[tokio::test]
async fn split_boot_start_container_rejects_non_vm_ready_states() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    // Configured -> InvalidState
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::Configured);
    let err_configured = handle
        .start_container(None)
        .await
        .expect_err("start_container must fail in Configured state");
    assert!(
        matches!(err_configured, BoxliteError::InvalidState(_)),
        "expected InvalidState in Configured, got: {err_configured:?}"
    );

    // Boot to Running, then Running -> InvalidState
    handle.boot_vm().await.unwrap();
    handle.start_container(None).await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::Running);
    let err_running = handle
        .start_container(None)
        .await
        .expect_err("start_container must fail in Running state");
    assert!(
        matches!(err_running, BoxliteError::InvalidState(_)),
        "expected InvalidState in Running, got: {err_running:?}"
    );

    // Stop to Stopped, get fresh handle -> InvalidState
    handle.stop().await.unwrap();
    let stopped_handle = runtime
        .get(box_id.as_str())
        .await
        .unwrap()
        .expect("box exists after stop");
    assert_eq!(
        stopped_handle.info().await.unwrap().status,
        BoxStatus::Stopped
    );
    let err_stopped = stopped_handle
        .start_container(None)
        .await
        .expect_err("start_container must fail in Stopped state");
    assert!(
        matches!(err_stopped, BoxliteError::InvalidState(_)),
        "expected InvalidState in Stopped, got: {err_stopped:?}"
    );

    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 8. `NetworkSpec::Disabled` completes `boot_vm() -> start_container(None) -> exec_sync`.
#[tokio::test]
async fn split_boot_network_disabled_succeeds() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = new_runtime(&home.path);

    let mut opts = common::alpine_opts();
    opts.network = NetworkSpec::Disabled;

    let handle = runtime.create(opts, None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::VmReady);

    handle.start_container(None).await.unwrap();
    assert_eq!(handle.info().await.unwrap().status, BoxStatus::Running);

    let res = handle
        .exec_sync(BoxCommand::new("echo").args(["no-net-split-ok"]))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout.trim(), "no-net-split-ok");

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// 9. Cancelling `start_container()` while Phase A is awaiting (image refresh) keeps
///    `PreparedVm` intact in `VmReady` with the same PID so a retry succeeds.
#[tokio::test]
async fn split_boot_phase_a_cancel_preserves_prepared_vm_for_retry() {
    // Bind a local listener that accepts TCP connections and stalls indefinitely so
    // Phase A image resolution stays suspended across the timeout cancellation.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind slow listener");
    let slow_addr = listener.local_addr().expect("slow listener addr");
    let stall_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let mut registries = common::test_registries();
    registries.push(ImageRegistry::http(slow_addr.to_string()));
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: registries,
        ..Default::default()
    })
    .expect("create runtime");

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    handle.boot_vm().await.unwrap();
    let before = handle.info().await.unwrap();
    assert_eq!(before.status, BoxStatus::VmReady);
    let pid_before = before.pid.expect("VmReady PID");

    let hanging_opts = ContainerStartOptions {
        rootfs: Some(RootfsSpec::Image(format!("{slow_addr}/test/stall:v1"))),
        ..Default::default()
    };
    let timed_out = tokio::time::timeout(
        Duration::from_millis(150),
        handle.start_container(Some(hanging_opts)),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "expected timeout to cancel Phase A while awaiting slow registry, got: {timed_out:?}"
    );

    let after_cancel = handle.info().await.unwrap();
    assert_eq!(
        after_cancel.status,
        BoxStatus::VmReady,
        "cancelling Phase A must keep box in VmReady"
    );
    assert_eq!(
        after_cancel.pid,
        Some(pid_before),
        "cancelling Phase A must preserve the live VM PID"
    );

    // Retry with None must succeed using the preserved PreparedVm on the same VM PID.
    handle.start_container(None).await.unwrap();
    let running = handle.info().await.unwrap();
    assert_eq!(running.status, BoxStatus::Running);
    assert_eq!(running.pid, Some(pid_before));

    let res = handle
        .exec_sync(BoxCommand::new("echo").args(["after-phase-a-cancel-ok"]))
        .await
        .unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stdout.trim(), "after-phase-a-cancel-ok");

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
    stall_task.abort();
}
