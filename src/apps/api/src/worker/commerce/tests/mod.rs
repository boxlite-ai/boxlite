use super::*;
use crate::recorder;
use crate::store::usage::CLAIM_BATCH;
use cp_database::Database;
use serde_json::Value;
use uuid::Uuid;

mod bench;
mod http;
mod lifecycle;
mod observation;

type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Fixture {
    schema: String,
    db: Database,
    usage: UsageStore,
}

impl Fixture {
    async fn start() -> Test<Self> {
        Self::with_connections(8).await
    }

    async fn with_connections(max_connections: u32) -> Test<Self> {
        let mut url = url::Url::parse(&std::env::var("CP_DATABASE_URL")?)?;
        assert_eq!(url.scheme(), "postgres");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some() && url.query().is_none());
        let schema = format!("usage_{}", Uuid::new_v4().simple());
        let admin = Database::connect(url.as_str(), &Default::default()).await?;
        // Schema identifiers cannot be bound. The suffix is a local UUID in hex.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(admin.pool())
            .await?;
        admin.close().await?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={schema}"));
        let db = Database::connect(
            url.as_str(),
            &cp_database::Config {
                max_connections,
                statement_timeout: Duration::from_secs(30),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT current_schema()")
                .fetch_one(db.pool())
                .await?,
            schema
        );
        sqlx::raw_sql(concat!(
            include_str!("../../../../../migrations/0001_control_plane.sql"),
            include_str!("../../../../../migrations/0003_box_operations.sql"),
            include_str!("../../../../../migrations/0004_commerce.sql"),
            include_str!("../../../../../migrations/0007_box_op_seq.sql"),
            include_str!("../../../../../migrations/0008_image_catalog.sql"),
        ))
        .execute(db.pool())
        .await?;
        Ok(Self {
            schema,
            usage: UsageStore(db.clone()),
            db,
        })
    }

    async fn finish(self) -> Test {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(self.db.pool())
        .await?;
        self.db.close().await?;
        Ok(())
    }

