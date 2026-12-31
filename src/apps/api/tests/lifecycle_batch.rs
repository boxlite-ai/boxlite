//! Exercise batching through the API facade and a real PostgreSQL primary.
#[path = "../../crates/clients/database/tests/support/mod.rs"]
mod support;
use cp_api::backend::lifecycle::{Writer, lookup};
use cp_contracts::rpc::{Event, Item, ReservationRef, RunnerResult};
use cp_database::{BatchPolicy, Config, Database};
use prost::Message;
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use uuid::Uuid;

struct Request(Item, Event, Value);

impl Request {
    fn new(org: &str, op: &str, id: &str) -> Self {
        let binding = ReservationRef {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: 1,
            box_id: id.into(),
            runner_id: Uuid::new_v4().to_string(),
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

fn id() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_string()
}

async fn transactions(db: &Database, org: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(distinct xmin::text) FROM box_lifecycle WHERE org_id=$1::text::uuid",
    )
    .bind(org)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

async fn clean(db: &Database, org: &str, expected: u64) {
    let rows = sqlx::query("DELETE FROM box_lifecycle WHERE org_id=$1::text::uuid")
        .bind(org)
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(rows.rows_affected(), expected);
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn one_transaction_for_backlog_and_readback_only_for_conflicts() {
    let db = Database::connect(support::local_url().as_str(), &Config::default())
        .await
        .unwrap();
    assert!(Writer::new(db.clone(), BatchPolicy::default(), 0).is_err());
    assert!(
        Writer::new(
            db.clone(),
            BatchPolicy {
                max_rows: u16::MAX as usize / 18 + 1,
                ..Default::default()
            },
            4096
        )
        .is_err()
    );
    assert!(
        Writer::new(
            db.clone(),
            BatchPolicy {
                max_rows: 0,
                ..Default::default()
            },
            4
        )
        .is_err()
    );
    let writer = Writer::new(
        db.clone(),
        BatchPolicy {
            max_rows: 4,
            max_wait: Duration::from_secs(10),
        },
        8,
    )
    .unwrap();
    let org = Uuid::new_v4().to_string();
    let stable_id = id();
    let mut old = Request::new(&org, "existing", &stable_id);
    old.2["name"] = json!("original-box");
    old.2["metadata"] = json!({"labels":["original"],"nested":{"enabled":true}});
    // A single result never waits for the ten-second batch budget.
    assert_eq!(
        timeout(Duration::from_secs(2), old.send(&writer))
            .await
            .unwrap()
            .unwrap(),
        old.2
    );
    let a = Request::new(&org, "a", &id());
    let b = Request::new(&org, "b", &id());
    let duplicate = Request::new(&org, "existing", &id());
    let mut changed = Request::new(&org, "a", &id());
    changed.0.request_hash = "other".into();
    // On the current-thread runtime all four senders enqueue before the writer runs.
    let (first, second, replay, mismatch) = tokio::join!(biased;
        a.send(&writer),b.send(&writer),duplicate.send(&writer),changed.send(&writer));
    assert_eq!(first.unwrap(), a.2);
    assert_eq!(second.unwrap(), b.2);
    assert_eq!(replay.unwrap(), old.2);
    assert_eq!(mismatch.unwrap_err().code, "idempotency_request_mismatch");
    assert_eq!(transactions(&db, &org).await, 2);
    let names: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT operation_id,name FROM box_lifecycle WHERE org_id=$1::text::uuid ORDER BY operation_id")
            .bind(&org)
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert_eq!(
        names,
        vec![
            ("a".into(), None),
            ("b".into(), None),
            ("existing".into(), Some("original-box".into())),
        ]
    );

    // A Box ID collision is not a replay. Its healthy neighbour still commits.
    let bad = Request::new(&org, "wrong", &stable_id);
    let good = Request::new(&org, "good", &id());
    let (failed, success) = tokio::join!(biased;bad.send(&writer),good.send(&writer));
    assert_eq!(failed.unwrap_err().status, 422);
    assert_eq!(success.unwrap(), good.2);
    assert!(lookup(&db, &bad.0).await.unwrap().is_none());
    assert_eq!(lookup(&db, &old.0).await.unwrap(), Some(old.2.clone()));
    assert_eq!(transactions(&db, &org).await, 3);

    let last = Request::new(&org, "last", &id());
    let another = writer.clone();
    let (result, ()) = tokio::join!(biased;last.send(&writer),another.close());
    assert_eq!(result.unwrap(), last.2);
    assert_eq!(
        last.send(&writer).await.unwrap_err().code,
        "commit_queue_closed"
    );
    clean(&db, &org, 5).await;
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn pending_stop_does_not_replace_a_confirmed_batch_reply() {
    let db = Database::connect(support::local_url().as_str(), &Config::default())
        .await
        .unwrap();
    let writer = Writer::new(db.clone(), BatchPolicy::default(), 4).unwrap();
    let org = Uuid::new_v4().to_string();
    let box_id = id();
    let create = Request::new(&org, "create", &box_id);
    let reply = create.send(&writer).await.unwrap();
    sqlx::query(
        "INSERT INTO box_lifecycle_intent
         (org_id,box_id,operation_id,creation_operation_id,desired_state,target_box_op_seq)
         VALUES ($1::text::uuid,$2,'stop','create','STOPPED',2)",
    )
    .bind(&org)
    .bind(&box_id)
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(lookup(&db, &create.0).await.unwrap(), Some(reply.clone()));
    assert_eq!(create.send(&writer).await.unwrap(), reply);
    writer.close().await;
    sqlx::query("DELETE FROM box_lifecycle_intent WHERE org_id=$1::text::uuid")
        .bind(&org)
        .execute(db.pool())
        .await
        .unwrap();
    clean(&db, &org, 1).await;
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn lost_batch_ack_reconnects_and_verifies_each_primary_result() {
    let mut url = support::local_url();
    let primary = SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    url.set_port(Some(listener.local_addr().unwrap().port()))
        .unwrap();
    url.set_query(Some("sslmode=disable"));
    let config = Config {
        max_connections: 1,
        ..Default::default()
    };
    let fault = tokio::spawn(async move {
        support::drop_commit_ack(&listener, primary, b"INSERT ")
            .await
            .unwrap();
        let (mut downstream, _) = listener.accept().await.unwrap();
        let mut upstream = TcpStream::connect(primary).await.unwrap();
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream)
            .await
            .unwrap();
    });
    let db = Database::connect(url.as_str(), &config).await.unwrap();
    let writer = Writer::new(db.clone(), BatchPolicy::default(), 4).unwrap();
    let org = Uuid::new_v4().to_string();
    let first = Request::new(&org, "one", &id());
    let second = Request::new(&org, "two", &id());
    let (a, b) = tokio::join!(biased;first.send(&writer),second.send(&writer));
    assert_eq!(a.unwrap(), first.2);
    assert_eq!(b.unwrap(), second.2);
    assert_eq!(transactions(&db, &org).await, 1);
    writer.close().await;
    clean(&db, &org, 2).await;
    timeout(Duration::from_secs(5), fault)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn saturated_queue_rejects_excess_and_drains_disconnected_callers() {
    let db = Database::connect(
        support::local_url().as_str(),
        &Config {
            max_connections: 1,
            ..Config::default()
        },
    )
    .await
    .unwrap();
    let held = db.begin().await.unwrap();
    let writer = Writer::new(
        db.clone(),
        BatchPolicy {
            max_rows: 1,
            max_wait: Duration::from_millis(100),
        },
        1,
    )
    .unwrap();
    let org = Uuid::new_v4().to_string();
    let first = Request::new(&org, "first", &id());
    let second = Request::new(&org, "second", &id());
    let excess = Request::new(&org, "excess", &id());
    {
        let mut active = Box::pin(first.send(&writer));
        let mut queued = Box::pin(second.send(&writer));
        assert!(futures::poll!(&mut active).is_pending());
        // The only connection is borrowed. The worker consumes one request, then blocks.
        let (waiting, rejected) = tokio::join!(biased; async {
            tokio::time::timeout(Duration::from_millis(250), &mut queued).await
        }, excess.send(&writer));
        assert!(waiting.is_err());
        assert_eq!(rejected.unwrap_err().code, "commit_queue_full");
    }
    held.rollback().await.unwrap();
    writer.close().await;
    assert_eq!(lookup(&db, &first.0).await.unwrap(), Some(first.2));
    assert_eq!(lookup(&db, &second.0).await.unwrap(), Some(second.2));
    assert!(lookup(&db, &excess.0).await.unwrap().is_none());
    assert_eq!(transactions(&db, &org).await, 2);
    clean(&db, &org, 2).await;
}
