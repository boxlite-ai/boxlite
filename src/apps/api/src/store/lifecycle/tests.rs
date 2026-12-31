use super::*;
use crate::store::operation::{Phase, Target};
use serde_json::json;
use uuid::Uuid;

#[path = "../../../../crates/clients/database/tests/support/mod.rs"]
mod support;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn fixture() -> Test<(LifecycleStore, Operation, ExecutionResult)> {
    let url = url::Url::parse(&std::env::var("CP_DATABASE_URL")?)?;
    assert_eq!(url.scheme(), "postgres");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.query().is_none() && url.port().is_some());
    let db = Database::connect(
        url.as_str(),
        &cp_database::Config {
            max_connections: 1,
            ..Default::default()
        },
    )
    .await?;
    let store = LifecycleStore::primary(db, "local".into(), 8)?;
    let org = Uuid::new_v4().to_string();
    let id = Uuid::new_v4().simple().to_string()[..12].to_string();
    let op = Operation {
        org: org.clone(),
        id: "create".into(),
        hash: "create-hash".into(),
        pod: "api".into(),
        box_id: id.clone(),
        action: Action::Create,
        rev: 1,
        phase: Phase::Dispatched,
        deadline: crate::now() + 5000,
        queue_deadline: crate::now() + 4000,
        round_id: 1,
        attempt: 1,
        target: Some(Target {
            runner: Uuid::new_v4().to_string(),
            process: "p".into(),
            stream: 1,
            ledger: 1,
            acked_before: 0,
            revision: 1,
            heartbeat: 1,
            policy_version: 1,
            control_rev: 1,
            hold: "hold".into(),
            token: "token".into(),
        }),
        amount: Resources {
            cpu_milli: 1000,
            memory_mib: 1024,
            disk_bytes: 10 << 30,
        },
        required_caps: vec![],
        creation: String::new(),
        owner: 1,
        runner: String::new(),
        box_op_seq: 1,
        instance: String::new(),
        epoch: 0,
        body: json!({"box_id":id}),
        status: 0,
        result_version: 0,
        keyed: true,
        quota_hold_id: None,
        denial: None,
        recovery: None,
        cleanup_alerted_at: None,
    };
    let started = ExecutionResult {
        org_id: org.clone(),
        operation_id: op.id.clone(),
        attempt_no: 1,
        box_id: id.clone(),
        runner_id: op.target()?.runner.clone(),
        runner_process_id: "p".into(),
        run_epoch: 1,
        instance_id: "instance".into(),
        result_id: "started".into(),
        wire_version: 1,
        result_version: 1,
        box_op_seq: 1,
        outcome: ExecutionOutcome::Succeeded as i32,
        ..Default::default()
    };
    Ok((store, op, started))
}

