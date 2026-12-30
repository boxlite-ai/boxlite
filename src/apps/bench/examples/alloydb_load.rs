//! Open-loop load against the API lifecycle writer and a disposable PostgreSQL primary.
#[path = "support/load.rs"]
mod load;
#[path = "support/postgres.rs"]
mod postgres;

use cp_api::backend::lifecycle::Writer;
use cp_contracts::rpc::{Event, Item, ReservationRef, RunnerResult};
use cp_database::{BatchPolicy, Config, Database};
use load::{Schedule, setting};
use postgres::{Check, Tunnel};
use prost::Message;
use serde_json::{Value, json};
use std::sync::Arc;
use std::{process::ExitCode, time::Duration};
use uuid::Uuid;
const MIGRATION: &str = concat!(
    include_str!("../../migrations/0001_control_plane.sql"),
    include_str!("../../migrations/0003_box_operations.sql"),
    include_str!("../../migrations/0004_commerce.sql"),
    include_str!("../../migrations/0005_box_names.sql"),
    include_str!("../../migrations/0006_creation_outcome.sql"),
    include_str!("../../migrations/0007_box_op_seq.sql"),
    include_str!("../../migrations/0008_image_catalog.sql"),
);
struct Request(Item, Event, Value);

impl Request {
    fn new(org: &str, op: &str, id: &str, runner: &str) -> Self {
        let binding = ReservationRef {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: 1,
            box_id: id.into(),
            runner_id: runner.into(),
            host_epoch: 1,
            hold_id: "proof".into(),
            region_id: "local".into(),
            ..Default::default()
        };
        let proof = RunnerResult {
            org_id: org.into(),
            operation_id: op.into(),
            box_id: id.into(),
            attempt_no: 1,
            runner_id: binding.runner_id.clone(),
            hold_id: binding.hold_id.clone(),
            host_epoch: 1,
            wire_version: 1,
            kind: "STARTED".into(),
            instance_id: Some("instance".into()),
            run_epoch: Some(1),
            result_id: Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let row = Item {
            reservation: Some(binding),
            request_hash: "same".into(),
            ..Default::default()
        };
        let event = Event {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: 1,
            status: "STARTED".into(),
            result_bytes: proof.encode_to_vec(),
            ..Default::default()
        };
        Self(row, event, json!({"box_id":id}))
    }
    async fn send(&self, writer: &Writer) -> Result<Value, cp_api::ApiError> {
        writer.persist(&self.0, &self.1, &self.2).await
    }
}
async fn migrate(db: &Database, schema: &str, database: &str) -> Check {
    let mut tx = db.begin().await.map_err(|_| "begin migration")?;
    let (name, version, writable): (String, i32, bool) = sqlx::query_as(
        "SELECT current_database()::text,current_setting('server_version_num')::int,
                NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off' AND EXISTS (SELECT FROM pg_catalog.pg_stat_ssl WHERE pid=pg_backend_pid() AND ssl AND version LIKE 'TLS%')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| "primary preflight")?;
    if name != database || version < 160000 || !writable {
        return Err("need isolated writable PG16+ primary");
    }
    // DDL identifiers cannot be bound. Require the generated load schema exactly.
    if !schema
        .strip_prefix("cp_load_")
        .is_some_and(|suffix| suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("invalid load schema");
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&mut *tx)
        .await
        .map_err(|_| "create isolated schema")?;
    let active: Option<String> = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| "schema selection")?;
    if active.as_deref() != Some(schema) {
        return Err("refusing migration outside the unique schema");
    }
    sqlx::raw_sql(MIGRATION)
        .execute(&mut *tx)
        .await
        .map_err(|_| "lifecycle migration failed")?;
    let valid: bool = sqlx::query_scalar(
        "SELECT
          (SELECT count(*)=3 FROM information_schema.tables WHERE table_schema=$1
            AND table_name IN ('box_lifecycle','box_lifecycle_intent','scaling_plan'))
          AND EXISTS(SELECT FROM information_schema.columns WHERE table_schema=$1
            AND table_name='box_lifecycle' AND column_name='creation_response' AND data_type='bytea')
          AND EXISTS(SELECT FROM pg_indexes WHERE schemaname=$1 AND indexname='box_creation_once'
            AND indexdef LIKE 'CREATE UNIQUE INDEX%')",
    )
    .bind(schema)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| "schema readback")?;
    if !valid {
        return Err("unexpected migration shape");
    }
    db.commit(tx)
        .await
        .map_err(|_| "migration commit unknown")?;
    Ok(())
}

