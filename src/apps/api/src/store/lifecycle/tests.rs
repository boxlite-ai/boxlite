use super::*;
use crate::store::operation::{Phase, Target};
use serde_json::json;
use uuid::Uuid;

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
        image: None,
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
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn catalog_handles_concurrent_first_boot_late_reports_quota_and_alias_changes() -> Test {
    use crate::store::{Cache, images::Images};
    let (store, mut op, mut started) = fixture().await?;
    let url = std::env::var("CP_VALKEY_URL")?;
    assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
    let kv = std::sync::Arc::new(cp_valkey::Valkey::connect(&url, &Default::default()).await?);
    let cache = Cache::new(
        kv.clone(),
        Uuid::new_v4().simple().to_string(),
        "local".into(),
        1,
    )?;
    let images = Images::new(store.db.clone(), cache.clone(), vec![]);
    let peer = Images::new(store.db.clone(), cache, vec![]);
    let pool = store.db.pool();
    sqlx::query("CREATE TEMP TABLE organization(id uuid PRIMARY KEY, image_count_limit int)")
        .execute(pool)
        .await?;
    let other = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO organization VALUES ($1::text::uuid,1),($2::text::uuid,1)")
        .bind(&op.org)
        .bind(&other)
        .execute(pool)
        .await?;
    let first = images.resolve(&op.org, "alpine").await?;
    // A failed first boot spends no quota. Its admission cannot outlive
    // another replica filling the last slot.
    peer.resolve(&op.org, "busybox").await?;
    assert_eq!(first.tag.as_deref(), Some("latest"));
    op.image = Some(first.clone());
    let a = format!("sha256:{}", "a".repeat(64));
    let b = format!("sha256:{}", "b".repeat(64));
    started.image_digest = a.clone();
    started.image_size_bytes = 38;
    let mut next = op.clone();
    next.id = "next".into();
    next.box_id = Uuid::new_v4().simple().to_string()[..12].into();
    next.body["box_id"] = next.box_id.clone().into();
    let second = ExecutionResult {
        operation_id: next.id.clone(),
        box_id: next.box_id.clone(),
        instance_id: "second".into(),
        result_id: "second".into(),
        image_digest: b.clone(),
        ..started.clone()
    };
    tokio::try_join!(
        store.commit_creation(&op, &started),
        store.commit_creation(&next, &second)
    )?;
    images.recorded(&op.org, &started.runner_id, &first, &a);
    let winner = images.resolve(&op.org, "alpine").await?;
    assert_eq!(
        peer.resolve(&op.org, "busybox").await.unwrap_err().status,
        403
    );
    let pinned = |digest: &str| format!("docker.io/library/alpine@{digest}");
    assert!(winner.reference == pinned(&a) || winner.reference == pinned(&b));
    // Hold the fixture's only connection. A pending miss must not block a
    // different cached reference in this organization.
    let connection = pool.acquire().await?;
    let mut miss = Box::pin(images.resolve(&op.org, "other"));
    assert!(futures::poll!(&mut miss).is_pending());
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            images.resolve(&op.org, "alpine")
        )
        .await??,
        winner
    );
    drop(connection);
    assert_eq!(miss.await.unwrap_err().status, 403);
    assert_eq!(images.resolve(&other, "alpine").await?, first);
    assert_eq!(
        images.resolve(&op.org, "busybox").await.unwrap_err().status,
        403
    );
    let counts: (i64, i64, i64) = sqlx::query_as(
        r#"SELECT
        (SELECT count(*) FROM image_version WHERE "imageId"=i.id),
        (SELECT count(*) FROM image_tag WHERE "imageId"=i.id),
        (SELECT count(*) FROM image_tag_event WHERE "imageId"=i.id)
        FROM image i WHERE "organizationId"=$1::text::uuid"#,
    )
    .bind(&op.org)
    .fetch_one(pool)
    .await?;
    assert_eq!(counts, (2, 1, 1));
    sqlx::query(
        r#"DELETE FROM image_tag USING image i
        WHERE "imageId"=i.id AND i."organizationId"=$1::text::uuid"#,
    )
    .bind(&op.org)
    .execute(pool)
    .await?;
    // Neither replay nor a delayed duplicate digest may resurrect an unpinned alias.
    store.commit_creation(&op, &started).await?;
    let report = ReportImageDigestRequest {
        runner_id: started.runner_id.clone(),
        org_id: op.org.clone(),
        operation_id: op.id.clone(),
        attempt_no: 1,
        instance_id: started.instance_id.clone(),
        run_epoch: 1,
        image_digest: a.clone(),
        image_size_bytes: 38,
        ..Default::default()
    };
    assert_eq!(store.digest(&report).await?, Some(first.clone()));
    assert_eq!(peer.resolve(&op.org, "alpine").await?, first);
    let mut late = op.clone();
    late.id = "late".into();
    late.box_id = Uuid::new_v4().simple().to_string()[..12].into();
    late.body["box_id"] = late.box_id.clone().into();
    let empty = ExecutionResult {
        operation_id: late.id.clone(),
        box_id: late.box_id.clone(),
        instance_id: "late".into(),
        result_id: "late".into(),
        image_digest: String::new(),
        ..started
    };
    store.commit_creation(&late, &empty).await?;
    let mut late_report = ReportImageDigestRequest {
        operation_id: late.id,
        instance_id: empty.instance_id,
        run_epoch: 2,
        ..report
    };
    assert_eq!(store.digest(&late_report).await.unwrap_err().status, 404);
    late_report.run_epoch = 1;
    let image = store.digest(&late_report).await?.unwrap();
    peer.recorded(&op.org, &empty.runner_id, &image, &a);
    assert_eq!(peer.resolve(&op.org, "alpine").await?.reference, pinned(&a));
    sqlx::query(r#"UPDATE image SET "deletedAt"=now() WHERE "organizationId"=$1::text::uuid"#)
        .bind(&op.org)
        .execute(pool)
        .await?;
    peer.recorded(&op.org, &empty.runner_id, &image, &a);
    tokio::time::sleep(std::time::Duration::from_millis(1010)).await;
    assert_eq!(images.resolve(&op.org, "alpine").await?, first);
    store.close().await;
    kv.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn explicit_digest_spends_the_last_slot_and_invalidates_once() -> Test {
    use crate::store::{Cache, images::Images};
    let (store, mut op, mut started) = fixture().await?;
    let url = std::env::var("CP_VALKEY_URL")?;
    assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
    let kv = std::sync::Arc::new(cp_valkey::Valkey::connect(&url, &Default::default()).await?);
    let cache = Cache::new(
        kv.clone(),
        Uuid::new_v4().simple().to_string(),
        "local".into(),
        1,
    )?;
    let images = Images::new(store.db.clone(), cache.clone(), vec![]);
    sqlx::query("CREATE TEMP TABLE organization(id uuid PRIMARY KEY, image_count_limit int)")
        .execute(store.db.pool())
        .await?;
    sqlx::query("INSERT INTO organization VALUES ($1::text::uuid,1)")
        .bind(&op.org)
        .execute(store.db.pool())
        .await?;
    images.resolve(&op.org, "busybox").await?;
    started.image_digest = format!("sha256:{}", "a".repeat(64));
    let reference = format!("alpine@{}", started.image_digest);
    let first = images.resolve(&op.org, &reference).await?;
    op.image = Some(first.clone());
    store.commit_creation(&op, &started).await?;
    images.recorded(&op.org, &started.runner_id, &first, &started.image_digest);
    assert_eq!(
        images.resolve(&op.org, "busybox").await.unwrap_err().status,
        403
    );
    let known = images.resolve(&op.org, &reference).await?;
    images.recorded(&op.org, &started.runner_id, &known, &started.image_digest);
    cache.invalidations.close();
    cache.invalidations.wait().await;
    let epoch: i64 = cache
        .read(redis::cmd("GET").arg(format!("image:catalog-epoch:{}", op.org)))
        .await?;
    assert_eq!(epoch, 1);
    store.close().await;
    kv.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn repeated_boot_skips_recent_usage_writes_but_can_still_seed_a_tag() -> Test {
    let (store, op, _) = fixture().await?;
    let mut tx = store.db.begin().await?;
    let boot = |tag: Option<&'static str>| {
        sqlx::query(
            r#"SELECT record_box_images(ARRAY[($1::text::uuid,'example.com/app','example.com/app',
                $2,'sha256:'||repeat('a',64),42,'start')::catalog_boot])"#,
        )
        .bind(&op.org)
        .bind(tag)
    };
    // A new tuple location reveals even a rewrite that kept the same timestamp.
    let snapshot = || {
        sqlx::query_as::<_, (String, String, bool, bool)>(
            r#"SELECT i.ctid::text,v.ctid::text,
                    coalesce(i."lastUsedAt" > statement_timestamp()-interval '30 seconds',false),
                    coalesce(v."lastUsedAt" > statement_timestamp()-interval '30 seconds',false)
               FROM image i JOIN image_version v ON v."imageId"=i.id
               WHERE i."organizationId"=$1::text::uuid"#,
        )
        .bind(&op.org)
    };
    boot(None).execute(&mut *tx).await?;
    let initial = snapshot().fetch_one(&mut *tx).await?;
    assert!(initial.2 && initial.3);
    boot(None).execute(&mut *tx).await?;
    assert_eq!(snapshot().fetch_one(&mut *tx).await?, initial);
    let untouched: bool = sqlx::query_scalar(
        r#"SELECT v.xmax = 0 FROM image_version v JOIN image i ON i.id=v."imageId"
           WHERE i."organizationId"=$1::text::uuid"#,
    )
    .bind(&op.org)
    .fetch_one(&mut *tx)
    .await?;
    assert!(untouched, "a filtered upsert would still lock the version");
    boot(Some("stable")).execute(&mut *tx).await?;
    assert_eq!(snapshot().fetch_one(&mut *tx).await?, initial);
    let tags: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM image_tag t JOIN image i ON t."imageId"=i.id
           WHERE i."organizationId"=$1::text::uuid AND t.name='stable'"#,
    )
    .bind(&op.org)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(tags, 1);

    sqlx::query(
        r#"UPDATE image_version SET "lastUsedAt"=statement_timestamp()-interval '30 seconds'
           WHERE "imageId" IN (SELECT id FROM image WHERE "organizationId"=$1::text::uuid)"#,
    )
    .bind(&op.org)
    .execute(&mut *tx)
    .await?;
    boot(None).execute(&mut *tx).await?;
    let refreshed = snapshot().fetch_one(&mut *tx).await?;
    assert_eq!(refreshed.0, initial.0);
    assert!(refreshed.3);
    sqlx::query(r#"UPDATE image SET "lastUsedAt"=NULL WHERE "organizationId"=$1::text::uuid"#)
        .bind(&op.org)
        .execute(&mut *tx)
        .await?;
    boot(None).execute(&mut *tx).await?;
    let latest = snapshot().fetch_one(&mut *tx).await?;
    assert!(latest.2);
    assert_eq!(latest.1, refreshed.1);
    tx.rollback().await?;
    store.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn catalog_upgrade_preserves_live_references_and_waits_for_real_digests() -> Test {
    let (store, _, _) = fixture().await?;
    let mut tx = store.db.begin().await?;
    sqlx::raw_sql(
        r#"CREATE SCHEMA catalog_upgrade_test;
        SET LOCAL search_path = catalog_upgrade_test;
        CREATE TABLE box_lifecycle (
            org_id uuid DEFAULT gen_random_uuid(), box_id text, state text,
            creation_response bytea, operation_id text, image_digest text
        );
        INSERT INTO box_lifecycle (box_id,state,creation_response)
        SELECT id,state,convert_to(json_build_object('body',json_build_object('image',ref))::text,'UTF8')
        FROM (VALUES ('a','STARTED','python'),('b','STOPPED','localhost:5000/team/app:v2'),
                     ('c','PENDING_VERIFY','acme/app@sha256:'||repeat('a',64)),
                     ('d','DESTROYED','old'),('e','FAILED','failed')) AS f(id,state,ref);"#,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/0008_image_catalog.sql"
    ))
    .execute(&mut *tx)
    .await?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT image_name FROM box_lifecycle WHERE image_name IS NOT NULL ORDER BY box_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(
        names,
        [
            "docker.io/library/python",
            "localhost:5000/team/app",
            "docker.io/acme/app"
        ]
    );
    sqlx::raw_sql(
        r#"INSERT INTO image ("organizationId",name)
           SELECT org_id,image_name FROM box_lifecycle WHERE box_id='a';
           INSERT INTO box_lifecycle (box_id,org_id,state,image_ref,image_name,image_tag)
           SELECT 'f',org_id,'STARTED',image_ref,image_name,'latest' FROM box_lifecycle WHERE box_id='a';"#,
    )
    .execute(&mut *tx).await?;
    let (protected, versions): (bool, i64) = sqlx::query_as(
        "SELECT xmax::text=pg_current_xact_id()::text,(SELECT count(*) FROM image_version) FROM image",
    )
    .fetch_one(&mut *tx).await?;
    assert!(protected);
    assert_eq!(versions, 0);
    tx.rollback().await?;
    store.close().await;
    Ok(())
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
async fn late_stop_cannot_change_the_committed_create_reply() -> Test {
    let (store, op, started) = fixture().await?;
    store.commit_creation(&op, &started).await?;
    let stop = follow(&op, Action::Stop);
    store.intend(&stop).await?;
    assert!(store.has_intent(&stop).await?);
    assert_eq!(store.creation(&op).await?.unwrap().recovery().status, 201);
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
async fn early_delete_is_decided_at_commit_even_if_cancelled() -> Test {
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
async fn early_stop_waits_for_the_create_lock() -> Test {
    let (store, op, _) = fixture().await?;
    let stop = follow(&op, Action::Stop);
    let other = Database::connect(&std::env::var("CP_DATABASE_URL")?, &Default::default()).await?;
    let mut tx = other.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("{}:{}", op.org, op.box_id))
        .execute(&mut *tx)
        .await?;
    let mut write = std::pin::pin!(store.intend(&stop));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut write)
            .await
            .is_err()
    );
    tx.rollback().await?;
    write.await?;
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
