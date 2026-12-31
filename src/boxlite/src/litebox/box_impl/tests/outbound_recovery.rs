//! Read saved Box details independently from live gvproxy state.
//! Real gvproxy covers startup rules. A recording backend injects network errors.
use super::*;
#[cfg(feature = "gvproxy")]
use crate::net::gvproxy::{GvproxyBackend, GvproxyInstance};
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend};
use crate::runtime::options::{NetworkMode, OutboundNetworkConfig};

fn reacquire(original: &BoxImpl) -> BoxImpl {
    BoxImpl::new(
        original.config.clone(),
        original
            .runtime
            .box_manager
            .update_box(original.id())
            .unwrap(),
        original.runtime.clone(),
        original.runtime.shutdown_token.child_token(),
    )
}

#[cfg(feature = "gvproxy")]
fn attach_test_vm(bx: &BoxImpl, original: &BoxImpl, backend: &GvproxyBackend) {
    let live = LiveState::new(
        original.live_vm().unwrap(),
        original.live.get().unwrap().guest_session.clone(),
        Some(Box::new(backend.clone())),
        None,
        BoxMetricsStorage::new(),
        Disk::new(
            bx.layout.disks_dir().join("recovered.qcow2"),
            DiskFormat::Qcow2,
            true,
        ),
        None,
        #[cfg(target_os = "linux")]
        None,
    );
    assert!(bx.live.set(live).is_ok());
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn outbound_recovered_ipv4_with_unconfirmed_local_link() {
    use crate::net::gvproxy::link;

    // Keep the pending shim launch and local opt-in private to this test.
    if std::env::var_os("BOXLITE_TEST_PENDING_LINK").is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let test = format!("{module}::outbound_recovered_ipv4_with_unconfirmed_local_link");
        let launch = serde_json::json!({"ipv6_link": {
            "challenge": "a".repeat(32),
            "plan": {"interface":"eth0","guest":"fd12:3456:789a:1::2","gateway":"fd12:3456:789a:1::1"}
        }});
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env("BOXLITE_TEST_PENDING_LINK", "1")
            .env_remove("BOXLITE_GCP_NETWORK")
            .env("BOXLITE_GUEST_DUAL_STACK", "1")
            .env(link::SHIM_LINK, launch.to_string())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    let _child = install_shim(original);
    let socket = original.layout.net_backend_socket_path();
    let backend = GvproxyBackend::from_config(&NetworkBackendConfig {
        socket_path: socket.clone(),
        outbound_disabled: false,
        allow_net: Default::default(),
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    });
    let (_instance, _) = GvproxyInstance::from_config(&backend.spec()).unwrap();
    let bx = reacquire(original);
    let ipv4 = OutboundNetworkConfig {
        allow_net: vec!["192.0.2.1".into()],
        ..Default::default()
    };
    for policy in [ipv4.clone(), disabled(), ipv4] {
        bx.update_outbound(policy.clone()).await.unwrap();
        assert_eq!(backend.outbound().await.unwrap(), policy);
        check_details(&bx, &policy).await;
    }
    assert!(!bx.live.initialized());
    assert!(
        link::inspect(&socket, bx.id().as_str())
            .await
            .unwrap()
            .is_some()
    );
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn outbound_recovery_replaces_legacy_rules_installed_at_boot() {
    let rules = [
        "api.example.com.:443",
        "*.example.net:https",
        "[api.example.org]:443",
    ];
    replace_installed_rules(rules.map(str::to_string).to_vec(), false).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn outbound_recovery_replaces_unrepresentable_rules_installed_at_boot() {
    replace_installed_rules(vec!["*.".to_string()], false).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn outbound_recovery_replaces_large_rules_installed_at_boot() {
    let rules = vec!["api.example.com".to_string(); 18_000];
    assert!(serde_json::to_vec(&rules).unwrap().len() > 256 * 1024);
    replace_installed_rules(rules, false).await;
}

#[cfg(feature = "gvproxy")]
async fn replace_installed_rules(rules: Vec<String>, valid_new_rules: bool) {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    let _child = install_shim(original);
    original.layout.prepare().unwrap();
    let config = NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: original.layout.net_backend_socket_path(),
        allow_net: rules.clone().into(),
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    };
    let backend = GvproxyBackend::from_config(&config);
    let (_instance, _) = GvproxyInstance::from_config(&backend.spec()).unwrap();
    let coordinator = reacquire(original);
    attach_test_vm(&coordinator, original, &backend);
    let installed = backend.outbound().await.unwrap();
    assert_eq!(installed.allow_net, rules);
    assert_eq!(installed.validate_write().is_ok(), valid_new_rules);
    let disabled = OutboundNetworkConfig {
        mode: NetworkMode::Disabled,
        ..Default::default()
    };
    coordinator.update_outbound(disabled.clone()).await.unwrap();
    assert_eq!(backend.outbound().await.unwrap(), disabled);
    check_details(original, &disabled).await;
}

fn database(bx: &BoxImpl) -> rusqlite::Connection {
    rusqlite::Connection::open(bx.runtime.layout.db_dir().join("boxlite.db")).unwrap()
}

#[derive(Clone, Debug, Default)]
struct Recorder(Arc<std::sync::Mutex<ProxyState>>);

#[derive(Debug, Default)]
struct ProxyState {
    reads: usize,
    live: OutboundNetworkConfig,
    writes: Vec<OutboundNetworkConfig>,
    read_error: Option<&'static str>,
    reject: Option<OutboundNetworkConfig>,
    rejection: Option<&'static str>,
    applied: Option<Arc<tokio::sync::Barrier>>,
}

impl NetworkBackendFactory for Recorder {
    fn create(&self, _: &NetworkBackendConfig) -> Option<Box<dyn NetworkBackend>> {
        Some(Box::new(self.clone()))
    }
}

#[async_trait::async_trait]
impl NetworkBackend for Recorder {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn spec(&self) -> crate::net::NetworkBackendSpec {
        unreachable!()
    }
    async fn outbound(&self) -> BoxliteResult<OutboundNetworkConfig> {
        let mut proxy = self.0.lock().unwrap();
        proxy.reads += 1;
        if let Some(message) = proxy.read_error.take() {
            return Err(BoxliteError::Network(message.into()));
        }
        Ok(proxy.live.clone())
    }
    async fn set_outbound(&self, value: &OutboundNetworkConfig) -> BoxliteResult<()> {
        let applied = {
            let mut proxy = self.0.lock().unwrap();
            proxy.writes.push(value.clone());
            if proxy.reject.as_ref() == Some(value) {
                return Err(BoxliteError::Network(
                    proxy.rejection.unwrap_or("restore failed").into(),
                ));
            }
            proxy.live = value.clone();
            proxy.applied.take()
        };
        if let Some(barrier) = applied {
            barrier.wait().await;
            barrier.wait().await;
        }
        Ok(())
    }
}

async fn recording_box() -> (StartFixture, Recorder) {
    let recorder = Recorder::default();
    let fixture = running_box_for_start_test_with_runtime(
        Arc::new(StartGate::default()),
        |runtime| runtime.network_factory = Arc::new(recorder.clone()),
        |live| live.network = Some(Arc::new(recorder.clone())),
    )
    .await;
    (fixture, recorder)
}

fn install_shim(bx: &BoxImpl) -> ChildGuard {
    let child = ChildGuard(
        std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    bx.layout.prepare().unwrap();
    let record = ShimPidRecord::with_runtime_port_control(PidRecord {
        pid,
        start_time: crate::util::process_start_time(pid),
    });
    PidFileWriter::at(&bx.layout.pid_file_path())
        .unwrap()
        .write_shim(&record)
        .unwrap();
    let mut state = bx.state.write();
    state.pid = Some(pid);
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    child
}

#[tokio::test]
async fn outbound_preflight_does_not_block_tokio_on_the_shared_connection() {
    let (fixture, _) = recording_box().await;
    let db = fixture.box_impl.runtime.box_manager.db();
    let (ready, waiting) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let holder = tokio::task::spawn_blocking(move || {
        let _conn = db.conn();
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    waiting.await.unwrap();
    let (result, _) = tokio::join!(fixture.box_impl.update_outbound(disabled()), async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let _ = release.send(());
    });
    assert!(holder.await.unwrap(), "blocked the runtime timer on SQLite");
    result.unwrap();
}

#[tokio::test]
async fn outbound_live_preflight_yields_at_the_separate_reader() {
    let (fixture, _) = recording_box().await;
    let bx = &fixture.box_impl;
    let store = bx.runtime.box_manager.store();
    for synchronous in [true, false] {
        let (entered, waiting) = oneshot::channel();
        let (resume, reader) = std::sync::mpsc::channel();
        let (progress, timer) = oneshot::channel();
        *store.before_outbound_read.lock() = Some(Box::new(move || {
            entered.send(()).unwrap();
            progress
                .send(reader.recv_timeout(Duration::from_secs(1)).is_ok())
                .unwrap();
        }));
        tokio::join!(biased;
            async {
                if synchronous {
                    store.prepare_outbound(bx.id().as_str(), false).unwrap();
                } else {
                    bx.update_outbound(disabled()).await.unwrap();
                }
            },
            async {
                waiting.await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                let _ = resume.send(());
            }
        );
        assert_eq!(timer.await.unwrap(), !synchronous);
    }
}

#[tokio::test]
async fn outbound_recovered_handle_preserves_health_without_guest_attachment() {
    let (fixture, recorder) = recording_box().await;
    let original = &fixture.box_impl;
    let _child = install_shim(original);
    let mut state = original.state.read().clone();
    state.init_health_status();
    state.mark_health_check_failure(1);
    original
        .runtime
        .box_manager
        .save_box(original.id(), &state)
        .unwrap();
    let mut recovered = reacquire(original);
    recovered.config.options.advanced.health_check = Some(Default::default());
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        recovered.update_outbound(disabled()),
    )
    .await;
    assert!(
        matches!(result, Ok(Ok(()))),
        "network-only update required guest attachment: {result:?}"
    );
    assert_eq!(recorder.0.lock().unwrap().writes, [disabled()]);
    assert_eq!(recovered.state.read().health_status, state.health_status);
    assert_eq!(
        reacquire(original).state.read().health_status,
        state.health_status
    );
    assert!(!recovered.live.initialized());
    check_details(&recovered, &disabled()).await;
}

#[tokio::test]
async fn outbound_recovered_identity_survives_refresh_and_attachment() {
    let (fixture, recorder) = recording_box().await;
    let original = &fixture.box_impl;
    let no_pid = reacquire(original);
    let _child = install_shim(original);
    let older = reacquire(original);
    let mut current = original.state.read().clone();
    current.started_at = Some(current.started_at.unwrap() + chrono::Duration::seconds(1));
    original
        .runtime
        .box_manager
        .save_box(original.id(), &current)
        .unwrap();
    for stale in [older, no_pid] {
        let failed: BoxliteResult<()> = stale
            .with_operation(async { Err(BoxliteError::InvalidState("attachment failed".into())) })
            .await;
        assert!(failed.is_err());
        assert_eq!(stale.state.read().started_at, current.started_at);
        let mut attached =
            running_box_for_start_test_with_live(Arc::new(StartGate::default()), |live| {
                live.network = Some(Arc::new(recorder.clone()));
            })
            .await;
        let live = Arc::get_mut(&mut attached.box_impl)
            .unwrap()
            .live
            .take()
            .unwrap();
        assert!(stale.live.set(live).is_ok());
        assert!(
            stale.update_outbound(disabled()).await.is_err(),
            "stale handle wrote to a different run"
        );
        let proxy = recorder.0.lock().unwrap();
        assert_eq!(proxy.reads, 0);
        assert!(proxy.writes.is_empty());
    }
}

#[tokio::test]
async fn outbound_reused_pid_with_unknown_box_start_cannot_rebind_handle() {
    let (fixture, recorder) = recording_box().await;
    let bx = &fixture.box_impl;
    bx.state.write().started_at = None;
    let first = install_shim(bx);
    let mut recovered = reacquire(bx);
    let original = crate::util::process_start_time(first.0.id()).unwrap();
    let second = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let child = install_shim(bx);
            if crate::util::process_start_time(child.0.id()).unwrap() != original {
                break child;
            }
        }
    })
    .await
    .unwrap();
    // As in watcher recovery, redirect the PID to a real replacement process
    // while keeping the original start evidence. Do not rely on OS PID recycling.
    let outbound::HandleOrigin::Recovered(Some(run), Some(_)) = &mut recovered.origin else {
        panic!("expected a recovered running handle");
    };
    run.pid = second.0.id();
    assert_eq!(run.started_at, None);
    assert!(
        recovered.update_outbound(disabled()).await.is_err(),
        "old handle updated a replacement shim with an identical BoxRun"
    );
    std::fs::write(bx.layout.pid_file_path(), second.0.id().to_string()).unwrap();
    assert!(recovered.update_outbound(disabled()).await.is_err());
    assert_eq!(recorder.0.lock().unwrap().reads, 0);
    assert!(recorder.0.lock().unwrap().writes.is_empty());
    reacquire(bx).update_outbound(disabled()).await.unwrap();
    assert_eq!(recorder.0.lock().unwrap().writes, [disabled()]);
}

#[tokio::test]
async fn outbound_recovery_rejects_invalid_original_pid_evidence() {
    let (fixture, recorder) = recording_box().await;
    let bx = &fixture.box_impl;
    let child = install_shim(bx);
    let path = bx.layout.pid_file_path();
    let valid = std::fs::read(&path).unwrap();
    for invalid in [
        None,
        Some(String::from("bad")),
        Some("0".into()),
        Some(std::process::id().to_string()),
        Some(format!("{}\n0\n", child.0.id())),
    ] {
        if let Some(body) = invalid {
            std::fs::write(&path, body).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        let handle = reacquire(bx);
        std::fs::write(&path, &valid).unwrap();
        assert!(
            handle.update_outbound(disabled()).await.is_err(),
            "a corrected PID file rebound a handle with invalid original evidence"
        );
    }
    assert_eq!(recorder.0.lock().unwrap().reads, 0);
    assert!(recorder.0.lock().unwrap().writes.is_empty());
}

#[tokio::test]
async fn outbound_recovery_preserves_fingerprintless_pid_formats() {
    let (fixture, recorder) = recording_box().await;
    let bx = &fixture.box_impl;
    let child = install_shim(bx);
    let path = bx.layout.pid_file_path();
    let verified = reacquire(bx);
    for suffix in ["", "\n\n", "\n\nservices-mux-v1\n", "\ninvalid\n"] {
        std::fs::write(&path, format!("{}{suffix}", child.0.id())).unwrap();
        reacquire(bx).update_outbound(disabled()).await.unwrap();
        verified.update_outbound(disabled()).await.unwrap();
    }
    assert_eq!(recorder.0.lock().unwrap().writes.len(), 8);
}

#[tokio::test]
async fn outbound_recovery_checks_shim_before_contacting_backend() {
    let (fixture, recorder) = recording_box().await;
    let original = &fixture.box_impl;
    let child = install_shim(original);
    let pid = child.0.id();
    let path = original.layout.pid_file_path();
    let bx = reacquire(original);
    std::fs::remove_file(&path).unwrap();
    assert!(bx.update_outbound(disabled()).await.is_err());
    for bad in [format!("{pid}\n0\n"), std::process::id().to_string()] {
        std::fs::write(&path, bad).unwrap();
        assert!(bx.update_outbound(disabled()).await.is_err());
    }
    assert_eq!(recorder.0.lock().unwrap().reads, 0);
    std::fs::write(&path, pid.to_string()).unwrap();
    bx.update_outbound(disabled()).await.unwrap();
    assert_eq!(recorder.0.lock().unwrap().writes, [disabled()]);
}

#[tokio::test]
async fn outbound_busy_requires_unchanged_evidence_before_restore() {
    for change in ["pid", "start", "control", "policy", "unreadable", "same"] {
        let (fixture, recorder) = recording_box().await;
        let bx = &fixture.box_impl;
        let _child = install_shim(bx);
        let prior = if change == "same" {
            disabled()
        } else {
            OutboundNetworkConfig::default()
        };
        bx.update_outbound(prior.clone()).await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        recorder.0.lock().unwrap().applied = Some(barrier.clone());
        let caller = bx.clone();
        let task = tokio::spawn(async move { caller.update_outbound(disabled()).await });
        tokio::time::timeout(Duration::from_secs(3), barrier.wait())
            .await
            .unwrap();
        let writer = database(bx);
        match change {
            "pid" => writer
                .execute_batch("UPDATE box_state SET json=json_set(json,'$.pid',1)")
                .unwrap(),
            "start" => writer
                .execute_batch("UPDATE box_state SET json=json_remove(json,'$.started_at')")
                .unwrap(),
            "control" => put_control(bx, &serde_json::json!({"revision":"changed"})),
            "policy" => bx
                .runtime
                .box_manager
                .save_outbound(bx.id(), &disabled())
                .unwrap(),
            "unreadable" => writer
                .execute_batch("UPDATE box_state SET json=json_set(json,'$.pid','bad')")
                .unwrap(),
            "same" => (),
            _ => unreachable!(),
        }
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        barrier.wait().await;
        let error = task.await.unwrap().unwrap_err();
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(error.to_string().contains("uncertain"), "{change}: {error}");
        assert_eq!(bx.state.read().outbound_policy.as_ref(), Some(&prior));
        assert_eq!(
            recorder.0.lock().unwrap().writes,
            [prior, disabled()],
            "{change}"
        );
    }
}

#[tokio::test]
async fn outbound_repeat_lookup_cannot_rebind_a_retained_handle() {
    let (fixture, recorder) = recording_box().await;
    let bx = &fixture.box_impl;
    let _child = install_shim(bx);
    let lookup = || bx.runtime.get(bx.id().as_str());
    let retained = lookup().await.unwrap().unwrap();
    let mut next = bx.state.read().clone();
    next.started_at = Some(next.started_at.unwrap() + chrono::Duration::seconds(1));
    bx.runtime.box_manager.save_box(bx.id(), &next).unwrap();
    let cached = lookup().await.unwrap().unwrap();
    assert!(cached.network().update_outbound(disabled()).await.is_err());
    assert_eq!(recorder.0.lock().unwrap().reads, 0);
    drop(cached);
    drop(retained);
    let fresh = lookup().await.unwrap().unwrap();
    fresh.network().update_outbound(disabled()).await.unwrap();
    assert_eq!(recorder.0.lock().unwrap().writes, [disabled()]);
}

#[tokio::test]
async fn outbound_cold_start_rejection_preserves_evidence_and_marks_failed() {
    let (mut fixture, _) = recording_box().await;
    clear_stand_in_shim(&mut fixture);
    let bx = &fixture.box_impl;
    let state = BoxState::new();
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    put_control(bx, &serde_json::json!({"revision":"not valid"}));
    let before = read_control(bx);
    let cache = Arc::new(RwLock::new(state.clone()));
    let builder = crate::litebox::init::BoxBuilder::new(
        bx.runtime.clone(),
        bx.config.clone(),
        state,
        Some(cache.clone()),
    )
    .unwrap();
    let error = builder
        .build(false, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("invalid outbound control"),
        "{error}"
    );
    assert_eq!(cache.read().status, BoxStatus::Failed);
    let saved = reacquire(bx);
    assert_eq!(saved.state.read().status, BoxStatus::Failed);
    let reason = error.to_string();
    assert_eq!(
        saved.state.read().error_reason.as_deref(),
        Some(reason.as_str())
    );
    assert_eq!(cache.read().error_reason.as_deref(), Some(reason.as_str()));
    assert_eq!(read_control(bx), before);
}

#[tokio::test]
async fn outbound_cold_failure_does_not_publish_unsaved_state() {
    let (mut fixture, _) = recording_box().await;
    let bx = cold_handle(&mut fixture);
    put_control(&bx, &serde_json::json!({"revision":"not valid"}));
    let evidence = read_control(&bx);
    reject_save(&bx);
    let error = bx.start().await.unwrap_err().to_string();
    assert!(error.contains("invalid outbound control"), "{error}");
    for handle in [&bx, &reacquire(&bx)] {
        assert_eq!(handle.state.read().status, BoxStatus::Configured);
        assert_eq!(handle.state.read().error_reason, None);
    }
    assert_eq!(read_control(&bx), evidence);
}

fn clear_stand_in_shim(fixture: &mut StartFixture) {
    let _ = fixture._shim.0.kill();
    let _ = fixture._shim.0.wait();
    let pid_file = fixture.box_impl.layout.pid_file_path();
    if pid_file.exists() {
        std::fs::remove_file(pid_file).unwrap();
    }
}

fn cold_handle(fixture: &mut StartFixture) -> BoxImpl {
    clear_stand_in_shim(fixture);
    let original = &fixture.box_impl;
    let mut state = BoxState::new();
    state.set_lock_id(original.state.read().lock_id.unwrap());
    original
        .runtime
        .box_manager
        .save_box(original.id(), &state)
        .unwrap();
    reacquire(original)
}

#[tokio::test]
async fn outbound_canceled_cold_start_holds_admission_through_cleanup() {
    let (mut fixture, _) = recording_box().await;
    let bx = Arc::new(cold_handle(&mut fixture));
    put_control(&bx, &serde_json::json!({"revision":"not valid"}));
    let (entered, waiting) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *bx.runtime.box_manager.store().before_outbound_read.lock() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(3));
    }));
    let caller = bx.clone();
    let task = tokio::spawn(async move { caller.start().await });
    tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let admission = BoxImpl::try_with_operation(&bx.runtime, bx.id(), || Ok(()));
    release.send(()).unwrap();
    assert!(
        matches!(admission, Err(BoxliteError::InvalidState(_))),
        "retry admitted before cleanup"
    );
    tokio::time::timeout(
        Duration::from_secs(3),
        bx.with_operation(async {
            assert_eq!(bx.state.read().status, BoxStatus::Failed);
            assert!(
                bx.state
                    .read()
                    .error_reason
                    .as_deref()
                    .unwrap()
                    .contains("invalid outbound control")
            );
            Ok(())
        }),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn outbound_cold_failure_cleanup_yields_until_saved() {
    // rusqlite takes a function pointer. Only this fixture's shared connection
    // signals contention; preflight uses a separate connection with its own timeout.
    static CLEANUP_BUSY: tokio::sync::Notify = tokio::sync::Notify::const_new();

    let (mut fixture, _) = recording_box().await;
    let bx = cold_handle(&mut fixture);
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    let mut record: serde_json::Value = serde_json::from_str(PENDING).unwrap();
    record["pending"]["process"] = serde_json::json!({"pid":pid, "started_at":Utc::now()});
    put_control(&bx, &record);
    let before = read_control(&bx);
    let db = bx.runtime.box_manager.db();
    db.conn()
        .busy_handler(Some(|attempt| {
            if attempt == 0 {
                CLEANUP_BUSY.notify_one();
            }
            // Bound the wait even if synchronous cleanup stalls the Tokio worker.
            std::thread::sleep(Duration::from_millis(10));
            attempt < 500
        }))
        .unwrap();
    let writer = database(&bx);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let start = bx.start();
    tokio::pin!(start);
    tokio::select! {
        biased;
        result = &mut start => panic!("start returned before cleanup could save: {result:?}"),
        () = tokio::time::sleep(Duration::from_secs(10)) => panic!("cleanup never reached SQLite"),
        () = CLEANUP_BUSY.notified() => {}
    }
    writer.execute_batch("ROLLBACK").unwrap();
    let reason = start.await.unwrap_err().to_string();
    assert!(
        reason.contains("locked") || reason.contains("busy"),
        "{reason}"
    );
    for handle in [&bx, &reacquire(&bx)] {
        let state = handle.state.read();
        assert_eq!(state.status, BoxStatus::Failed);
        assert_eq!(state.error_reason.as_deref(), Some(reason.as_str()));
    }
    assert_eq!(read_control(&bx), before);
}

#[tokio::test]
async fn outbound_cold_start_yields_while_retiring_exited_writer() {
    let (mut fixture, _) = recording_box().await;
    clear_stand_in_shim(&mut fixture);
    let bx = &fixture.box_impl;
    let state = BoxState::new();
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    let mut record: serde_json::Value = serde_json::from_str(PENDING).unwrap();
    record["pending"]["process"] = serde_json::json!({"pid":pid, "started_at":Utc::now()});
    put_control(bx, &record);
    let mut config = bx.config.clone();
    config.options.rootfs =
        RootfsSpec::RootfsPath(config.box_home.join("missing-rootfs").display().to_string());
    let builder =
        crate::litebox::init::BoxBuilder::new(bx.runtime.clone(), config, state, None).unwrap();
    let writer = database(bx);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let holder = tokio::task::spawn_blocking(move || {
        let released = wait.recv_timeout(Duration::from_secs(1)).is_ok();
        writer.execute_batch("ROLLBACK").unwrap();
        released
    });
    // Only the timer on this worker can release SQLite before its busy timeout.
    let (result, ()) = tokio::join!(biased;
        builder.build(false, CancellationToken::new()),
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = release.send(());
        }
    );
    assert!(result.is_err(), "missing rootfs must prevent launch");
    assert_eq!(
        read_control(bx),
        None,
        "cold preflight blocked the timer that releases the writer"
    );
    assert!(holder.await.unwrap());
}