struct Lane {
    writer: Writer,
    runner: String,
    org: String,
}
impl Lane {
    async fn request(&self, index: u64) -> Check {
        let id = format!("{index:012}");
        let request = Request::new(&self.org, &id, &id, &self.runner);
        match request.send(&self.writer).await {
            Ok(value) if value == request.2 => Ok(()),
            Ok(_) => Err("incorrect_response"),
            Err(error) => Err(error.code),
        }
    }
}

async fn exercise(
    first: &Database,
    tunnel: &Tunnel,
    config: &Config,
    schema: &str,
    schedule: Schedule,
    writers: usize,
    max_rows: usize,
) -> Check<Value> {
    let mut dbs = vec![first.clone()];
    let extra = futures::future::try_join_all(
        (1..writers).map(|_| Database::connect(tunnel.url.as_str(), config)),
    )
    .await
    .map_err(|_| "writer pool init")?;
    dbs.extend(extra);
    let org = Uuid::new_v4().to_string();
    let mut lanes = Vec::new();
    for db in &dbs {
        let valid:bool = sqlx::query_scalar(
            "SELECT current_database()::text=$1 AND current_schema()::text=$2
             AND ssl AND version LIKE 'TLS%' FROM pg_catalog.pg_stat_ssl WHERE pid=pg_backend_pid()",
        ).bind(&tunnel.database).bind(schema).fetch_one(db.pool()).await.map_err(|_|"TLS check")?;
        if !valid {
            return Err("invalid TLS session or schema");
        }
        let writer = Writer::new(
            db.clone(),
            BatchPolicy {
                max_rows,
                max_wait: Duration::from_secs(1),
            },
            schedule.window,
        )
        .map_err(|_| "writer init")?;
        lanes.push(Arc::new(Lane {
            writer,
            org: org.clone(),
            runner: Uuid::new_v4().to_string(),
        }));
    }
    let mut report = load::drive(
        schedule,
        |index| {
            let lane = lanes[index as usize % lanes.len()].clone();
            async move { lane.request(index).await }
        },
        |_| {},
    )
    .await;
    for lane in lanes {
        lane.writer.close().await;
    }
    let closed = futures::future::join_all(dbs[1..].iter().map(Database::close))
        .await
        .into_iter()
        .all(|status| status.is_ok());
    let (rows, transactions): (i64, i64) = sqlx::query_as(
        "SELECT count(*),count(DISTINCT xmin::text) FROM box_lifecycle WHERE org_id=$1::text::uuid",
    )
    .bind(&org)
    .fetch_one(first.pool())
    .await
    .map_err(|_| "row verification")?;
    report["writers"] = json!(writers);
    report["pool_size_per_writer"] = json!(1);
    report["batch_max_rows"] = json!(max_rows);
    report["tls_verified"] = json!(true);
    report["rows"] = json!(rows);
    report["distinct_xmin"] = json!(transactions);
    report["counts_match"] = json!(report["success_total"] == rows);
    report["pools_closed"] = json!(closed);
    Ok(report)
}

async fn run() -> Check<Value> {
    let schedule = Schedule::from_env("ALLOY_SECONDS")?;
    let writers = setting("ALLOY_WRITERS", 10)?;
    let rows = setting("ALLOY_BATCH_ROWS", 512)?;
    if !matches!(writers, 10 | 15) || !(1..=5041).contains(&rows) {
        return Err("invalid writer count or row limit");
    }
    let mut tunnel = Tunnel::from_env()?;
    let schema = format!("cp_load_{}", Uuid::new_v4().simple());
    tunnel
        .url
        .query_pairs_mut()
        .append_pair("options[search_path]", &schema);
    let config = Config {
        max_connections: 1,
        acquire_timeout: Duration::from_secs(30),
        statement_timeout: Duration::from_secs(60),
        close_timeout: Duration::from_secs(15),
        ..Default::default()
    };
    let db = Database::connect(tunnel.url.as_str(), &config)
        .await
        .map_err(|_| "connect")?;
    if let Err(reason) = migrate(&db, &schema, &tunnel.database).await {
        let _ = db.close().await;
        return Err(reason);
    }
    let result = exercise(
        &db,
        &tunnel,
        &config,
        &schema,
        schedule,
        writers as usize,
        rows as usize,
    )
    .await;
    let cleaned = sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(db.pool())
        .await
        .is_ok();
    let closed = db.close().await.is_ok();
    let mut report = result.unwrap_or_else(|reason| json!({"failed_stage":reason}));
    let all_closed = closed && report["pools_closed"] == true;
    report["pools_closed"] = json!(all_closed);
    report["temporary_schema_removed"] = json!(cleaned);
    report["cleanup_confirmed"] = json!(cleaned && all_closed);
    Ok(report)
}

#[tokio::main]
async fn main() -> ExitCode {
    load::finish(run().await)
}
