//! Run through tests/ha.py. Both contenders use independent Kubernetes clients.
use cp_autoscaler::{
    Result,
    admin::{self, Inventory, Verifier},
    gcp::{Batch, Candidate, Cloud, Config},
    leader_election::Election,
    plan_store::{NewPlan, Store},
};
use cp_database::Database;
use serde_json::{Value, json};
use std::{env, time::Duration};
use uuid::Uuid;

#[path = "ha/replicas.rs"]
mod replicas;

const TAG: &str = "v1.0.0";
const SHA: &str = include_str!("fixtures/release-candidate.sha256");

struct Local(Cloud);
impl Verifier for Local {
    async fn inventory(&self) -> Result<Inventory> {
        Ok(Inventory {
            mode: "observe".into(),
            config_version: 1,
            min_instances: 1,
            max_instances: 100,
            instances: 0,
            ready: 0,
            inflight: 0,
            deficit: 1,
            verified: true,
            runners: Default::default(),
        })
    }
    async fn manifest(&self, tag: &str, sha: &str) -> Result<()> {
        self.0.prepare(tag, sha).await?;
        Ok(())
    }
    async fn running(&self, _: &str, _: &str) -> Result<()> {
        Err("no registered hosts".into())
    }
}

#[tokio::test]
#[ignore = "make cp-scaler-ha-test creates the cluster and temporary database"]
async fn lease_and_lost_receipt() -> Result<()> {
    let url = env::var("CP_HA_DATABASE")?;
    if !url.starts_with("postgres://cp:")
        || !url.contains("@127.0.0.1:")
        || !url.ends_with("/scaler_ha")
    {
        return Err("expected temporary HA database".into());
    }
    let db = Database::connect(&url, &Default::default()).await?;
    if let Ok(pod) = env::var("CP_HA_REPLICA") {
        return replicas::worker(&db, Uuid::parse_str(&pod)?).await;
    }
    sqlx::raw_sql(include_str!("../../migrations/0001_control_plane.sql"))
        .execute(db.pool())
        .await?;
    sqlx::query("INSERT INTO scaling_plan VALUES ('old','old-request','us-east5',1,'pending',1)")
        .execute(db.pool())
        .await?;
    let migrate = || async {
        sqlx::raw_sql(include_str!("../../migrations/0002_scaler.sql"))
            .execute(db.pool())
            .await?;
        sqlx::query("SELECT cp_init_next_pool('local-ha','us-east5')")
            .execute(db.pool())
            .await?;
        Ok::<_, sqlx::Error>(())
    };
    migrate().await?;
    let e = || Election::local_proxy("local-ha", Uuid::new_v4(), &env::var("CP_HA_PROXY")?);
    let (a, b) = (e()?, e()?);
    let (left, right) = tokio::join!(a.tick(), b.tick());
    let (leader, standby, g) = match (left?, right?) {
        (Some(g), None) => (a, b, g),
        (None, Some(g)) => (b, a, g),
        _ => return Err("expected exactly one leader".into()),
    };
    let store = Store::new(db.clone(), "local-ha", "us-east5", "example-next")?;
    let start = store.takeover(&g).await?;
    assert!(start.plans.is_empty() && start.control.stable_candidate_tag.is_none());
    let cfg: Config = serde_json::from_str(
        &include_str!("fixtures/gcp.json")
            .replace(".dev.", ".local-ha.")
            .replace("\"dev\"", "\"local-ha\"")
            .replace("dev-us-east5-next", "local-ha-us-east5-next"),
    )?;
    let cloud = Cloud::local(cfg, &env::var("CP_HA_GCE")?)?;
    let (tx, rx) = tokio::sync::watch::channel(Some(g.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let health = format!("http://{}", listener.local_addr()?);
    let shutdown = cp_common::shutdown::Shutdown::new(1);
    let monitor = tokio::spawn(cp_autoscaler::runtime::health(
        listener,
        shutdown.clone(),
        rx.clone(),
        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
    ));
    let addr = env::var("CP_HA_ADMIN")?.parse()?;
    let api = tokio::spawn(admin::serve(addr, store.clone(), rx, Local(cloud.clone())));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let base = format!("http://{addr}/internal/v1/pools/{}", store.pool_id);
    let token = env::var("CP_SCALER_RELEASE_TOKEN")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while client
            .get(format!("{base}/status"))
            .bearer_auth(&token)
            .send()
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let probe = |route: &str| client.get(format!("{health}/{route}")).send();
    assert_eq!(probe("live").await?.status(), 200);
    assert_eq!(probe("ready").await?.status(), 503);
    shutdown.health().set_ready(true);
    assert_eq!(probe("config-version").await?.text().await?, "1");
    assert_eq!(probe("leader").await?.status(), 200);
    let id = Uuid::new_v4().to_string();
    let bind = json!({"request_id":id,"release_id":"first","tag":TAG,"sha256":SHA.trim(),"expected_revision":1});
    let post = |role: &str| {
        client
            .post(format!("{base}/set-stable"))
            .bearer_auth(role)
            .json(&bind)
            .send()
    };
    assert_eq!(post(&env::var("CP_SCALER_OPS_TOKEN")?).await?.status(), 403);
    let receipt = post(&token)
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(post(&token).await?.json::<Value>().await?, receipt);
    assert_eq!(receipt["revision"], 2);
    migrate().await?;
    assert!(
        sqlx::query("UPDATE pool_control SET stable_candidate_tag=NULL")
            .execute(db.pool())
            .await
            .is_err()
    );
    let snap = store.snapshot().await?;
    assert_eq!(snap.control.stable_candidate_tag.as_deref(), Some(TAG));
    let candidate = Candidate {
        machine: "n4-standard-32".into(),
        zone: "us-east5-a".into(),
        cost: 1720000,
        charges: Default::default(),
        capabilities: vec!["kvm".into()],
        physical: Default::default(),
    };
    let batch = cloud.prepare(TAG, SHA.trim()).await?.batch(
        "ha",
        &Uuid::new_v4().to_string(),
        &candidate,
        20,
    )?;
    let spec = NewPlan {
        plan_id: batch.plan_id.clone(),
        request_id: batch.request_id.clone(),
        action: "create".into(),
        target_count: 20,
        request_spec: serde_json::to_value(&batch)?,
        config_version: 1,
        expires_at_ms: None,
    };
    let mut replaced = spec.clone();
    replaced.request_spec["tag"] = json!("unexpected");
    assert!(store.create(&g, &snap, &replaced).await.is_err());
    let saved = store.create(&g, &snap, &spec).await?;
    assert!(store.create(&g, &snap, &spec).await.is_err());
    let sent = store.advance(&g, &saved, "submitting", json!({})).await?;
    g.check()?;
    assert!(cloud.submit(&batch).await.is_err());
    println!(
        "N1 N2 leader={} batch={} pointer={TAG} sha={}",
        g.id(),
        spec.request_spec,
        SHA.trim()
    );
    let pause_id = Uuid::new_v4().to_string();
    let pause = json!({"request_id":pause_id,"release_id":"upgrade","ttl_ms":5000});
    let result = client
        .post(format!("{base}/pause"))
        .bearer_auth(&token)
        .json(&pause)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(result["status"], "in_progress");
    assert!(!store.complete_pause(&g).await?);
    assert!(standby.tick().await?.is_none());
    tx.send_replace(None);
    assert_eq!(probe("leader").await?.status(), 503);
    tokio::time::sleep(Duration::from_secs(16)).await;
    assert!(g.check().is_err());
    let next = standby.tick().await?.ok_or("standby failed to take over")?;
    assert!(leader.tick().await?.is_none());
    let recovered = store.takeover(&next).await?;
    assert_eq!(recovered.plans.len(), 1);
    assert_eq!(recovered.control.pause_state, "pausing");
    assert_eq!(recovered.control.release_id.as_deref(), Some("upgrade"));
    assert_eq!(recovered.control.stable_candidate_tag.as_deref(), Some(TAG));
    let original = &recovered.plans[0];
    assert_eq!(original.revision, sent.revision + 1);
    assert_eq!(original.spec, spec);
    assert!(
        store
            .advance(&next, &sent, "failed", json!({}))
            .await
            .is_err()
    );
    assert!(
        store
            .advance(&g, original, "failed", json!({}))
            .await
            .is_err()
    );
    let frozen: Batch = serde_json::from_value(original.spec.request_spec.clone())?;
    let report = cloud
        .reconcile(&frozen, None, &cloud.inventory().await?)
        .await?;
    assert_eq!(
        (report.delivered.len(), report.failed, report.unknown),
        (12, 8, 0)
    );
    store
        .advance(
            &next,
            original,
            "delivered",
            serde_json::to_value(report.receipt)?,
        )
        .await?;
    assert!(!store.snapshot().await?.has_inflight());
    assert_eq!(store.history("ha").await?.unwrap().status, "delivered");
    let plans = store.histories(&["ha".into(), "old".into()]).await?;
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].spec.plan_id, "ha");
    assert!(store.complete_pause(&next).await?);
    tx.send_replace(Some(next.clone()));
    let status = client
        .get(format!("{base}/status"))
        .bearer_auth(&token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(status["pause_state"], "paused");
    assert_eq!(status["renewal_expired"], true);
    let op = client
        .get(format!("{base}/operations/{pause_id}"))
        .bearer_auth(&token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(op["release_id"], "upgrade");
    assert_eq!(op["status"], "completed");
    let readback = client
        .get(format!("{base}/operations/{id}"))
        .bearer_auth(&token)
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(readback, receipt);
    println!(
        "N1 N2 successor={} revision={} delivered=12 failed=8 unknown=0",
        next.id(),
        original.revision
    );
    assert_eq!(probe("leader").await?.status(), 200);
    let permit = shutdown.try_enter()?;
    shutdown.cancel();
    assert!(shutdown.try_enter().is_err());
    assert_eq!(probe("ready").await?.status(), 503);
    drop(permit);
    assert!(shutdown.drain(Duration::from_secs(1)).await.is_ok());
    monitor.abort();
    api.abort();
    replicas::failover(&db).await?;
    db.close().await?;
    assert!(store.create(&next, &snap, &spec).await.is_err());
    Ok(())
}