fn disabled() -> OutboundNetworkConfig {
    OutboundNetworkConfig {
        mode: NetworkMode::Disabled,
        ..Default::default()
    }
}

async fn check_details(bx: &BoxImpl, expected: &OutboundNetworkConfig) {
    let body: String = database(bx)
        .query_row(
            "SELECT json_extract(json, '$.outbound_policy') FROM box_state WHERE id = ?1",
            [bx.id().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        &serde_json::from_str::<OutboundNetworkConfig>(&body).unwrap(),
        expected
    );
    for handle in [bx, &reacquire(bx)] {
        let info = BoxBackend::info(handle).await.unwrap();
        let details = info.network.unwrap().outbound;
        assert_eq!(details.mode, expected.mode);
        assert_eq!(details.allow_net, expected.allow_net);
        assert_eq!(details.deny_net, expected.deny_net);
    }
}

fn reject_save(bx: &BoxImpl) {
    database(bx)
        .execute_batch(
            "CREATE TRIGGER reject_prepare BEFORE UPDATE ON box_state
        BEGIN INSERT INTO missing_table VALUES (1); END;",
        )
        .unwrap();
}

#[tokio::test]
async fn outbound_retry_requires_uncertain_nic() {
    for (message, retry) in [
        ("outbound policy application is pending", false),
        ("read failed", false),
        ("outbound policy application is uncertain", true),
    ] {
        let (fixture, backend) = recording_box().await;
        let bx = fixture.box_impl.as_ref();
        let prior = OutboundNetworkConfig::default();
        bx.update_outbound(prior.clone()).await.unwrap();
        backend.0.lock().unwrap().read_error = Some(message);
        let result = bx.update_outbound(disabled()).await;
        if retry {
            assert!(matches!(result, Err(BoxliteError::InvalidArgument(_))));
            let explicit = OutboundNetworkConfig {
                deny_net: Some(vec![]),
                ..disabled()
            };
            bx.update_outbound(explicit.clone()).await.unwrap();
            check_details(bx, &disabled()).await;
            assert_eq!(backend.0.lock().unwrap().writes, vec![prior, explicit]);
        } else {
            assert!(result.unwrap_err().to_string().contains(message));
            check_details(bx, &prior).await;
            assert_eq!(backend.0.lock().unwrap().writes, vec![prior]);
        }
    }
}

#[tokio::test]
async fn outbound_failed_or_impossible_restore_reports_uncertainty() {
    for writable in [true, false] {
        let (fixture, backend) = recording_box().await;
        let bx = fixture.box_impl.as_ref();
        let saved = OutboundNetworkConfig::default();
        bx.update_outbound(saved.clone()).await.unwrap();
        let mut previous = saved.clone();
        if !writable {
            previous.allow_net.push("*.".into());
        }
        {
            let mut proxy = backend.0.lock().unwrap();
            proxy.live = previous.clone();
            proxy.reject = Some(previous.clone());
        }
        reject_save(bx);
        let error = bx.update_outbound(disabled()).await.unwrap_err();
        assert!(
            error.to_string().contains("live policy is uncertain"),
            "{error}"
        );
        check_details(bx, &saved).await;
        assert_eq!(backend.outbound().await.unwrap(), disabled());
        let mut expected = vec![saved, disabled()];
        if writable {
            expected.push(previous);
        }
        assert_eq!(backend.0.lock().unwrap().writes, expected);
    }
}

#[tokio::test]
async fn outbound_unknown_sqlite_commit_reads_the_actual_row_without_replaying() {
    for abort in [false, true] {
        let (fixture, backend) = recording_box().await;
        let bx = fixture.box_impl.as_ref();
        let saved = OutboundNetworkConfig::default();
        bx.update_outbound(saved.clone()).await.unwrap();
        if abort {
            database(bx)
                .execute_batch(
                    "CREATE TRIGGER reject_policy BEFORE UPDATE ON box_state
                BEGIN SELECT RAISE(ABORT, 'abort policy'); END;",
                )
                .unwrap();
        }
        if !abort {
            bx.runtime
                .box_manager
                .store()
                .hide_outbound_result
                .store(true, Ordering::SeqCst);
        }
        let err = bx.update_outbound(disabled()).await.unwrap_err();
        assert!(err.to_string().contains("uncertain"), "{err}");
        assert_eq!(bx.state.read().outbound_policy.as_ref(), Some(&saved));
        let expected = if abort { saved } else { disabled() };
        check_details(bx, &expected).await;
        assert_eq!(backend.outbound().await.unwrap(), disabled());
        assert_eq!(backend.0.lock().unwrap().writes.len(), 2);
    }
}

#[tokio::test]
async fn outbound_prepare_error_restores_live_predecessor_once() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let prior = OutboundNetworkConfig {
        allow_net: vec!["a.example".into()],
        ..Default::default()
    };
    backend.set_outbound(&prior).await.unwrap();
    reject_save(bx);
    assert!(bx.update_outbound(disabled()).await.is_err());
    assert_eq!(
        backend.0.lock().unwrap().writes,
        vec![prior.clone(), disabled(), prior]
    );
}

