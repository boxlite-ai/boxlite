use super::*;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn private_registration_needs_an_approved_batch_and_preserves_a_drain()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::{
        DrainChange,
        store::{Cache, catalog::Catalog, runner::RunnerStore},
    };
    use cp_database::Database;
    use cp_valkey::Valkey;
    use std::{env, sync::Arc};
    let pg = env::var("CP_DATABASE_URL")?;
    let url = env::var("CP_VALKEY_URL")?;
    for endpoint in [&pg, &url] {
        assert_eq!(url::Url::parse(endpoint)?.host_str(), Some("127.0.0.1"));
    }
    let db = Database::connect(
        &pg,
        &cp_database::Config {
            max_connections: 1,
            ..Default::default()
        },
    )
    .await?;
    let cache = Arc::new(Valkey::connect(&url, &Default::default()).await?);
    let pool = pool();
    let store = RunnerStore {
        cache: Cache::new(cache.clone(), pool.env.clone(), pool.region.clone(), 1)?,
        exits: tokio::sync::mpsc::channel(1).0,
        catalog: Catalog::new(),
        overcommit: Default::default(),
        minimum_score: 1,
        private_port: Some(pool.runner_port),
    };
    let id = Uuid::new_v4().as_u64_pair().0.to_string();
    let mut r = registration();
    r.runner_id = runner_id(&pool.env, PROJECT, ZONE, &id);
    let (_google, cloud, key, claims) = google(&id).await;
    r.identity_proof = sign(&key, &claims);
    let host = cloud.inspect(&pool, &r).await.unwrap();
    let vm = || host.clone();
    sqlx::query("CREATE TEMP TABLE scaling_plan (LIKE public.scaling_plan INCLUDING DEFAULTS)")
        .execute(db.pool())
        .await?;
    let spec = batch(&r);

    assert!(store.cache.verify(&db, &pool, vm(), &r).await.is_err());
    sqlx::query("INSERT INTO scaling_plan(plan_id,request_id,region_id,target_count,status,revision,env,pool_id,action,config_version,request_spec)
        VALUES('job','request',$1,1,'submitting',1,'ultra',$2,'create',7,$3::text::jsonb)")
        .bind(REGION).bind(pool.id()).bind(spec.to_string()).execute(db.pool()).await?;
    for (field, value) in [
        ("/project", json!("another")),
        ("/region", json!("us-west1")),
        ("/pool_id", json!("different")),
        ("/plan_id", json!("old")),
        ("/request_id", json!("other")),
        ("/config_version", json!(6)),
        ("/native/runtime", json!("d".repeat(64))),
        ("/native/image", json!(r.binary_digest)),
        ("/candidate/machine", json!("other")),
        ("/candidate/zone", json!("us-east5-b")),
        ("/candidate/physical/cpu_milli", json!(2000)),
        ("/candidate/physical/memory_mib", json!(500)),
        ("/candidate/physical/disk_bytes", json!(1024)),
        ("/candidate/capabilities", json!([])),
        ("/binary_digest", json!(r.image_digest)),
    ] {
        let mut bad = spec.clone();
        *bad.pointer_mut(field).unwrap() = value;
        sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb")
            .bind(bad.to_string())
            .execute(db.pool())
            .await?;
        assert!(
            store.cache.verify(&db, &pool, vm(), &r).await.is_err(),
            "{field}"
        );
    }
    // Either the approved capacity or the attached disk can bound the filesystem.
    let limit = r.physical.unwrap().disk_bytes;
    let larger = host.disk_bytes;
    assert!(larger > limit);
    for (approved, attached) in [(limit, larger), (larger, limit), (limit, limit)] {
        let mut plan = spec.clone();
        plan["candidate"]["physical"]["disk_bytes"] = json!(approved);
        sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb")
            .bind(plan.to_string())
            .execute(db.pool())
            .await?;
        for (reported, allowed) in [
            (0, false),
            (1, true),
            (limit - 1, true),
            (limit, true),
            (limit + 1, false),
        ] {
            let mut disk = vm();
            disk.disk_bytes = attached;
            let mut request = r.clone();
            request.physical.as_mut().unwrap().disk_bytes = reported;
            let result = store.cache.verify(&db, &pool, disk, &request).await;
            if allowed {
                result?;
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    (error.status, error.code),
                    (403, "runner_forbidden"),
                    "approved={approved}, attached={attached}, reported={reported}"
                );
            }
        }
    }
    sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb,status='cancelled'")
        .bind(spec.to_string())
        .execute(db.pool())
        .await?;
    assert!(store.cache.verify(&db, &pool, vm(), &r).await.is_err());
    sqlx::query("UPDATE scaling_plan SET status='delivered'")
        .execute(db.pool())
        .await?;
    let verified = store
        .cache
        .verify(&db, &pool, vm(), &r)
        .await
        .expect("accepted create plan");
    let mut wrong = r.clone();
    for addr in ["127.0.0.1:50051", "192.0.2.1:50051", "10.1.2.3:60000"] {
        wrong.rpc_addr = addr.into();
        assert!(
            store
                .register(wrong.clone(), verified.clone())
                .await
                .is_err()
        );
    }
    let reply = store.register(r.clone(), verified).await?;
    assert_eq!(reply.runner_process_id, r.runner_process_id);
    let mut replaced = vm();
    replaced.disk = "replacement".into();
    let mut rebound = r.clone();
    rebound.disk_identity = Uuid::new_v4().to_string();
    for (observed, request) in [(replaced, &r), (vm(), &rebound)] {
        let error = store
            .cache
            .verify(&db, &pool, observed, request)
            .await
            .unwrap_err();
        assert_eq!((error.status, error.code), (403, "runner_forbidden"));
    }
    // Before the first capacity sample a retry must keep the original size.
    for bytes in [limit - 1, limit + 1] {
        let mut retry = r.clone();
        retry.physical.as_mut().unwrap().disk_bytes = bytes;
        let verified = store.cache.verify(&db, &pool, vm(), &retry).await?;
        let error = store.register(retry, verified).await.unwrap_err();
        assert_eq!(
            (error.status, error.code),
            (409, "invalid_runner_incarnation")
        );
    }
    let unchanged = store.cache.verify(&db, &pool, vm(), &r).await?;
    assert_eq!(store.register(r.clone(), unchanged).await?, reply);
    assert!(
        store.host(&r.runner_id).await.is_err(),
        "registration alone must not renew a route"
    );
    let at = crate::now();
    let snapshot = cp_contracts::redis::Key::Snapshot(&r.runner_id).name(&pool.env)?;
    let beat = redis::cmd("HSET")
        .arg(snapshot)
        .arg("runner_id")
        .arg(&r.runner_id)
        .arg("runner_process_id")
        .arg(&r.runner_process_id)
        .arg("region_id")
        .arg(REGION)
        .arg("stream_epoch")
        .arg(1)
        .arg("ledger_epoch")
        .arg(1)
        .arg("heartbeat_seq")
        .arg(1)
        .arg("heartbeat_at_ms")
        .arg(at)
        .arg("heartbeat_valid_until_ms")
        .arg(at + 60000)
        .arg("snapshot_seq")
        .arg(1)
        .arg("snapshot_at_ms")
        .arg(at)
        .arg("snapshot_valid_until_ms")
        .arg(at + 60000)
        .clone();
    cache
        .pipeline(vec![beat], cp_valkey::Effect::Write)
        .await?
        .pop()
        .unwrap()
        .extract_error()?;
    assert_eq!(store.host(&r.runner_id).await?.addr.to_string(), r.rpc_addr);
    let target = json!({"plan_id":"stop","runner_id":r.runner_id,"project_id":PROJECT,"vm_instance_id":id,
        "zone":ZONE,"name":NAME,"data_disk_ref":"volume"});
    sqlx::query("INSERT INTO scaling_plan(plan_id,request_id,region_id,target_count,status,revision,env,pool_id,action,config_version,request_spec)
        VALUES('stop','stop-vm',$1,1,'draining',1,'ultra',$2,'drain',7,$3::text::jsonb)")
        .bind(REGION).bind(pool.id()).bind(target.to_string()).execute(db.pool()).await?;
    assert!(store.cache.verify(&db, &pool, vm(), &r).await.is_err());
    let revision = store
        .set_draining(&DrainChange {
            runner_id: r.runner_id.clone(),
            runner_process_id: r.runner_process_id.clone(),
            plan_id: "stop".into(),
            control_rev: 1,
            draining: true,
        })
        .await?;
    let verified = store.cache.verify(&db, &pool, vm(), &r).await?;
    let mut next = r.clone();
    next.boot_seq += 1;
    next.runner_process_id = Uuid::new_v4().to_string();
    let control = store
        .register(next.clone(), verified.clone())
        .await?
        .control
        .unwrap();
    assert!(control.draining);
    assert_eq!(control.control_version, revision);
    // The same VM ID alone must not authorize a drain for a different
    // Runner, or a payload that names the wrong plan.
    for conflicting in [
        json!({"runner_id":Uuid::new_v4().to_string()}),
        json!({"plan_id":"other"}),
    ] {
        sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb || $2::text::jsonb WHERE plan_id='stop'")
            .bind(target.to_string()).bind(conflicting.to_string()).execute(db.pool()).await?;
        assert!(
            store.cache.verify(&db, &pool, vm(), &next).await.is_err(),
            "ambiguous drain target"
        );
    }
    sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb WHERE plan_id='stop'")
        .bind(target.to_string())
        .execute(db.pool())
        .await?;
    // Simulate an accepted rollout, then ensure the creation digest cannot
    // be used by the next process to undo the acceptance.
    next.binary_digest = format!("sha256:{}", "7".repeat(64));
    next.boot_seq += 1;
    next.runner_process_id = Uuid::new_v4().to_string();
    store
        .register(
            next.clone(),
            crate::VerifiedRunner {
                binary_digest: next.binary_digest.clone(),
                ..verified
            },
        )
        .await?;
    assert!(store.cache.verify(&db, &pool, vm(), &r).await.is_err());
    assert!(
        store
            .cache
            .verify(&db, &pool, vm(), &next)
            .await?
            .control
            .draining
    );
    cache.close().await?;
    db.close().await?;
    Ok(())
}
