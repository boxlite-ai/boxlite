use super::*;
use crate::VerifiedRunner;
use cp_contracts::dispatch::RegisterRunnerRequest;
use std::sync::Arc;
use uuid::Uuid;

fn registration(store: &RunnerStore) -> (RegisterRunnerRequest, VerifiedRunner) {
    let verified = VerifiedRunner {
        binary_digest: format!("sha256:{}", "c".repeat(64)),
        project_id: "test".into(),
        zone: "local-a".into(),
        vm_instance_id: "778899".into(),
        data_disk_ref: "disks/test".into(),
        drain_plan_id: None,
        control: ControlState {
            control_version: 1,
            ..Default::default()
        },
    };
    let request = RegisterRunnerRequest {
        runner_id: verified.runner_id(&store.cache.env),
        runner_process_id: Uuid::new_v4().to_string(),
        rpc_addr: "127.0.0.1:9000".into(),
        identity_proof: vec![1],
        disk_identity: "disk".into(),
        protocol_version: "dispatch-v1".into(),
        runtime_version: "test".into(),
        physical: Some(cp_contracts::dispatch::Resources {
            cpu_milli: 2000,
            mem_mib: 2048,
            disk_bytes: 4096,
        }),
        stream_epoch: 1,
        boot_seq: 4,
        image_digest: format!("sha256:{}", "a".repeat(64)),
        binary_digest: verified.binary_digest.clone(),
        supported_wire_formats: vec!["prost-v1".into()],
        ..Default::default()
    };
    (request, verified)
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn registration_requires_a_discoverable_runner() {
    let store = isolated_store().await;
    let (request, verified) = registration(&store);
    let [seq, _] = store.stream_keys().unwrap();
    store
        .cache
        .eval::<String>(
            "return redis.call('set',KEYS[1],'invalid')",
            std::slice::from_ref(&seq),
            &[],
        )
        .await
        .unwrap();
    assert!(
        store
            .register(request.clone(), verified.clone())
            .await
            .is_err(),
        "registration acknowledged despite a failed publication"
    );
    store
        .cache
        .eval::<i32>("return redis.call('del',KEYS[1])", &[seq], &[])
        .await
        .unwrap();
    let reply = store.register(request, verified).await.unwrap();
    assert_eq!(store.changes(0, 1).await.unwrap(), [(1, reply.runner_id)]);
    store.cache.db.close().await.unwrap();
}

async fn isolated_store() -> RunnerStore {
    let url = std::env::var("CP_VALKEY_URL").unwrap();
    assert_eq!(url::Url::parse(&url).unwrap().host_str(), Some("127.0.0.1"));
    let db = cp_valkey::Valkey::connect(&url, &Default::default())
        .await
        .unwrap();
    RunnerStore {
        private_port: None,
        exits: tokio::sync::mpsc::channel(1).0,
        catalog: crate::store::catalog::Catalog::new(),
        overcommit: Overcommit::default(),
        minimum_score: 1,
        cache: Cache::new(
            Arc::new(db),
            Uuid::new_v4().simple().to_string(),
            "local".into(),
            1,
        )
        .unwrap(),
    }
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn reservation_hints_merge_only_pending_ids_and_drain_on_shutdown() {
    let store = isolated_store().await;
    let (tx, rx) = mpsc::channel(3);
    for id in ["a", "b", "a"] {
        store.notify_reservation(&tx, id).await;
    }
    assert_eq!(store.watermark().await.unwrap(), 0);
    // No consumer yet: the fourth hint must publish synchronously.
    store.notify_reservation(&tx, "full").await;
    assert_eq!(store.changes(0, 1).await.unwrap(), [(1, "full".into())]);
    let stop = CancellationToken::new();
    stop.cancel();
    store.clone().publish_hints(rx, stop).await;
    assert_eq!(store.watermark().await.unwrap(), 3);
    assert_eq!(
        store.changes(1, 3).await.unwrap(),
        [(2, "a".into()), (3, "b".into())]
    );
    store.notify_reservation(&tx, "a").await;
    assert_eq!(store.changes(3, 4).await.unwrap(), [(4, "a".into())]);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn reservation_lease_preserves_the_checked_identity_and_prefix() {
    let store = isolated_store().await;
    let (req, _) = registration(&store);
    let target = Target {
        runner: req.runner_id,
        process: req.runner_process_id,
        stream: req.stream_epoch,
        ledger: store.cache.epoch,
        acked_before: 2,
        revision: 4,
        heartbeat: 3,
        policy_version: 1,
        control_rev: 5,
        hold: "hold".into(),
        token: "token".into(),
    };
    let until = crate::now() + 30_000;
    let lease = store.bound_lease(&target, 7, &req.rpc_addr, until).unwrap();
    assert!(lease.covers(&target.runner, until));
    assert!(!lease.covers(&target.runner, until + 1));
    assert_eq!(lease.host.process, target.process);
    assert_eq!(lease.host.control.control_version, target.control_rev);
    assert_eq!(lease.host.position.acked_seq, 7);
    assert!(
        store
            .bound_lease(&target, 7, "192.0.2.1:9000", until)
            .is_none()
    );
    assert!(
        store
            .bound_lease(&target, 7, "127.0.0.1:0", until)
            .is_none()
    );
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn independent_regional_cursors_detect_a_trimmed_prefix() {
    let store = isolated_store().await;
    store.notify("r1").await;
    let first = store.watermark().await.unwrap();
    store.notify("r2").await;
    store.notify("r3").await;
    assert_eq!(
        store.changes(first, 3).await.unwrap(),
        [(2, "r2".into()), (3, "r3".into())]
    );
    assert_eq!(store.changes(0, 3).await.unwrap().len(), 3);
    assert_eq!(store.changes(first, 2).await.unwrap(), [(2, "r2".into())]);
    let keys = store.stream_keys().unwrap();
    store
        .cache
        .eval::<i32>("return redis.call('xdel',KEYS[2],'2-0')", &keys, &[])
        .await
        .unwrap();
    assert!(store.changes(first, 3).await.is_err());
    let after = store.watermark().await.unwrap();
    store.notify("r4").await;
    assert_eq!(store.changes(after, 4).await.unwrap(), [(4, "r4".into())]);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn registration_must_match_verified_cloud_identity_and_disk() {
    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    let reg = store.cache.key(Key::Registration(&req.runner_id)).unwrap();
    let mut another = verified.clone();
    another.project_id = "other".into();
    let mut invalid_id = verified.clone();
    invalid_id.vm_instance_id = "0".into();
    let mut outside = verified.clone();
    outside.zone = "other-a".into();
    for (mut request, identity) in [
        (req.clone(), another),
        (req.clone(), invalid_id),
        (req.clone(), outside),
    ] {
        if identity.project_id == verified.project_id {
            request.runner_id = identity.runner_id(&store.cache.env);
        }
        let err = store.register(request, identity).await.unwrap_err();
        assert_eq!(err.status, 403);
    }
    assert!(store.directory().await.unwrap().is_empty());
    assert_eq!(store.watermark().await.unwrap(), 0);
    assert!(
        !store
            .cache
            .read::<bool>(redis::cmd("EXISTS").arg(&reg))
            .await
            .unwrap()
    );
    store.register(req.clone(), verified.clone()).await.unwrap();
    let mut swapped = verified.clone();
    swapped.data_disk_ref = "disks/swapped".into();
    assert_eq!(
        store
            .register(req.clone(), swapped)
            .await
            .unwrap_err()
            .status,
        409
    );
    let fields: Fields = store
        .cache
        .read(redis::cmd("HGETALL").arg(reg))
        .await
        .unwrap();
    assert_eq!(fields["project_id"], verified.project_id);
    assert_eq!(fields["zone"], verified.zone);
    assert_eq!(fields["vm_instance_id"], verified.vm_instance_id);
    assert_eq!(fields["data_disk_ref"], verified.data_disk_ref);
    assert_eq!(fields["rpc_version"], req.protocol_version);
    assert!(!fields.contains_key("identity_proof"));
    assert_eq!(fields["boot_seq"], "4");
    assert_eq!(fields["binary_digest"], verified.binary_digest);
    assert_eq!(fields["image_digest"], req.image_digest);
    assert_eq!(fields["supported_wire_formats"], r#"["prost-v1"]"#);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn registration_binds_boot_order_digest_and_wire_format_before_publication() {
    let store = isolated_store().await;
    let (request, verified) = registration(&store);
    let publish = async |req| store.register(req, verified.clone()).await;
    for invalid in [
        RegisterRunnerRequest {
            boot_seq: 0,
            ..request.clone()
        },
        RegisterRunnerRequest {
            image_digest: String::new(),
            ..request.clone()
        },
        RegisterRunnerRequest {
            binary_digest: format!("sha256:{}", "b".repeat(64)),
            ..request.clone()
        },
        RegisterRunnerRequest {
            supported_wire_formats: Vec::new(),
            ..request.clone()
        },
        RegisterRunnerRequest {
            supported_wire_formats: vec!["unsupported".into()],
            ..request.clone()
        },
    ] {
        assert!(publish(invalid).await.is_err());
    }
    assert!(store.directory().await.unwrap().is_empty());
    let first = publish(request.clone()).await.unwrap();
    assert_eq!(publish(request.clone()).await.unwrap(), first);
    let mut unseen = request.clone();
    unseen.runner_process_id = Uuid::new_v4().to_string();
    for seq in [3, 4] {
        unseen.boot_seq = seq;
        assert_eq!(publish(unseen.clone()).await.unwrap_err().status, 409);
    }
    let mut changed = request.clone();
    changed.boot_seq += 1;
    assert_eq!(publish(changed).await.unwrap_err().status, 409);
    unseen.boot_seq = 6;
    let next = publish(unseen.clone()).await.unwrap();
    assert_eq!(next.runner_process_id, unseen.runner_process_id);
    assert_eq!(next.position, first.position);
    assert_eq!(publish(request).await.unwrap_err().status, 409);
    store.cache.db.close().await.unwrap();
}

async fn heartbeat(store: &RunnerStore, id: &str, seq: u64, at: u64, process: &str) {
    store
        .cache
        .eval::<i32>(
            "return redis.call('hset',KEYS[1],'runner_id',ARGV[1],'runner_process_id',ARGV[2],
             'region_id','local','stream_epoch','1','ledger_epoch','1',
             'heartbeat_seq',ARGV[3],'heartbeat_at_ms',ARGV[4],'heartbeat_valid_until_ms',ARGV[5],
             'snapshot_seq',ARGV[3],'snapshot_at_ms',ARGV[4],'snapshot_valid_until_ms',ARGV[5])",
            &[store.cache.key(Key::Snapshot(id)).unwrap()],
            &[
                id,
                process,
                &seq.to_string(),
                &at.to_string(),
                &(at + 60_000).to_string(),
            ],
        )
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn binding_traces_only_the_first_renewal_for_a_heartbeat() {
    use crate::recorder;
    use cp_common::telemetry::{Service, Telemetry};
    use std::sync::Mutex;

    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    store.register(req.clone(), verified).await.unwrap();
    let id = &req.runner_id;
    heartbeat(&store, id, 1, crate::now(), &req.runner_process_id).await;

    let spans = Arc::new(Mutex::new(Vec::new()));
    let received = spans.clone();
    let sink = recorder::Server::start(move |req| {
        let data: serde_json::Value = serde_json::from_slice(req.body()).unwrap();
        let batch = data["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        received.lock().unwrap().extend_from_slice(batch);
        recorder::reply(200, "{}")
    })
    .await;
    let (telemetry, exporter) = Telemetry::init(Service::Api, &sink.url, 1000, 16).unwrap();
    BindRunner
        .trace_for_test(&telemetry, async {
            store.host(id).await?;
            store.host(id).await
        })
        .await
        .unwrap();
    exporter
        .shutdown(std::time::Duration::from_secs(3))
        .await
        .unwrap();
    store.cache.db.close().await.unwrap();
    let spans = spans.lock().unwrap();
    let children = spans
        .iter()
        .filter(|s| s["name"] == "api.renew_route")
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 1);
    let parent = spans
        .iter()
        .find(|s| s["name"] == "api.bind_runner")
        .unwrap();
    assert_eq!(children[0]["parentSpanId"], parent["spanId"]);
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn a_heartbeat_renews_once_and_expiry_requires_reverification() {
    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    let id = &req.runner_id;
    let reg = store.cache.key(Key::Registration(id)).unwrap();
    let heartbeat = store.cache.key(Key::Snapshot(id)).unwrap();
    let beat = async |seq, at, process: &str| self::heartbeat(&store, id, seq, at, process).await;
    let expiry = async || {
        store
            .cache
            .read::<u64>(redis::cmd("HGET").arg(&reg).arg("route_until_ms"))
            .await
            .unwrap()
    };
    store.register(req.clone(), verified.clone()).await.unwrap();
    assert_eq!(expiry().await, 0);
    assert!(store.host(id).await.is_err());
    let now = crate::now();
    let process = &req.runner_process_id;
    // The RPC can wait in a proxy after the API captured its timestamp.
    // The deadline has passed on the host slot by the time Lua runs.
    beat(1, now - 65_000, process).await;
    let delayed: u64 = store
        .cache
        .eval(
            concat!(
                include_str!("../route.lua"),
                "\n",
                "return route(KEYS[1],KEYS[2],ARGV[1],'1',ARGV[2],'local','1',tonumber(ARGV[3]))"
            ),
            &[reg.clone(), heartbeat.clone()],
            &[process, id, &(now - 10_000).to_string()],
        )
        .await
        .unwrap();
    assert_eq!(delayed, 0, "expired in transit");
    assert_eq!(expiry().await, 0);
    beat(1, now - 2000, process).await;
    store.snapshots(std::slice::from_ref(id)).await.unwrap();
    assert_eq!(expiry().await, now + 58_000);
    beat(1, now - 1000, process).await;
    store.snapshots(std::slice::from_ref(id)).await.unwrap();
    assert_eq!(expiry().await, now + 58_000);
    beat(2, now - 1000, &Uuid::new_v4().to_string()).await;
    store.snapshots(std::slice::from_ref(id)).await.unwrap();
    assert_eq!(expiry().await, now + 58_000);
    beat(2, now - 1000, process).await;
    store.snapshots(std::slice::from_ref(id)).await.unwrap();
    assert_eq!(expiry().await, now + 59_000);
    store
        .cache
        .eval::<i32>(
            "return redis.call('hset',KEYS[1],'route_until_ms',ARGV[1])",
            std::slice::from_ref(&reg),
            &[(now - 1).to_string().as_str()],
        )
        .await
        .unwrap();
    beat(3, now, process).await;
    assert!(store.host(id).await.is_err());
    assert_eq!(expiry().await, now - 1);
    store.register(req.clone(), verified).await.unwrap();
    store.snapshots(std::slice::from_ref(id)).await.unwrap();
    assert_eq!(expiry().await, now + 60_000);
    assert_eq!(store.host(id).await.unwrap().process, *process);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn policy_keeps_last_valid_revision_and_distinguishes_create_from_start() {
    use crate::Action;
    use cp_contracts::config::PoolConfig;
    let store = isolated_store().await;
    let catalog = &store.catalog;
    let key = store.cache.key(Key::Regions).unwrap();
    let update = async |pool: &PoolConfig| {
        let fields = pool.fields().unwrap();
        let values = fields
            .iter()
            .flat_map(|(k, v)| [k.as_str(), v.as_str()])
            .collect::<Vec<_>>();
        store
            .cache
            .eval::<i32>(
                "redis.call('del',KEYS[1]) return redis.call('hset',KEYS[1],unpack(ARGV))",
                std::slice::from_ref(&key),
                &values,
            )
            .await
            .unwrap();
        catalog.refresh(&store.cache).await;
    };
    let mut pool = cp_contracts::samples::pool();
    update(&pool).await;
    assert_eq!(catalog.version(Action::Start), None);
    pool.regions[0].region_id = "local".into();
    pool.regions[0].zones = vec!["local-a".into()];
    pool.regions[0].policy_version = 4;
    pool.config_version = 2;
    update(&pool).await;
    assert_eq!(catalog.version(Action::Create), Some(4));
    pool.config_version = 1;
    pool.regions[0].policy_version = 5;
    update(&pool).await;
    assert_eq!(catalog.version(Action::Create), Some(4));
    pool.config_version = 3;
    pool.regions[0].policy_version = 3;
    update(&pool).await;
    assert_eq!(catalog.version(Action::Create), Some(4));
    pool.regions[0].policy_version = 5;
    pool.regions[0].allow_create = false;
    update(&pool).await;
    assert_eq!(catalog.version(Action::Create), None);
    assert_eq!(catalog.version(Action::Start), Some(5));
    store
        .cache
        .eval::<i32>("return redis.call('del',KEYS[1])", &[key], &[])
        .await
        .unwrap();
    catalog.refresh(&store.cache).await;
    assert_eq!(catalog.version(Action::Start), Some(5));
    assert_eq!(catalog.version(Action::Create), None);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn a_registration_cannot_transfer_a_live_drain_to_another_plan() {
    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    store.register(req.clone(), verified.clone()).await.unwrap();
    let change = crate::DrainChange {
        runner_id: req.runner_id.clone(),
        runner_process_id: req.runner_process_id.clone(),
        plan_id: "first".into(),
        control_rev: 1,
        draining: true,
    };
    assert_eq!(store.set_draining(&change).await.unwrap(), 2);
    let mut conflict = verified.clone();
    conflict.control.control_version = 3;
    conflict.control.draining = true;
    conflict.drain_plan_id = Some("other".into());
    assert_eq!(
        store
            .register(req.clone(), conflict)
            .await
            .unwrap_err()
            .status,
        409
    );
    let reply = store.register(req, verified).await.unwrap();
    assert_eq!(reply.control.unwrap().control_version, 2);
    let resume = crate::DrainChange {
        control_rev: 2,
        draining: false,
        ..change
    };
    assert_eq!(store.set_draining(&resume).await.unwrap(), 3);
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn invalid_ledger_revision_cannot_partially_publish_a_control_change() {
    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    store.register(req.clone(), verified).await.unwrap();
    let reg = store.cache.key(Key::Registration(&req.runner_id)).unwrap();
    let ledger = store.cache.key(Key::Ledger(&req.runner_id)).unwrap();
    let change = crate::DrainChange {
        runner_id: req.runner_id,
        runner_process_id: req.runner_process_id,
        plan_id: "plan".into(),
        control_rev: 1,
        draining: true,
    };
    for revision in ["x", "9007199254740991"] {
        store
            .cache
            .eval::<i32>(
                "return redis.call('hset',KEYS[1],'revision',ARGV[1])",
                std::slice::from_ref(&ledger),
                &[revision],
            )
            .await
            .unwrap();
        assert!(store.set_draining(&change).await.is_err());
        let unchanged: Fields = store
            .cache
            .read(redis::cmd("HGETALL").arg(&reg))
            .await
            .unwrap();
        assert_eq!(unchanged["control_rev"], "1");
        assert_eq!(unchanged["draining"], "0");
        assert!(!unchanged.contains_key("drain_plan_id"));
    }
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn registration_rejects_an_ambiguous_process_or_missing_physical_disk() {
    let store = isolated_store().await;
    let (request, verified) = registration(&store);
    for process in [Uuid::nil().to_string(), Uuid::new_v4().simple().to_string()] {
        let mut invalid = request.clone();
        invalid.runner_process_id = process;
        assert!(store.register(invalid, verified.clone()).await.is_err());
    }
    let mut no_disk = request;
    no_disk.physical.as_mut().unwrap().disk_bytes = 0;
    assert!(store.register(no_disk, verified).await.is_err());
    assert!(store.directory().await.unwrap().is_empty());
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn batched_holds_recheck_capacity_and_replay_once() -> Result<(), Box<dyn std::error::Error>>
{
    use cp_contracts::redis::{HashRecord, native::RunnerSnapshot};
    use cp_valkey::Effect;
    let store = isolated_store().await;
    let (request, verified) = registration(&store);
    let runner = request.runner_id.clone();
    let process = request.runner_process_id.clone();
    store.register(request, verified).await?;
    let cache = &store.cache;
    let at = crate::now();
    let sample = RunnerSnapshot {
        runner_id: runner.clone(),
        runner_process_id: process.clone(),
        region_id: "local".into(),
        stream_epoch: 1,
        ledger_epoch: 1,
        applied_control_rev: Some(1),
        heartbeat_seq: 1,
        heartbeat_at_ms: at,
        heartbeat_valid_until_ms: at + 60_000,
        snapshot_seq: 1,
        snapshot_at_ms: at,
        snapshot_valid_until_ms: at + 60_000,
        health: "ready".into(),
        accepting_create: true,
        physical: cp_contracts::types::Resources {
            cpu_milli: 2000,
            memory_mib: 2048,
            disk_bytes: 4096,
        },
        ..Default::default()
    };
    let ledger = cache.key(Key::Ledger(&runner))?;
    let set = redis::cmd("HSET")
        .arg(cache.key(Key::Snapshot(&runner))?)
        .arg(sample.fields()?)
        .arg(&["capabilities", "[]", "draining", "0", "cpu_load_avg", "0"][..])
        .clone();
    let version = redis::cmd("HSET")
        .arg(&ledger)
        .arg("policy_version")
        .arg(1)
        .clone();
    for value in cache.db.pipeline(vec![set, version], Effect::Write).await? {
        value.extract_error()?;
    }
    let reserve = async |id: &str, cpu: &str| -> ResultOf<i32> {
        let (accepted, _, _) = cache
            .reserve::<(i32, u64, Option<redis::Value>)>(
                Some(&runner),
                [
                    cache.key(Key::Registration(&runner))?,
                    cache.key(Key::Snapshot(&runner))?,
                    ledger.clone(),
                    cache.key(Key::Hold(&runner, id, 1))?,
                    cache.key(Key::Uncovered(&runner))?,
                ],
                [
                    "bind",
                    &process,
                    "1",
                    "1",
                    "0",
                    "1",
                    &at.to_string(),
                    "org",
                    id,
                    "Create",
                    id,
                    "token",
                    cpu,
                    "128",
                    "0",
                    id,
                    "1",
                    "1",
                    "10000",
                    "10000",
                    "1",
                    "[]",
                    &runner,
                    "local",
                    "0",
                    "1",
                    "1",
                ],
            )
            .await?;
        Ok(accepted)
    };
    // The first request takes the idle path. The remaining requests enter the
    // same host batch before this single-threaded runtime polls its flush.
    let (large, first, replay, over, last) = tokio::join!(biased;
        reserve("large","3000"),reserve("first","1500"),reserve("first","1500"),
        reserve("over","600"),reserve("last","500"));
    assert_eq!([large?, first?, replay?, over?, last?], [0, 1, 1, 0, 1]);
    let held: (i32, i32) = cache
        .eval(
            "return redis.call('HMGET',KEYS[1],'held_cpu_milli','holds')",
            &[ledger],
            &[],
        )
        .await?;
    assert_eq!(held, (2000, 2));
    cache.db.close().await?;
    Ok(())
}