#[tokio::test]
async fn outbound_cancel_during_put_keeps_lock_until_saved() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.clone();
    bx.update_outbound(disabled()).await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    backend.0.lock().unwrap().applied = Some(barrier.clone());
    let caller = bx.clone();
    let task = tokio::spawn(async move { caller.update_outbound(Default::default()).await });
    tokio::time::timeout(Duration::from_secs(3), barrier.wait())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let probe = || BoxImpl::try_with_operation(&bx.runtime, bx.id(), || Ok(()));
    assert!(
        matches!(probe(), Err(BoxliteError::InvalidState(_))),
        "lost lock during PUT"
    );
    barrier.wait().await;
    tokio::time::timeout(Duration::from_secs(3), bx.with_operation(async { Ok(()) }))
        .await
        .unwrap()
        .unwrap();
    probe().unwrap();
    check_details(&bx, &OutboundNetworkConfig::default()).await;
    assert_eq!(backend.0.lock().unwrap().writes.len(), 2);
}

#[tokio::test]
async fn outbound_detached_writer_keeps_home_locked() {
    use crate::runtime::lock::RuntimeLock;
    for stage in ["put", "save", "rollback"] {
        let (mut fixture, backend) = recording_box().await;
        assert!(fixture.box_impl.config.options.detach);
        let home = std::mem::replace(&mut fixture._temp_dir, tempfile::tempdir().unwrap());
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        if stage == "put" {
            backend.0.lock().unwrap().applied = Some(barrier.clone());
        } else {
            Arc::get_mut(&mut fixture.box_impl)
                .unwrap()
                .outbound_before_persist = Some(barrier.clone());
        }
        if stage == "rollback" {
            reject_save(&fixture.box_impl);
        }
        let bx = fixture.box_impl.clone();
        let caller = tokio::spawn(async move { bx.update_outbound(disabled()).await });
        let wait = || tokio::time::timeout(Duration::from_secs(5), barrier.wait());
        wait().await.unwrap();
        if stage == "rollback" {
            backend.0.lock().unwrap().applied = Some(barrier.clone());
            wait().await.unwrap();
            wait().await.unwrap();
        }
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        drop(fixture);
        assert!(
            matches!(RuntimeLock::acquire(home.path()), Err(BoxliteError::Internal(message))
            if message.contains("already using directory")),
            "home released during {stage}"
        );
        wait().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while RuntimeLock::acquire(home.path()).is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            backend.0.lock().unwrap().writes.len(),
            if stage == "rollback" { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn outbound_cancel_during_put_queues_both_stop_and_replacement() {
    let (fixture, backend) = recording_box().await;
    let bx = &fixture.box_impl;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    backend.0.lock().unwrap().applied = Some(barrier.clone());
    let caller = bx.clone();
    let task = tokio::spawn(async move { caller.update_outbound(disabled()).await });
    tokio::time::timeout(Duration::from_secs(3), barrier.wait())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut next = std::pin::pin!(bx.update_outbound(Default::default()));
    let mut stop = std::pin::pin!(bx.stop());
    assert!(futures::poll!(&mut next).is_pending());
    assert!(futures::poll!(&mut stop).is_pending());
    assert_eq!(backend.0.lock().unwrap().writes, [disabled()]);
    barrier.wait().await;
    let (replacement, stopped) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(next, stop) })
            .await
            .unwrap();
    stopped.unwrap();
    let saved = reacquire(bx);
    assert_eq!(saved.state.read().status, BoxStatus::Stopped);
    let expected = match replacement {
        Ok(()) => vec![disabled(), Default::default()],
        Err(BoxliteError::InvalidState(_)) => vec![disabled()],
        Err(other) => panic!("unexpected replacement error: {other}"),
    };
    assert_eq!(saved.state.read().outbound_policy.as_ref(), expected.last());
    assert_eq!(backend.0.lock().unwrap().writes, expected);
}

#[tokio::test]
async fn outbound_cancelled_caller_cannot_release_admission_during_save() {
    let (mut fixture, backend) = recording_box().await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    Arc::get_mut(&mut fixture.box_impl)
        .unwrap()
        .outbound_before_persist = Some(barrier.clone());
    let bx = fixture.box_impl.clone();
    let writer = tokio::spawn(async move { bx.update_outbound(disabled()).await });
    tokio::time::timeout(Duration::from_secs(3), barrier.wait())
        .await
        .unwrap();
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    let bx = fixture.box_impl.as_ref();
    for action in [false, true] {
        let result = tokio::time::timeout(Duration::from_millis(40), async {
            if action {
                bx.stop().await.map(|_| ())
            } else {
                bx.update_outbound(Default::default()).await
            }
        })
        .await;
        assert!(result.is_err());
    }
    barrier.wait().await;
    tokio::time::timeout(Duration::from_secs(3), bx.with_operation(async { Ok(()) }))
        .await
        .unwrap()
        .unwrap();
    check_details(bx, &disabled()).await;
    assert_eq!(backend.0.lock().unwrap().writes.len(), 1);
}

// Serialized by the previous Runtime after a backend returned a pending result.
const PENDING: &str = r#"{"revision":"initial","pending":{"expected":"initial","candidate":{"policy":{"mode":"disabled","allow_net":[]},"revision":"rev-b"}}}"#;

fn put_control(bx: &BoxImpl, control: &serde_json::Value) {
    database(bx)
        .execute(
            "UPDATE box_state SET json=json_set(json,'$.outbound_control',json(?1)) WHERE id=?2",
            rusqlite::params![control.to_string(), bx.id().as_str()],
        )
        .unwrap();
}

fn read_control(bx: &BoxImpl) -> Option<String> {
    database(bx)
        .query_row(
            "SELECT json -> '$.outbound_control' FROM box_state WHERE id=?1",
            [bx.id().as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn outbound_upgrade_blocks_unverified_attempts_without_changing_the_row() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let store = bx.runtime.box_manager.store();
    let mut record: serde_json::Value = serde_json::from_str(PENDING).unwrap();
    record["pending"]["process"] =
        serde_json::json!({"pid":std::process::id(), "started_at":chrono::Utc::now()});
    for revision in ["initial", "rev-b", "invalid token", "rev-c"] {
        record["pending"]["expected"] = "rev-b".into();
        record["pending"]["candidate"]["revision"] = revision.into();
        put_control(bx, &record);
        let before = read_control(bx);
        assert!(bx.update_outbound(disabled()).await.is_err());
        let error = store.prepare_outbound(bx.id().as_str(), true).unwrap_err();
        if revision == "rev-c" {
            assert!(
                matches!(&error, BoxliteError::InvalidState(reason) if reason.contains("unresolved outbound update"))
            );
        } else {
            assert!(
                matches!(&error, BoxliteError::Database(reason) if reason.contains("invalid outbound control"))
            );
        }
        assert!(error.to_string().contains(bx.id().as_str()));
        assert_eq!(read_control(bx), before);
    }
    for pid in [0, std::process::id(), u32::MAX] {
        record["pending"]["process"] =
            serde_json::json!({"pid":pid, "started_at":chrono::Utc::now()});
        put_control(bx, &record);
        assert!(store.prepare_outbound(bx.id().as_str(), true).is_err());
    }
    assert!(backend.0.lock().unwrap().writes.is_empty());
    assert!(BoxBackend::info(bx).await.is_ok());
}

#[tokio::test]
async fn outbound_upgrade_requires_an_exited_process_and_unchanged_evidence() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let store = bx.runtime.box_manager.store();
    let id = bx.id().as_str();
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    let mut record: serde_json::Value = serde_json::from_str(PENDING).unwrap();
    record["pending"]["process"] = serde_json::json!({"pid":pid, "started_at":chrono::Utc::now()});
    let mut earlier = record["pending"].clone();
    earlier["candidate"]["revision"] = "rev-a".into();
    earlier["process"]["pid"] = std::process::id().into();
    record["earlier"] = serde_json::json!([earlier]);
    put_control(bx, &record);
    assert!(store.prepare_outbound(id, true).is_err());
    record["earlier"][0]["process"]["pid"] = pid.into();
    put_control(bx, &record);
    assert!(bx.update_outbound(disabled()).await.is_err());
    assert!(backend.0.lock().unwrap().writes.is_empty());
    let before = read_control(bx);
    assert!(store.save_policy(id, &disabled(), None).is_err());
    assert_eq!(read_control(bx), before);
    assert!(store.prepare_outbound(id, true).unwrap().1.is_none());
    assert_eq!(read_control(bx), None);
    put_control(
        bx,
        &serde_json::json!({"revision":"settled","pending":null}),
    );
    bx.update_outbound(disabled()).await.unwrap();
    assert_eq!(read_control(bx), None);
    check_details(bx, &disabled()).await;
}

#[tokio::test]
async fn outbound_writer_timeout_restores_the_installed_policy() {
    let (fixture, backend) = recording_box().await;
    let bx = &fixture.box_impl;
    let _child = install_shim(bx);
    bx.update_outbound(disabled()).await.unwrap();
    let writer = database(bx);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let result = bx.update_outbound(OutboundNetworkConfig::default()).await;
    writer.execute_batch("ROLLBACK").unwrap();

    assert!(result.is_err());
    check_details(bx, &disabled()).await;
    assert_eq!(backend.outbound().await.unwrap(), disabled());
    assert_eq!(
        backend.0.lock().unwrap().writes,
        [disabled(), OutboundNetworkConfig::default(), disabled()]
    );
}

#[tokio::test]
async fn outbound_sqlite_contention_yields_on_single_thread() {
    let (fixture, _) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let conn = database(bx);
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (saved, ()) = tokio::join!(bx.update_outbound(disabled()), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        conn.execute_batch("ROLLBACK").unwrap();
    });
    saved.unwrap();
    check_details(bx, &disabled()).await;
}

#[tokio::test]
async fn outbound_rejects_persisted_paused_box() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let _child = install_shim(bx);
    let mut paused = bx.state.read().clone();
    paused.force_status(BoxStatus::Paused);
    bx.runtime.box_manager.save_box(bx.id(), &paused).unwrap();
    assert_eq!(bx.state.read().status, BoxStatus::Running);
    assert_eq!(
        bx.runtime.box_manager.update_box(bx.id()).unwrap().status,
        BoxStatus::Paused
    );

    let err = bx
        .update_outbound(disabled())
        .await
        .expect_err("persisted paused box must block outbound updates");
    assert!(
        matches!(err, BoxliteError::InvalidState(ref msg) if msg.contains("running box")),
        "unexpected error: {err:?}"
    );
    assert_eq!(bx.state.read().status, BoxStatus::Paused);
    assert!(backend.0.lock().unwrap().writes.is_empty());
}

