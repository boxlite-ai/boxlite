//! Read saved Box details independently from live gvproxy state.
//! Real gvproxy covers startup rules. A recording backend injects network errors.
use super::*;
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

fn attach_test_vm(bx: &BoxImpl, original: &BoxImpl, backend: &GvproxyBackend) {
    let live = LiveState::new(
        std::sync::Arc::new(std::sync::Mutex::new(Box::new(InfoTestHandler(0)))),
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

#[tokio::test]
async fn outbound_recovery_replaces_legacy_rules_installed_at_boot() {
    let rules = [
        "api.example.com.:443",
        "*.example.net:https",
        "[api.example.org]:443",
    ];
    replace_installed_rules(rules.map(str::to_string).to_vec(), false).await;
}

#[tokio::test]
async fn outbound_recovery_replaces_unrepresentable_rules_installed_at_boot() {
    replace_installed_rules(vec!["*.".to_string()], false).await;
}

#[tokio::test]
async fn outbound_recovery_replaces_large_rules_installed_at_boot() {
    let rules = vec!["api.example.com".to_string(); 18_000];
    assert!(serde_json::to_vec(&rules).unwrap().len() > 256 * 1024);
    replace_installed_rules(rules, false).await;
}

async fn replace_installed_rules(rules: Vec<String>, valid_new_rules: bool) {
    let fixture = running_box_for_start_test(Arc::new(StartGate::default())).await;
    let original = &fixture.box_impl;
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
    assert_eq!(installed.validate().is_ok(), valid_new_rules);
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
    live: OutboundNetworkConfig,
    writes: Vec<OutboundNetworkConfig>,
    read_error: Option<&'static str>,
    reject: Option<OutboundNetworkConfig>,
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
        if let Some(message) = proxy.read_error.take() {
            return Err(BoxliteError::Network(message.into()));
        }
        Ok(proxy.live.clone())
    }
    async fn set_outbound(&self, value: &OutboundNetworkConfig) -> BoxliteResult<()> {
        let mut proxy = self.0.lock().unwrap();
        proxy.writes.push(value.clone());
        if proxy.reject.as_ref() == Some(value) {
            return Err(BoxliteError::Network("restore failed".into()));
        }
        proxy.live = value.clone();
        Ok(())
    }
}

async fn recording_box() -> (StartFixture, Recorder) {
    let recorder = Recorder::default();
    let fixture = running_box_for_start_test_with_live(Arc::new(StartGate::default()), |live| {
        live.network = Some(Arc::new(recorder.clone()));
    })
    .await;
    (fixture, recorder)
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
        assert_eq!(
            details.deny_net,
            expected.deny_net.clone().unwrap_or_default()
        );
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
        bx.runtime
            .box_manager
            .store()
            .hide_outbound_result
            .store(true, Ordering::SeqCst);
        let err = bx.update_outbound(disabled()).await.unwrap_err();
        assert!(err.to_string().contains("uncertain"), "{err}");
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
    for revision in ["initial", "rev-b", "invalid token", "rev-c"] {
        record["pending"]["expected"] = "rev-b".into();
        record["pending"]["candidate"]["revision"] = revision.into();
        put_control(bx, &record);
        let before = read_control(bx);
        assert!(bx.update_outbound(disabled()).await.is_err());
        let error = store.prepare_outbound(bx.id().as_str(), true).unwrap_err();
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
    assert!(store.prepare_outbound(id, true).unwrap().is_none());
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
async fn outbound_first_deny_save_failure_explicitly_restores_old_rules() {
    let (fixture, backend) = recording_box().await;
    let bx = fixture.box_impl.as_ref();
    let saved = OutboundNetworkConfig {
        allow_net: vec!["a.example".into()],
        ..Default::default()
    };
    bx.update_outbound(saved.clone()).await.unwrap();
    reject_save(bx);
    let denied = OutboundNetworkConfig {
        deny_net: Some(vec!["a.example:8443".into()]),
        ..saved.clone()
    };
    assert!(bx.update_outbound(denied.clone()).await.is_err());
    let restored = OutboundNetworkConfig {
        deny_net: Some(vec![]),
        ..saved.clone()
    };
    check_details(bx, &saved).await;
    assert_eq!(backend.outbound().await.unwrap(), restored);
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
