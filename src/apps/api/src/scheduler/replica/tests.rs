use super::*;
use crate::store::Cache;
use cp_contracts::{
    dispatch::{RegisterRunnerRequest, Resources},
    redis::{HashRecord, Key, native::RunnerSnapshot},
};
use cp_valkey::{Effect, Valkey};
use uuid::Uuid;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn registered_host() -> Test<(RunnerStore, Arc<Valkey>, String, String)> {
    let url = std::env::var("CP_VALKEY_URL")?;
    let endpoint = url::Url::parse(&url)?;
    assert_eq!(endpoint.scheme(), "redis");
    assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    let db = Arc::new(Valkey::connect(&url, &Default::default()).await?);
    let env = Uuid::new_v4().simple().to_string();
    let store = RunnerStore {
        private_port: None,
        exits: mpsc::channel(1).0,
        catalog: crate::store::catalog::Catalog::new(),
        cache: Cache::new(db.clone(), env.clone(), "local".into(), 1)?,
        overcommit: crate::Overcommit::default(),
        minimum_score: 1,
    };
    let verified = crate::VerifiedRunner {
        binary_digest: format!("sha256:{}", "a".repeat(64)),
        project_id: "test".into(),
        zone: "local-a".into(),
        vm_instance_id: "123456".into(),
        data_disk_ref: "disks/test".into(),
        drain_plan_id: None,
        control: cp_contracts::dispatch::ControlState {
            control_version: 1,
            ..Default::default()
        },
    };
    let id = verified.runner_id(&env);
    let process = Uuid::new_v4().to_string();
    store
        .register(
            RegisterRunnerRequest {
                runner_id: id.clone(),
                runner_process_id: process.clone(),
                rpc_addr: "127.0.0.1:9000".into(),
                identity_proof: vec![1],
                disk_identity: "disk".into(),
                protocol_version: "dispatch-v1".into(),
                runtime_version: "test".into(),
                physical: Some(Resources {
                    cpu_milli: 2000,
                    mem_mib: 2048,
                    disk_bytes: 4096,
                }),
                stream_epoch: 1,
                boot_seq: 1,
                image_digest: format!("sha256:{}", "b".repeat(64)),
                binary_digest: verified.binary_digest.clone(),
                supported_wire_formats: vec!["prost-v1".into()],
                ..Default::default()
            },
            verified,
        )
        .await?;
    let at = crate::now();
    let snapshot = RunnerSnapshot {
        runner_id: id.clone(),
        runner_process_id: process,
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
        accepting_start: true,
        accepting_create: true,
        physical: cp_contracts::types::Resources {
            cpu_milli: 2000,
            memory_mib: 2048,
            disk_bytes: 4096,
        },
        ..Default::default()
    };
    let mut sample = redis::cmd("HSET");
    sample
        .arg(Key::Snapshot(&id).name(&env)?)
        .arg(snapshot.fields()?)
        .arg(&["capabilities", "[]", "draining", "0", "cpu_load_avg", "0"][..]);
    let ledger = Key::Ledger(&id).name(&env)?;
    let mut occupy = redis::cmd("HSET");
    occupy
        .arg(&ledger)
        .arg(&["held_cpu_milli", "2000", "policy_version", "1"][..]);
    for value in db.pipeline(vec![sample, occupy], Effect::Write).await? {
        value.extract_error()?;
    }
    Ok((store, db, env, id))
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn concurrent_refreshes_share_progress_even_beyond_one_batch() -> Test {
    let (store, db, _, id) = registered_host().await?;
    let tasks = TaskTracker::new();
    let stop = CancellationToken::new();
    let replica = Replica::new(store, &tasks, stop.clone());
    let calls = (0..256).map(|_| replica.refresh());
    let results =
        tokio::time::timeout(Duration::from_secs(3), futures::future::join_all(calls)).await?;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 256);
    assert!(replica.hosts.borrow().contains_key(&id));
    stop.cancel();
    tasks.close();
    tasks.wait().await;
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn staggered_refreshes_only_wake_waiters_on_a_changed_snapshot() -> Test {
    let (store, db, env, id) = registered_host().await?;
    let ledger = Key::Ledger(&id).name(&env)?;
    let tasks = TaskTracker::new();
    let stop = CancellationToken::new();
    let replica = Replica::new(store.clone(), &tasks, stop.clone());
    let mut first = replica.hosts.clone();
    let peer = Replica::new(store.clone(), &tasks, stop.clone());
    let mut second = peer.hosts.clone();
    replica.refresh().await?;
    assert!(first.borrow_and_update().contains_key(&id));
    peer.refresh().await?;
    assert!(second.borrow_and_update().contains_key(&id));

    // Only a directory scan will hit WRONGTYPE. The feed and host keys work.
    db.eval(
        "return redis.call('set',KEYS[1],'unavailable')",
        &[&Key::Directory("local").name(&env)?],
        &[],
    )
    .await?
    .extract_error()?;
    peer.refresh()
        .await
        .expect("a healthy replica must not enumerate the region");
    assert!(
        !first.has_changed()?,
        "the second waiter woke the first with an identical full pool"
    );
    replica.refresh().await?;
    assert!(
        !second.has_changed()?,
        "the first waiter woke the second with no new capacity"
    );

    db.eval(
        "return redis.call('hset',KEYS[1],'held_cpu_milli',0,'held_estimate_cpu_milli',0,'revision',3)",
        &[&ledger],
        &[],
    )
    .await?
    .extract_error()?;
    store.notify(&id).await;
    tokio::try_join!(replica.refresh(), peer.refresh())?;
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::try_join!(first.changed(), second.changed())
    })
    .await??;
    assert!(first.borrow().contains_key(&id));
    assert!(second.borrow().contains_key(&id));
    stop.cancel();
    tasks.close();
    tasks.wait().await;
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn a_registration_outside_the_default_tag_is_not_ranked() -> Test {
    let (store, db, env, id) = registered_host().await?;
    let reg = Key::Registration(&id).name(&env)?;
    db.eval(
        "return redis.call('hset',KEYS[1],'tag','other')",
        &[&reg],
        &[],
    )
    .await?
    .extract_error()?;
    let tasks = TaskTracker::new();
    let stop = CancellationToken::new();
    let replica = Replica::new(store, &tasks, stop.clone());
    replica.refresh().await?;
    assert!(!replica.hosts.borrow().contains_key(&id));
    stop.cancel();
    tasks.close();
    tasks.wait().await;
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn first_direct_heartbeat_reaches_a_warm_replica_without_a_directory_scan() -> Test {
    let (store, db, env, id) = registered_host().await?;
    let snapshot = Key::Snapshot(&id).name(&env)?;
    db.eval(
        "return redis.call('hdel',KEYS[1],'heartbeat_seq')",
        &[&snapshot],
        &[],
    )
    .await?
    .extract_error()?;
    let tasks = TaskTracker::new();
    let stop = CancellationToken::new();
    let replica = Replica::new(store.clone(), &tasks, stop.clone());
    replica.refresh().await?;
    let mut hosts = replica.hosts.clone();
    assert!(hosts.borrow_and_update().is_empty());
    let cursor = store.watermark().await?;
    db.eval(
        "return redis.call('set',KEYS[1],'unavailable')",
        &[&Key::Directory("local").name(&env)?],
        &[],
    )
    .await?
    .extract_error()?;
    db.eval(
        "return redis.call('hset',KEYS[1],'heartbeat_seq',2,'snapshot_seq',2)",
        &[&snapshot],
        &[],
    )
    .await?
    .extract_error()?;
    tokio::time::timeout(Duration::from_secs(3), hosts.changed()).await??;
    assert!(hosts.borrow().contains_key(&id));
    assert_eq!(store.watermark().await?, cursor);
    stop.cancel();
    tasks.close();
    tasks.wait().await;
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn waiting_for_the_first_heartbeat_does_not_reload_an_unchanged_host() -> Test {
    let (store, db, env, id) = registered_host().await?;
    let hb = Key::Snapshot(&id).name(&env)?;
    db.eval("return redis.call('del',KEYS[1])", &[&hb], &[])
        .await?
        .extract_error()?;
    let (tx, hosts) = watch::channel(Arc::new(Hosts::new()));
    let mut progress = Progress::default();
    progress.advance(&store, &tx, true).await?;
    assert!(hosts.borrow().is_empty());
    let mut changed = HashSet::new();
    progress.check_versions(&store, &mut changed).await?;
    assert!(changed.is_empty(), "reloaded an unchanged registration");
    db.eval(
        "return redis.call('hset',KEYS[1],'heartbeat_seq','1')",
        &[&hb],
        &[],
    )
    .await?
    .extract_error()?;
    progress.check_versions(&store, &mut changed).await?;
    assert!(changed.contains(&id));
    db.close().await?;
    Ok(())
}