#[tokio::test]
async fn outbound_native_replay_rejection_closes_live_network_only() {
    for (reason, close) in [
        ("native link unavailable before apply", true),
        ("too many open files", false),
    ] {
        let (fixture, backend) = recording_box().await;
        let bx = fixture.box_impl.as_ref();
        let saved = OutboundNetworkConfig::default();
        bx.update_outbound(saved.clone()).await.unwrap();
        {
            let mut proxy = backend.0.lock().unwrap();
            proxy.reject = Some(saved.clone());
            proxy.rejection = Some(reason);
        }
        reject_save(bx);
        let candidate = OutboundNetworkConfig {
            allow_net: vec!["test.example".into()],
            ..Default::default()
        };
        let error = bx.update_outbound(candidate.clone()).await.unwrap_err();
        check_details(bx, &saved).await;
        let mut writes = vec![saved.clone(), candidate.clone(), saved];
        if close {
            writes.push(disabled());
            assert_eq!(backend.outbound().await.unwrap(), disabled());
        } else {
            assert!(error.to_string().contains("live policy is uncertain"));
            assert_eq!(backend.outbound().await.unwrap(), candidate);
        }
        assert_eq!(backend.0.lock().unwrap().writes, writes);
    }
}

#[tokio::test]
async fn outbound_creation_and_update_reserve_room_for_restoration() {
    let (fixture, backend) = recording_box().await;
    let bx = &fixture.box_impl;
    for (rule, denies) in [
        ("a.test", None),
        ("a.test:443", None),
        ("a.test", Some(vec![])),
    ] {
        let mut policy = OutboundNetworkConfig {
            allow_net: vec![rule.into()],
            deny_net: denies,
            ..Default::default()
        };
        let limit = if policy.deny_net.is_some() {
            65536
        } else {
            65522
        };
        let len = serde_json::to_vec(&policy).unwrap().len();
        policy.allow_net[0].push_str(&" ".repeat(limit - len));
        let create = |p: &OutboundNetworkConfig| {
            BoxOptions {
                network: crate::NetworkSpec::Enabled {
                    allow_net: p.allow_net.clone(),
                },
                deny_net: p.deny_net.clone(),
                ..Default::default()
            }
            .sanitize_create()
        };
        create(&policy).unwrap();
        bx.update_outbound(policy.clone()).await.unwrap();
        let saved = policy.clone().for_storage();
        let writes = backend.0.lock().unwrap().writes.len();
        let mut oversized = policy.clone();
        oversized.allow_net[0].push(' ');
        assert!(
            create(&oversized).is_err(),
            "creation accepts {rule} above rollback limit"
        );
        assert!(matches!(
            bx.update_outbound(oversized).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
        assert_eq!(backend.0.lock().unwrap().writes.len(), writes);
        assert_eq!(backend.outbound().await.unwrap(), policy);
        check_details(bx, &saved).await;
    }
}

#[tokio::test]
async fn outbound_oversized_predecessor_does_not_block_replacement_or_disable() {
    for candidate in [
        disabled(),
        OutboundNetworkConfig {
            allow_net: vec!["example.org".into()],
            ..Default::default()
        },
    ] {
        for fail in [false, true] {
            let (fixture, backend) = recording_box().await;
            let bx = &fixture.box_impl;
            let saved = OutboundNetworkConfig::default();
            bx.update_outbound(saved.clone()).await.unwrap();
            {
                let mut proxy = backend.0.lock().unwrap();
                proxy.live.allow_net = vec!["api.example.com".into(); 18_000];
                proxy.writes.clear();
            }
            if fail {
                reject_save(bx);
            }
            let result = bx.update_outbound(candidate.clone()).await;
            if fail {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("live policy is uncertain")
                );
                check_details(bx, &saved).await;
            } else {
                result.unwrap();
                check_details(bx, &candidate).await;
            }
            assert_eq!(backend.outbound().await.unwrap(), candidate);
            assert_eq!(
                backend.0.lock().unwrap().writes.as_slice(),
                std::slice::from_ref(&candidate)
            );
        }
    }
}

#[tokio::test]
async fn outbound_first_deny_save_failure_explicitly_restores_old_rules() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let mut saved = OutboundNetworkConfig {
        allow_net: vec!["a.example".into()],
        ..Default::default()
    };
    let len = serde_json::to_vec(&saved).unwrap().len();
    saved.allow_net[0].push_str(&" ".repeat(65_522 - len));
    bx.update_outbound(saved.clone()).await.unwrap();
    reject_save(bx);
    let denied = OutboundNetworkConfig {
        deny_net: Some(vec!["a.example:8443".into()]),
        ..Default::default()
    };
    assert!(bx.update_outbound(denied.clone()).await.is_err());
    let restored = OutboundNetworkConfig {
        deny_net: Some(vec![]),
        ..saved.clone()
    };
    check_details(bx, &saved).await;
    assert_eq!(backend.outbound().await.unwrap(), restored);
    assert_eq!(serde_json::to_vec(&restored).unwrap().len(), 65_536);
    assert_eq!(backend.0.lock().unwrap().writes, [saved, denied, restored]);
}