fn follow(create: &Operation, action: Action) -> Operation {
    let mut op = create.clone();
    op.action = action;
    op.creation = create.id.clone();
    op.id = "follow".into();
    op.box_op_seq = 2;
    op
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn in_flight_operations_keep_their_sequence_after_upgrade() -> Test {
    let (store, create, _) = fixture().await?;
    let stop = follow(&create, Action::Stop);
    let mut data = serde_json::to_value(&stop)?;
    assert_eq!(data["box_op_seq"], 2);
    assert!(data.get("version").is_none());
    data["version"] = data.as_object_mut().unwrap().remove("box_op_seq").unwrap();
    assert_eq!(serde_json::from_value::<Operation>(data)?, stop);
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn fresh_creation_skips_the_primary_read() -> Test {
    let (store, op, started) = fixture().await?;
    store.commit_creation(&op, &started).await?;
    // One connection sees every statement, including prepared statement reuse.
    let locks: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(generic_plans + custom_plans),0)::bigint
         FROM pg_prepared_statements WHERE statement LIKE '%pg_advisory_xact_lock%'
         AND statement NOT LIKE '%pg_prepared_statements%'",
    )
    .fetch_one(store.db.pool())
    .await?;
    assert_eq!(
        locks, 0,
        "Create must not execute an advisory lock statement"
    );
    let reads = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT coalesce(sum(generic_plans + custom_plans),0)::bigint
             FROM pg_prepared_statements WHERE statement LIKE 'SELECT %'
             AND statement LIKE '%FROM box_lifecycle %' AND statement NOT LIKE '%pg_prepared_statements%'",
        ).fetch_one(store.db.pool())
    };
    let fresh = reads().await?;
    assert_eq!(store.creation(&op).await?.unwrap().result, started);
    assert_eq!((fresh, reads().await?), (0, 1));
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn creation_preserves_full_proof_and_optional_name() -> Test {
    for name in [
        None,
        Some(json!(null)),
        Some(json!("build-box")),
        Some(json!(42)),
    ] {
        let (store, mut op, started) = fixture().await?;
        op.body["metadata"] = json!({"labels":["build","test"],"nested":{"enabled":true}});
        if let Some(name) = name {
            op.body["name"] = name;
        }
        assert!(store.commit_creation(&op, &started).await?.is_none());
        let saved_name: Option<String> =
            sqlx::query_scalar("SELECT name FROM box_lifecycle WHERE box_id=$1")
                .bind(&op.box_id)
                .fetch_one(store.db.pool())
                .await?;
        assert_eq!(saved_name.as_deref(), op.body["name"].as_str());
        let saved = store.creation(&op).await?.unwrap();
        assert_eq!(saved.result, started);
        assert_eq!(saved.response(), &op.body);
        assert!(saved.matches(&op)?);
        assert_eq!(saved.recovery().status, 201);
        let replay = store.commit_creation(&op, &started).await?.unwrap();
        assert_eq!(replay.result, started);
        assert_eq!(replay.response(), &op.body);
        op.body["metadata"] = json!({"different":true});
        assert!(store.commit_creation(&op, &started).await.is_err());
        store.close().await;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn failed_creation_preserves_its_null_body_for_replay() -> Test {
    let (store, mut op, mut result) = fixture().await?;
    op.body = Value::Null;
    result.outcome = ExecutionOutcome::Failed as i32;
    result.error_code = "startup_failed".into();
    result.instance_id.clear();
    for _ in 0..2 {
        let saved = store.commit_creation(&op, &result).await?.unwrap();
        assert_eq!(saved.result, result);
        assert_eq!(saved.response(), &Value::Null);
        assert_eq!(saved.recovery().status, 503);
    }
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn admitted_creation_survives_a_disconnected_waiter() -> Test {
    let (store, mut op, started) = fixture().await?;
    op.body["name"] = json!("disconnected-box");
    op.body["metadata"] = json!({"labels":["retained"]});
    let held = store.db.pool().acquire().await?;
    {
        let mut pending = Box::pin(store.commit_creation(&op, &started));
        assert!(futures::poll!(&mut pending).is_pending());
    }
    drop(held);
    store.close().await;
    let saved = store.creation(&op).await?.unwrap();
    assert_eq!(saved.result, started);
    assert_eq!(saved.response(), &op.body);
    assert_eq!(saved.recovery().status, 201);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn lost_creation_commit_ack_recovers_the_full_proof() -> Test {
    recover_creation(false).await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn stalled_creation_reply_frees_the_only_connection_for_recovery() -> Test {
    tokio::time::timeout(std::time::Duration::from_secs(10), recover_creation(true)).await?
}

async fn recover_creation(stall: bool) -> Test {
    use std::{net::SocketAddr, time::Duration};
    use tokio::net::{TcpListener, TcpStream};

    let (store, mut op, started) = fixture().await?;
    store.close().await;
    store.db.close().await?;
    op.body["name"] = json!("recovered-box");
    op.body["metadata"] = json!({"labels":["retained"]});
    let mut url = support::local_url();
    let primary = SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    url.set_port(Some(listener.local_addr()?.port())).unwrap();
    url.set_query(Some("sslmode=disable"));
    let fault = tokio::spawn(async move {
        if stall {
            // Keep the client socket open without sending ReadyForQuery.
            let (mut client, _) = listener.accept().await?;
            assert!(support::forward_until_commit(&mut client, primary, b"INSERT ").await?);
            tokio::io::copy(&mut client, &mut tokio::io::sink()).await?;
        } else {
            support::drop_commit_ack(&listener, primary, b"INSERT ").await?;
        }
        let (mut downstream, _) = listener.accept().await?;
        let mut upstream = TcpStream::connect(primary).await?;
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
    });
    let db = Database::connect(
        url.as_str(),
        &cp_database::Config {
            max_connections: 1,
            statement_timeout: Duration::from_secs(1),
            ..Default::default()
        },
    )
    .await?;
    let store = LifecycleStore::primary(db, "local".into(), 8)?;
    let saved = store.commit_creation(&op, &started).await?.unwrap();
    assert_eq!(saved.result, started);
    assert_eq!(saved.response(), &op.body);
    assert_eq!(saved.recovery().status, 201);
    store.close().await;
    store.db.close().await?;
    tokio::time::timeout(Duration::from_secs(5), fault).await???;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn invalid_proof_cannot_get_a_fresh_success() -> Test {
    let (store, mut op, mut started) = fixture().await?;
    started.attempt_no += 1;
    assert!(store.commit_creation(&op, &started).await.is_err());
    started.attempt_no = op.attempt;
    op.body = json!({"box_id":"wrong"});
    assert!(store.commit_creation(&op, &started).await.is_err());
    assert!(store.creation(&op).await?.is_none());
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn duplicate_candidates_recover_the_same_committed_box() -> Test {
    let (store, op, started) = fixture().await?;
    let mut other = op.clone();
    other.box_id = Uuid::new_v4().simple().to_string()[..12].to_string();
    other.body = json!({"box_id":other.box_id});
    let mut second = started.clone();
    second.box_id = other.box_id.clone();
    second.result_id = "second".into();
    // Both jobs enter the queue before the single-threaded runtime polls the writer.
    let (a, b) = tokio::try_join!(
        store.commit_creation(&op, &started),
        store.commit_creation(&other, &second),
    )?;
    let winner = store.creation(&op).await?.unwrap();
    for saved in [a, b] {
        let saved = saved.expect("ambiguous batch must recover the winning proof");
        assert_eq!(saved.result, winner.result);
        assert_eq!(saved.response(), winner.response());
    }
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn fresh_creation_warms_only_an_empty_generation() -> Test {
    use crate::store::Cache;
    use cp_contracts::redis::Key;
    let url = std::env::var("CP_VALKEY_URL")?;
    assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
    let db = std::sync::Arc::new(cp_valkey::Valkey::connect(&url, &Default::default()).await?);
    for invalidated in [false, true] {
        let (mut store, op, started) = fixture().await?;
        let cache = Cache::new(
            db.clone(),
            Uuid::new_v4().simple().to_string(),
            "local".into(),
            1,
        )?;
        let key = cache.key(Key::Route(&op.org, "local", &op.box_id))?;
        if invalidated {
            cache.invalidate_route(&op.org, &op.box_id);
            cache.invalidations.close();
            cache.invalidations.wait().await;
            cache.invalidations.reopen();
        }
        store.cache = Some(cache.clone());
        store.commit_creation(&op, &started).await?;
        store.close().await;
        let fields: cp_contracts::redis::Fields =
            cache.read(redis::cmd("HGETALL").arg(key)).await?;
        assert!(fields.contains_key("generation"));
        assert_eq!(fields.contains_key("runner_id"), !invalidated);
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn concurrent_writers_recover_the_same_creation() -> Test {
    let (store, mut op, started) = fixture().await?;
    let other = Database::connect(&std::env::var("CP_DATABASE_URL")?, &Default::default()).await?;
    let peer = LifecycleStore::primary(other, "local".into(), 8)?;
    op.body["name"] = json!("concurrent-box");
    op.body["metadata"] = json!({"labels":["original"]});
    let (first, second) = tokio::try_join!(
        store.commit_creation(&op, &started),
        peer.commit_creation(&op, &started),
    )?;
    assert_eq!(
        usize::from(first.is_none()) + usize::from(second.is_none()),
        1
    );
    let saved = first.or(second).unwrap();
    assert_eq!(saved.result, started);
    assert_eq!(saved.response(), &op.body);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM box_lifecycle WHERE org_id=$1::text::uuid AND operation_id=$2",
    )
    .bind(&op.org)
    .bind(&op.id)
    .fetch_one(store.db.pool())
    .await?;
    assert_eq!(count, 1);
    store.close().await;
    peer.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn box_id_collision_cannot_replay_another_operation() -> Test {
    let (store, op, started) = fixture().await?;
    store.commit_creation(&op, &started).await?;
    let mut other = op.clone();
    other.id = "another-create".into();
    other.body["name"] = json!("collision");
    let mut result = started.clone();
    result.operation_id = other.id.clone();
    result.result_id = "collision".into();
    assert_eq!(
        store
            .commit_creation(&other, &result)
            .await
            .err()
            .unwrap()
            .status,
        422
    );
    assert!(store.creation(&other).await?.is_none());
    let original = store.creation(&op).await?.unwrap();
    assert_eq!(original.result, started);
    assert_eq!(original.response(), &op.body);
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn constraint_failure_does_not_discard_a_healthy_creation() -> Test {
    let (store, op, started) = fixture().await?;
    let mut invalid = op.clone();
    invalid.id.clear();
    invalid.box_id = Uuid::new_v4().simple().to_string()[..12].to_string();
    invalid.body["box_id"] = json!(invalid.box_id);
    let mut result = started.clone();
    result.operation_id.clear();
    result.box_id = invalid.box_id.clone();
    let (failed, healthy) = tokio::join!(
        store.commit_creation(&invalid, &result),
        store.commit_creation(&op, &started),
    );
    assert_eq!(failed.err().unwrap().status, 503);
    assert!(healthy?.is_none());
    let saved = store.creation(&op).await?.unwrap();
    assert_eq!(saved.result, started);
    assert_eq!(saved.response(), &op.body);
    assert!(store.creation(&invalid).await?.is_none());
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn late_stop_cannot_change_the_committed_create_reply() -> Test {
    let (store, op, started) = fixture().await?;
    store.commit_creation(&op, &started).await?;
    let stop = follow(&op, Action::Stop);
    store.intend(&stop).await?;
    assert!(store.has_intent(&stop).await?);
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 201);
    let mut stop = stop;
    let owner = store.read(&op.org, &op.box_id).await?.unwrap();
    stop.runner = owner.runner;
    stop.instance = owner.instance;
    stop.epoch = owner.epoch;
    stop.body["status"] = json!("stopped");
    let mut stopped = started.clone();
    stopped.operation_id = stop.id.clone();
    stopped.result_id = "stopped".into();
    stopped.box_op_seq = stop.box_op_seq;
    store.commit_change(&stop, &stopped).await?;
    assert_eq!(
        store.read(&op.org, &op.box_id).await?.unwrap().state,
        "STOPPED"
    );
    let saved = store.commit_creation(&op, &started).await?.unwrap();
    assert_eq!(saved.result, started);
    assert_eq!(saved.response(), &op.body);
    assert_eq!(saved.recovery().status, 201);
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn old_rows_still_recover_from_intents() -> Test {
    let (store, op, started) = fixture().await?;
    store.commit_creation(&op, &started).await?;
    sqlx::query("UPDATE box_lifecycle SET creation_superseded=NULL WHERE box_id=$1")
        .bind(&op.box_id)
        .execute(store.db.pool())
        .await?;
    let stop = follow(&op, Action::Stop);
    store.intend(&stop).await?;
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 409);
    store.cancel(&stop).await?;
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 201);
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn visible_delete_is_saved_by_creation_even_if_cancelled_later() -> Test {
    for before_commit in [false, true] {
        let (store, op, started) = fixture().await?;
        let delete = follow(&op, Action::Delete);
        store.intend(&delete).await?;
        if before_commit {
            store.cancel(&delete).await?;
        }
        store.commit_creation(&op, &started).await?;
        if !before_commit {
            store.cancel(&delete).await?;
        }
        let saved = store.creation(&op).await?.unwrap();
        assert_eq!(
            saved.recovery().status,
            if before_commit { 201 } else { 409 }
        );
        store.close().await;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn orphan_checks_live_claims_after_an_early_stop() -> Test {
    let (store, op, started) = fixture().await?;
    let stop = follow(&op, Action::Stop);
    store.intend(&stop).await?;
    store.commit_creation(&op, &started).await?;
    let mut candidate = op.clone();
    candidate.recovery = Some(store.creation(&op).await?.unwrap().recovery());
    candidate.box_id = Uuid::new_v4().simple().to_string()[..12].to_string();
    candidate.instance = "duplicate".into();
    candidate.target.as_mut().unwrap().runner = Uuid::new_v4().to_string();
    assert!(store.verify_orphan(&candidate).await.is_err());
    store.cancel(&stop).await?;
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 409);
    store.verify_orphan(&candidate).await?;
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn early_intent_lock_blocks_stop_but_not_creation() -> Test {
    let (store, op, started) = fixture().await?;
    let stop = follow(&op, Action::Stop);
    let other = Database::connect(&std::env::var("CP_DATABASE_URL")?, &Default::default()).await?;
    let intents = LifecycleStore::primary(other.clone(), "local".into(), 8)?;
    let mut tx = other.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("{}:{}", op.org, op.box_id))
        .execute(&mut *tx)
        .await?;
    let mut write = std::pin::pin!(intents.intend(&stop));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut write)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.commit_creation(&op, &started),
        )
        .await??
        .is_none()
    );
    tx.rollback().await?;
    write.await?;
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 201);
    intents.close().await;
    other.close().await?;
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn cancelling_before_or_after_intent_insert_releases_only_that_sequence_number() -> Test {
    let (store, mut op, started) = fixture().await?;
    let (org, id) = (op.org.clone(), op.box_id.clone());
    store.commit_creation(&op, &started).await?;
    let read = || store.read(&org, &id);
    crate::app::boxes::Core::pin(&mut op, read().await?.unwrap());
    op.action = Action::Stop;
    op.hash = "stop-hash".into();
    op.id = "delayed".into();
    // The worker's cancellation reaches PostgreSQL before the caller's INSERT.
    let delayed = store.intend(&op);
    store.cancel(&op).await?;
    let outcome = delayed.await;
    assert!(read().await?.unwrap().pending.is_none());
    assert_eq!(outcome.unwrap_err().status, 409);

    op.id = "timed-out".into();
    store.intend(&op).await?;
    assert!(store.has_intent(&op).await?);
    store.cancel(&op).await?;
    let expired = op.clone();
    op.id = "replacement".into();
    store.intend(&op).await?;
    store.cancel(&expired).await?;
    assert_eq!(read().await?.unwrap().pending, Some(op.id.clone()));
    store.cancel(&op).await?;
    assert!(read().await?.unwrap().pending.is_none());
    store.close().await;
    store.db.close().await?;
    Ok(())
}
