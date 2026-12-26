use super::*;
use crate::VerifiedRunner;
use cp_contracts::dispatch::RegisterRunnerRequest;
use std::sync::Arc;
use uuid::Uuid;

fn registration(store: &RunnerStore) -> (RegisterRunnerRequest, VerifiedRunner) {
    let verified = VerifiedRunner {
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
    assert!(!fields.contains_key("boot_seq"));
    assert!(!fields.contains_key("binary_digest"));
    store.cache.db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn a_heartbeat_renews_once_and_expiry_requires_reverification() {
    let store = isolated_store().await;
    let (req, verified) = registration(&store);
    let id = &req.runner_id;
    let reg = store.cache.key(Key::Registration(id)).unwrap();
    let heartbeat = store.cache.key(Key::Snapshot(id)).unwrap();
    let beat = async |seq: u64, at: u64, process: &str| {
        store.cache.eval::<i32>(
            "return redis.call('hset',KEYS[1],'runner_id',ARGV[1],'runner_process_id',ARGV[2],
             'region_id','local','stream_epoch','1','heartbeat_seq',ARGV[3],'heartbeat_ts',ARGV[4])",
            std::slice::from_ref(&heartbeat), &[id,process,&seq.to_string(),&at.to_string()]).await.unwrap();
    };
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