    async fn boxes(&self, range: std::ops::RangeInclusive<i64>, age_ms: i64) -> Test {
        let org = Uuid::new_v4().to_string();
        let runner = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO box_lifecycle(box_id,org_id,operation_id,request_hash,attempt_no,creation_result_id,
                creation_result_hash,creation_response,region_id,runner_id,owner_version,box_op_seq,
                run_epoch,instance_id,state,created_at,updated_at,usage_start_ms,usage_epoch,
                spec_cpu_milli,spec_mem_mib,spec_disk_bytes)
             SELECT lpad(to_hex(n),12,'0'),$3::text::uuid,'a'||n,'hash',1,'result'||n,'hash','',
                CASE WHEN n%2=0 THEN 'west' ELSE 'east' END,$4::text::uuid,1,1,1,'instance'||n,
                CASE WHEN n%2=0 THEN 'STOPPED' ELSE 'STARTED' END,
                to_timestamp(start_ms/1000.0),statement_timestamp(),start_ms,1,1125,1025,11811160064
             FROM generate_series($1::bigint,$2::bigint) n CROSS JOIN
                 (SELECT floor(extract(epoch FROM statement_timestamp())*1000)::bigint-$5::bigint start_ms) at_time"
        ).bind(*range.start()).bind(*range.end()).bind(org).bind(runner).bind(age_ms)
            .execute(self.db.pool()).await?;
        Ok(())
    }

    fn worker(&self, url: &str) -> Test<Worker> {
        let client = Commerce::new(
            url,
            url,
            Arc::new(|| Ok("loopback".to_owned())),
            Default::default(),
        )?;
        Ok(Worker {
            usage: self.usage.clone(),
            client,
        })
    }
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn rollover_splits_long_periods_and_an_expired_sender_cannot_ack_a_peer() -> Test {
    let f = Fixture::start().await?;
    f.boxes(1..=2, 46 * 86_400_000).await?;
    assert_eq!(f.usage.rollover().await?, 2);
    assert_eq!(f.usage.rollover().await?, 0);
    let first = f.usage.claim().await?;
    assert_eq!(first.ids.len(), 4);
    assert!(f.usage.claim().await?.ids.is_empty());
    for suffix in ["1", "2"] {
        let mut periods = first
            .periods
            .iter()
            .filter(|p| p.allocation.box_id.ends_with(suffix))
            .collect::<Vec<_>>();
        periods.sort_by_key(|p| p.allocation.start_at_ms);
        assert_eq!(periods.len(), 2);
        let open: (i64, i64) =
            sqlx::query_as("SELECT usage_start_ms,box_op_seq FROM box_lifecycle WHERE box_id=$1")
                .bind(&periods[0].allocation.box_id)
                .fetch_one(f.db.pool())
                .await?;
        assert_eq!(
            periods[0].end_at_ms - periods[0].allocation.start_at_ms,
            45 * 86_400_000
        );
        assert_eq!(periods[0].end_at_ms, periods[1].allocation.start_at_ms);
        assert_eq!(open, (periods[1].end_at_ms, 1));
        assert_eq!(periods[0].allocation.disk, 11.);
        assert_eq!(
            periods[1].allocation.cpu,
            if suffix == "2" { 0. } else { 1.125 }
        );
    }
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let sender = f.worker(&server.url)?;
    sender.client.publish_usage(&first.periods).await?;
    let (_, a) = server.next().await;
    // Exit after Commerce accepts the batch but before the database marks it.
    sender.client.close().await?;
    sqlx::query("UPDATE usage_outbox SET available_at=now()")
        .execute(f.db.pool())
        .await?;
    let peer = f.worker(&server.url)?;
    let second = peer.usage.claim().await?;
    assert_ne!(first.claim, second.claim);
    assert_eq!(f.usage.finish(&first.claim, &first.ids, true).await?, 0);
    peer.publish(second).await?;
    let (_, b) = server.next().await;
    let events = |body: &[u8]| {
        let mut events = serde_json::from_slice::<Value>(body).unwrap()["events"]
            .as_array()
            .unwrap()
            .clone();
        events.sort_by_key(|e| e["eventKey"].as_str().unwrap().to_string());
        events
    };
    assert_eq!(events(a.body()), events(b.body()));
    assert!(events(a.body()).iter().any(|e| e["mem"] == "1.000977"));
    assert_eq!(f.usage.backlog().await?.0, 0);
    assert!(f.usage.claim().await?.ids.is_empty());
    peer.client.close().await?;
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn a_rejected_event_cannot_prevent_other_organizations_from_settling() -> Test {
    let f = Fixture::start().await?;
    for id in 1..=4 {
        f.boxes(id..=id, 86_500_000).await?;
    }
    assert_eq!(f.usage.rollover().await?, 4);
    let server = recorder::Server::start(|req| {
        let body: Value = serde_json::from_slice(req.body()).unwrap();
        let rejected = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["boxId"] == "000000000003");
        recorder::reply(if rejected { 400 } else { 200 }, "{}")
    })
    .await;
    let worker = f.worker(&server.url)?;
    assert!(worker.deliver().await?);
    assert_eq!(f.usage.backlog().await?.0, 1);
    assert!(!worker.deliver().await?);
    let left: String =
        sqlx::query_scalar("SELECT box_id FROM usage_outbox WHERE delivered_at IS NULL")
            .fetch_one(f.db.pool())
            .await?;
    assert_eq!(left, "000000000003");
    sqlx::query("UPDATE usage_outbox SET available_at=now() WHERE delivered_at IS NULL")
        .execute(f.db.pool())
        .await?;
    let recovered = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    assert!(f.worker(&recovered.url)?.deliver().await?);
    assert_eq!(f.usage.backlog().await?.0, 0);
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn snapshot_is_global_and_the_negative_projection_survives_partial_polls() -> Test {
    let f = Fixture::start().await?;
    let org = Uuid::new_v4().to_string();
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let worker = f.worker(&server.url)?;
    worker.snapshot().await?;
    let (_, empty) = server.next().await;
    assert_eq!(empty.uri().path(), "/internal/allocation-snapshot");
    assert_eq!(
        serde_json::from_slice::<Value>(empty.body())?["allocations"],
        serde_json::json!([])
    );
    f.boxes(1..=2, 1_000).await?;
    let role = Collector::Allocations;
    let expire = || {
        sqlx::query("UPDATE commerce_task SET available_at=now() WHERE task='allocations'")
            .execute(f.db.pool())
    };
    expire().await?;
    let (a, b) = tokio::try_join!(f.usage.acquire(role), f.usage.acquire(role))?;
    assert_ne!(a.is_some(), b.is_some());
    let old = a.or(b).unwrap();
    expire().await?;
    let new = f.usage.acquire(role).await?.unwrap();
    f.usage.finish_snapshot(&old).await?;
    assert!(!f.usage.can_send(role, &old).await?);
    assert!(f.usage.can_send(role, &new).await?);
    expire().await?;
    worker.snapshot().await?;
    let (_, all) = server.next().await;
    let data: Value = serde_json::from_slice(all.body())?;
    let allocations = data["allocations"].as_array().unwrap();
    assert_eq!(allocations.len(), 2);
    assert!(
        allocations
            .iter()
            .any(|a| a["region"] == "east" && a["cpu"] == "1.125")
    );
    assert!(
        allocations
            .iter()
            .any(|a| a["region"] == "west" && a["cpu"] == "0" && a["disk"] == "11")
    );
    sqlx::query("UPDATE box_lifecycle SET state='PENDING_VERIFY' WHERE region_id='east'")
        .execute(f.db.pool())
        .await?;
    assert!(f.usage.snapshot().await.is_err());
    let balances = Collector::Balances;
    let first = f.usage.acquire(balances).await?.unwrap();
    assert!(
        f.usage
            .finish_balances(&first, std::slice::from_ref(&org), &[])
            .await?
    );
    assert!(f.usage.acquire(balances).await?.is_none());
    for (n, clear) in [false, true].into_iter().enumerate() {
        sqlx::query("UPDATE commerce_task SET available_at=now() WHERE task='balances'")
            .execute(f.db.pool())
            .await?;
        let claim = f.usage.acquire(balances).await?.unwrap();
        let verified = if clear { vec![org.clone()] } else { vec![] };
        f.usage.finish_balances(&claim, &[], &verified).await?;
        let (generation, known) = f.usage.balances(n as i64 + 1).await?.unwrap();
        assert_eq!(generation, n as i64 + 2);
        assert_eq!(known.contains(&org), !clear);
        assert!(f.usage.balances(generation).await?.is_none());
    }
    f.finish().await
}