#[tokio::test]
async fn outbound_never_replays_historical_ports_as_new_grants() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    backend
        .0
        .lock()
        .unwrap()
        .live
        .allow_net
        .push("api.example.com:8443".into());
    reject_save(bx);
    let err = bx.update_outbound(disabled()).await.unwrap_err();
    assert!(err.to_string().contains("live policy is uncertain"));
    assert_eq!(backend.0.lock().unwrap().writes, [disabled()]);
}

#[tokio::test]
async fn outbound_omission_protects_both_saved_and_live_deny_lists() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let deny = OutboundNetworkConfig {
        deny_net: Some(vec!["192.0.2.8:443".into()]),
        ..Default::default()
    };
    let plain = OutboundNetworkConfig::default();
    let clear = OutboundNetworkConfig {
        deny_net: Some(vec![]),
        ..Default::default()
    };
    for (saved, live) in [(&deny, &plain), (&plain, &deny)] {
        bx.update_outbound(if saved.has_denies() {
            deny.clone()
        } else {
            clear.clone()
        })
        .await
        .unwrap();
        backend.0.lock().unwrap().live = live.clone();
        assert!(matches!(
            bx.update_outbound(plain.clone()).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
        check_details(bx, saved).await;
        assert_eq!(&backend.outbound().await.unwrap(), live);
    }
    bx.update_outbound(clear).await.unwrap();
    check_details(bx, &plain).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn managed_bridge_roundtrip_requires_exact_durable_grant() {
    managed_roundtrip(UpdateCase::ClearDenials).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn managed_bridge_rejection_preserves_the_predecessor_for_retry() {
    managed_roundtrip(UpdateCase::Rejected).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn managed_bridge_live_abort_inspects_the_predecessor_and_stops_only_the_installed_attempt() {
    managed_roundtrip(UpdateCase::Abort).await;
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn managed_bridge_keeps_unmarked_port_text_across_binding_changes() {
    managed_roundtrip(UpdateCase::Unmarked).await;
}

#[cfg(feature = "gvproxy")]
enum UpdateCase {
    Unmarked,
    ClearDenials,
    Rejected,
    Abort,
}

#[cfg(feature = "gvproxy")]
async fn managed_roundtrip(case: UpdateCase) {
    use crate::net::gvproxy::managed::ManagedLaunch;
    use serde_json::{Value, json};
    let legacy = matches!(case, UpdateCase::Unmarked);
    let rule = if legacy {
        "example.org:443"
    } else {
        "example.com"
    };
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
    {
        let mut state = original.state.write();
        if legacy {
            original
                .runtime
                .box_manager
                .save_outbound(
                    original.id(),
                    &OutboundNetworkConfig {
                        allow_net: vec![rule.into()],
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        state.set_pid(Some(fixture._shim.0.id()));
        original
            .runtime
            .box_manager
            .save_box(original.id(), &state)
            .unwrap();
    }
    original.layout.prepare().unwrap();
    let backend = GvproxyBackend::from_config(&NetworkBackendConfig {
        outbound_disabled: false,
        socket_path: original.layout.net_backend_socket_path(),
        allow_net: if legacy {
            vec![rule.to_owned()]
        } else {
            vec![]
        }
        .into(),
        secrets: vec![],
        ca_dir: original.layout.ca_dir(),
        rate_limit: Default::default(),
    });
    let (_instance, _) = GvproxyInstance::from_launch(
        &backend.spec(),
        Some(&ManagedLaunch {
            recovery_gate: None,
            route: None,
            udp: None,
        }),
    )
    .unwrap();
    let bx = reacquire(original);
    attach_test_vm(&bx, original, &backend);
    let inspect = r#"{"operation":"inspect"}"#;
    let initial: Value = serde_json::from_str(&bx.runner_proxy(inspect).await.unwrap()).unwrap();
    if legacy {
        assert_eq!(initial["policy"]["allow_net"], json!([rule]));
        assert!(initial["policy"].get("deny_net").is_none());
        assert_eq!(
            bx.state.read().outbound_policy.as_ref().unwrap().allow_net,
            vec![rule]
        );
    }
    let gate = json!({"epoch":initial["recovery_gate"]["epoch"],"generation":initial["recovery_gate"]["generation"]});
    let binding = json!({"epoch":gate["epoch"],"registration_id":"proxy"});
    let owner = json!({"runner":"runner","organization":"org","gate":gate,"attempt":"bind","binding":binding,"udp":"proxy"});
    let bind = json!({
        "operation":"apply","owner":owner,"previous":initial["attempt"],"expected":initial["policy"],
        "policy":{"mode":"enabled","allow_net":[rule],"udp":"proxy"},
        "route":{"binding":binding,"scheme":"https","host":"proxy.example.org","port":443,
        "credential":{"username":"proxy-user","password":"canary-secret"},
        "doh_url":"https://dns.google/dns-query","doh_address":"8.8.8.8:443"}
    });
    let store = bx.runtime.box_manager.store();
    let id = bx.id().as_str();
    let mut stale = bind.clone();
    stale["expected"]["mode"] = "disabled".into();
    assert!(bx.runner_proxy(&stale.to_string()).await.is_err());
    assert_eq!(store.proxy_pin(id).unwrap(), None);
    let abort = json!({"operation":"abort_update","owner":owner,"predecessor":null,
        "previous":initial["attempt"],"expected":initial["policy"]});
    if matches!(case, UpdateCase::Abort) {
        let receipt = bx.runner_proxy(&abort.to_string()).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&receipt).unwrap(), initial);
        assert_eq!(bx.state.read().status, BoxStatus::Running);
        assert_eq!(store.proxy_pin(id).unwrap(), None);
    }
    if matches!(case, UpdateCase::Rejected) {
        let mut invalid = bind.clone();
        invalid["route"]["doh_address"] = "127.0.0.1:443".into();
        assert!(bx.runner_proxy(&invalid.to_string()).await.is_err());
        assert_eq!(store.proxy_pin(id).unwrap(), None);
        assert_eq!(
            backend.proxy_receipt().await.unwrap().attempt,
            initial["attempt"]
        );
    }
    let result = bx.runner_proxy(&bind.to_string()).await.unwrap();
    assert!(!result.contains("canary-secret"));
    let closed: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(closed["proxy_udp"]["phase"], "installed_closed");
    assert_eq!(closed["policy"], bind["policy"]);
    if matches!(case, UpdateCase::Abort) {
        let mut wrong = abort.clone();
        wrong["owner"]["runner"] = "other".into();
        assert!(bx.runner_proxy(&wrong.to_string()).await.is_err());
        assert_eq!(bx.state.read().status, BoxStatus::Running);
        assert_eq!(backend.proxy_receipt().await.unwrap().attempt, "bind");
        let stopped = bx.runner_proxy(&abort.to_string()).await.unwrap();
        assert_eq!(stopped, r#"{"stopped":true}"#);
        let saved = store.load_state(id).unwrap().unwrap();
        assert_eq!(saved.status, BoxStatus::Stopped);
        assert!(saved.pid.is_none());
        assert_eq!(store.proxy_pin(id).unwrap(), None);
        assert_eq!(
            reacquire(original)
                .runner_proxy(&abort.to_string())
                .await
                .unwrap(),
            stopped
        );
        return;
    }
    assert_eq!(
        store
            .load_state(id)
            .unwrap()
            .unwrap()
            .outbound_policy
            .unwrap()
            .allow_net,
        vec![rule]
    );
    assert!(
        !serde_json::to_string(&store.proxy_pin(id).unwrap())
            .unwrap()
            .contains("canary-secret")
    );
    let release = json!({"operation":"gate","owner":owner,"action":"release_udp",
        "relay":{"epoch":gate["epoch"],"generation":closed["proxy_udp"]["generation"]}});
    for field in ["runner", "organization", "attempt"] {
        let mut other = release.clone();
        other["owner"][field] = "stale".into();
        assert!(bx.runner_proxy(&other.to_string()).await.is_err());
    }
    let recovered = reacquire(original);
    let opened = recovered.runner_proxy(&release.to_string()).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&opened).unwrap()["proxy_udp"]["phase"],
        "open"
    );
    assert_eq!(
        opened,
        recovered.runner_proxy(&release.to_string()).await.unwrap()
    );
    let mut unbound = owner.clone();
    unbound["binding"] = Value::Null;
    unbound["udp"] = Value::Null;
    unbound["attempt"] = "clear".into();
    let mut clear = json!({"operation":"apply","owner":unbound,"previous":"bind",
        "expected":closed["policy"],"policy":{"mode":"enabled","allow_net":[rule]},"route":null});
    if legacy {
        let mut replace = bind.clone();
        replace["previous"] = "bind".into();
        replace["expected"] = closed["policy"].clone();
        replace["owner"]["attempt"] = "rebind".into();
        replace["owner"]["binding"]["registration_id"] = "another".into();
        replace["route"]["binding"] = replace["owner"]["binding"].clone();
        let rebound: Value =
            serde_json::from_str(&recovered.runner_proxy(&replace.to_string()).await.unwrap())
                .unwrap();
        assert_eq!(rebound["policy"], closed["policy"]);
        let grant = json!({"operation":"gate", "action":"release_udp", "owner":replace["owner"],
            "relay":{"epoch":gate["epoch"],"generation":rebound["proxy_udp"]["generation"]}});
        recovered.runner_proxy(&grant.to_string()).await.unwrap();
        clear["previous"] = "rebind".into();
    }
    if matches!(case, UpdateCase::ClearDenials) {
        clear["policy"]["deny_net"] = json!([]);
    }
    let mut incomplete = clear.clone();
    incomplete.as_object_mut().unwrap().remove("route");
    assert!(
        recovered
            .runner_proxy(&incomplete.to_string())
            .await
            .is_err(),
        "omission cannot authorize unbind"
    );
    let status = recovered.runner_proxy(&clear.to_string()).await.unwrap();
    assert!(
        serde_json::from_str::<Value>(&status).unwrap()["policy"]
            .get("deny_net")
            .is_none()
    );
    assert!(
        store
            .load_state(id)
            .unwrap()
            .unwrap()
            .outbound_policy
            .unwrap()
            .deny_net
            .is_none()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&status).unwrap()["recovery_gate"]["unbind_pending"],
        true
    );
    assert!(recovered.runner_proxy(&release.to_string()).await.is_err());
    assert!(backend.set_outbound(&disabled()).await.is_err());
    let mut settle = json!({"operation":"gate","owner":unbound,"action":"settle_unbind"});
    if legacy {
        settle["policy"] = clear["policy"].clone();
    }
    let settled = recovered.runner_proxy(&settle.to_string()).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&settled).unwrap()["recovery_gate"]["unbind_pending"],
        false
    );
    assert_eq!(store.proxy_pin(id).unwrap(), None);
    if legacy {
        assert_eq!(
            recovered.runner_proxy(&settle.to_string()).await.unwrap(),
            settled
        );
        drop(_instance);
        let saved = store
            .load_state(id)
            .unwrap()
            .unwrap()
            .outbound_policy
            .unwrap();
        let mut spec = backend.spec();
        spec.allow_net = crate::net::StartupRules::saved(saved.allow_net, saved.deny_net);
        let (_restarted, _) = GvproxyInstance::from_launch(
            &spec,
            Some(&ManagedLaunch {
                recovery_gate: None,
                route: None,
                udp: None,
            }),
        )
        .unwrap();
        let after = backend.proxy_receipt().await.unwrap();
        assert_eq!(after.policy.allow_net, vec![rule]);
        assert_eq!(after.policy.deny_net, None);
    }
}

#[cfg(feature = "gvproxy")]
#[tokio::test]
async fn managed_bridge_stopped_abort_replays_only_the_exact_restored_policy() {
    use serde_json::json;
    let (mut fixture, _) = recording_box().await;
    let bx = cold_handle(&mut fixture);
    let mut state = bx.state.read().clone();
    state.mark_stop();
    bx.runtime.box_manager.save_box(bx.id(), &state).unwrap();
    let bx = reacquire(&bx);
    let store = bx.runtime.box_manager.store();
    let id = bx.id().as_str();
    let owner = json!({"organization":"org","runner":"r","attempt":"bind",
        "gate":{"epoch":"boot","generation":"start"},
        "binding":{"epoch":"boot","registration_id":"p"},"udp":"blocked"});
    let pending = store
        .begin_proxy(
            id,
            None,
            serde_json::from_value(owner.clone()).unwrap(),
            Some("start".into()),
            Default::default(),
        )
        .unwrap();
    let abort = json!({"operation":"abort_update","owner":owner,"previous":"start",
        "predecessor":null,"expected":{"mode":"enabled","allow_net":["example.org"]}});
    let mut stale = abort.clone();
    stale["owner"]["attempt"] = "other".into();
    assert!(bx.runner_proxy(&stale.to_string()).await.is_err());
    assert_eq!(store.proxy_pin(id).unwrap(), Some(pending));
    assert_eq!(
        bx.runner_proxy(&abort.to_string()).await.unwrap(),
        r#"{"stopped":true}"#
    );
    let recovered = reacquire(&bx);
    assert!(store.proxy_pin(id).unwrap().is_none());
    assert_eq!(
        recovered
            .state
            .read()
            .outbound_policy
            .as_ref()
            .unwrap()
            .allow_net,
        ["example.org"]
    );
    assert_eq!(
        recovered.runner_proxy(&abort.to_string()).await.unwrap(),
        r#"{"stopped":true}"#
    );
    let source = tempfile::tempdir().unwrap();
    store
        .update_mounts(id, |mounts| {
            mounts.declare(crate::litebox::mounts::MountOptions {
                source: source.path().to_owned(),
                target: "/data".into(),
                read_only: true,
                managed_volume: None,
                sub_path: None,
            });
            Ok(())
        })
        .unwrap();
    assert!(store.mounts(id).unwrap().is_added("/data"));
    let recovered = reacquire(&recovered);
    assert_eq!(
        recovered
            .runner_proxy(&abort.to_string())
            .await
            .expect("a stopped mount change must preserve the abort receipt"),
        r#"{"stopped":true}"#
    );
    let mut changed = abort;
    changed["expected"]["allow_net"] = json!([]);
    assert!(recovered.runner_proxy(&changed.to_string()).await.is_err());
}

#[tokio::test]
async fn managed_bridge_cold_start_cannot_skip_a_pending_pin() {
    use crate::net::gvproxy::managed::{ManagedProxyIdentity, ManagedRecoveryGateId, ProxyUdp};
    let (mut fixture, _) = recording_box().await;
    let bx = cold_handle(&mut fixture);
    let store = bx.runtime.box_manager.store();
    let id = bx.id().as_str();
    let operation = crate::db::proxy::Operation {
        organization: "org".into(),
        runner: "r".into(),
        attempt: "bind".into(),
        gate: ManagedRecoveryGateId {
            epoch: "one".into(),
            generation: "start".into(),
        },
        binding: Some(ManagedProxyIdentity {
            epoch: "one".into(),
            registration_id: "p".into(),
        }),
        udp: Some(ProxyUdp::Blocked),
    };
    let pending = store
        .begin_proxy(
            id,
            None,
            operation,
            Some("start".into()),
            Default::default(),
        )
        .unwrap();
    let err = bx.start().await.unwrap_err();
    assert!(err.to_string().contains("fresh proxy grant"), "{err}");
    assert_eq!(store.proxy_pin(id).unwrap(), Some(pending));
}
