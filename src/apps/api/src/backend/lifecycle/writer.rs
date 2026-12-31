//! An admitted result outlives its HTTP waiter. Only database work holds a pool lease.
use super::{
    ApiError, Database, Event, Item, ReservationRef, STALE, UNAVAILABLE, UNKNOWN, Value, bigint,
    binding, receipt, verify_stored,
};
use crate::store::operation::Operation;
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_contracts::dispatch::{ExecutionOutcome, ExecutionResult};
use cp_database::BatchPolicy;
use prost::Message;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, QueryBuilder, Row, postgres::PgRow};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

type Key = (String, String);
type Outcome = Result<Value, ApiError>;
const BUSY: ApiError = ApiError::new(503, "commit_queue_full");
const CLOSED: ApiError = ApiError::new(503, "commit_queue_closed");

struct Creation {
    binding: ReservationRef,
    hash: String,
    result_id: String,
    state: String,
    instance_id: Option<String>,
    typed: bool,
    persistence: Option<Arc<crate::completion::Persistence>>,
    allocation: Option<[i64; 3]>,
    digest: String,
    proof: Vec<u8>,
    response: Value,
    run_epoch: i64,
}

impl Creation {
    fn new(item: &Item, event: &Event, body: &Value) -> Result<Self, ApiError> {
        let r = binding(item)?;
        let terminal = receipt(&event.result_bytes)?;
        if event.org_id != r.org_id
            || event.operation_id != r.operation_id
            || event.attempt_no != r.attempt_no
            || terminal.kind != event.status
            || terminal.org_id != r.org_id
            || terminal.operation_id != r.operation_id
            || terminal.attempt_no != r.attempt_no
            || terminal.box_id != r.box_id
            || terminal.runner_id != r.runner_id
            || terminal.host_epoch != r.host_epoch
            || terminal.hold_id != r.hold_id
            || r.hold_id.is_empty()
            || r.attempt_no == 0
            || r.box_id.len() != 12
            || !r.box_id.bytes().all(|b| b.is_ascii_alphanumeric())
            || uuid::Uuid::parse_str(&r.org_id).is_err()
            || uuid::Uuid::parse_str(&r.runner_id).is_err()
        {
            return Err(UNKNOWN);
        }
        let response = if terminal.kind == "FAILED" {
            json!({"error":"startup_failed"})
        } else if body["box_id"] == r.box_id {
            body.clone()
        } else {
            return Err(UNKNOWN);
        };
        let proof = serde_json::to_vec(
            &json!({"result":STANDARD.encode(&event.result_bytes),"body":response}),
        )
        .map_err(|_| UNKNOWN)?;
        Ok(Self {
            binding: r.clone(),
            hash: item.request_hash.clone(),
            run_epoch: bigint(terminal.run_epoch.unwrap_or_default())?,
            result_id: terminal.result_id,
            state: terminal.kind,
            instance_id: terminal.instance_id,
            typed: false,
            persistence: None,
            allocation: None,
            digest: format!("{:x}", Sha256::digest(&event.result_bytes)),
            proof,
            response,
        })
    }

    fn key(&self) -> Key {
        (
            self.binding.org_id.clone(),
            self.binding.operation_id.clone(),
        )
    }
}

struct Job {
    row: Creation,
    reply: oneshot::Sender<Outcome>,
}

#[derive(Clone)]
pub struct Writer {
    ingress: Arc<Mutex<Option<mpsc::Sender<Job>>>>,
    task: Arc<tokio::sync::Mutex<Option<JoinHandle<()>>>>,
    max_wait: Duration,
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("max_wait", &self.max_wait)
            .finish_non_exhaustive()
    }
}

impl Writer {
    /// Build one queue per dispatcher group. Each row binds at most eighteen PG parameters.
    pub fn new(db: Database, policy: BatchPolicy, bound: usize) -> Result<Self, ApiError> {
        if !(1..=u16::MAX as usize / 18).contains(&policy.max_rows)
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&bound)
        {
            return Err(ApiError::new(500, "invalid_commit_limits"));
        }
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| UNAVAILABLE)?;
        let (tx, mut rx) = mpsc::channel::<Job>(bound);
        let task = runtime.spawn(async move {
            while let Ok(Some(jobs)) = policy.next(&mut rx).await {
                let rows: Vec<_> = jobs.iter().map(|j| &j.row).collect();
                tracing::debug!(rows = rows.len(), "lifecycle commit batch");
                let replies = commit(&db, &rows).await;
                for (job, reply) in jobs.into_iter().zip(replies) {
                    // A disconnected caller can recover the same operation from the primary.
                    let _ = job.reply.send(reply);
                }
            }
        });
        Ok(Self {
            ingress: Arc::new(Mutex::new(Some(tx))),
            task: Arc::new(tokio::sync::Mutex::new(Some(task))),
            max_wait: policy.max_wait,
        })
    }

    /// Limit time waiting for queue space. Once admitted, cancellation cannot cancel a commit.
    pub async fn persist(&self, item: &Item, event: &Event, body: &Value) -> Outcome {
        self.enqueue(Creation::new(item, event, body)?).await
    }

    /// Only a confirmed, unique insert can return success. The typed caller
    /// resolves conflicts and ambiguous commits using the full creation proof.
    pub(crate) async fn record(
        &self,
        op: &Operation,
        result: &ExecutionResult,
        region: &str,
        persistence: Option<Arc<crate::completion::Persistence>>,
    ) -> Result<(), ApiError> {
        let t = op.target()?;
        let raw = result.encode_to_vec();
        let success = result.outcome() == ExecutionOutcome::Succeeded;
        let binding = ReservationRef {
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            box_id: op.box_id.clone(),
            runner_id: t.runner.clone(),
            attempt_no: op.attempt,
            region_id: region.to_owned(),
            hold_id: t.hold.clone(),
            ledger_epoch: t.ledger,
            stream_epoch: t.stream,
            ..Default::default()
        };
        let proof = serde_json::to_vec(&json!({
            "dispatch":STANDARD.encode(&raw),"body":op.body,"amount":op.amount,
            "hold":t.hold,"stream":t.stream,"ledger":t.ledger,"process":t.process,
        }))
        .map_err(|_| UNKNOWN)?;
        self.enqueue(Creation {
            binding,
            hash: op.hash.clone(),
            result_id: result.result_id.clone(),
            state: if success { "STARTED" } else { "FAILED" }.into(),
            instance_id: success.then(|| result.instance_id.clone()),
            typed: true,
            persistence,
            allocation: success.then_some([
                bigint(op.amount.cpu_milli)?,
                bigint(op.amount.memory_mib)?,
                bigint(op.amount.disk_bytes)?,
            ]),
            digest: format!("{:x}", Sha256::digest(&raw)),
            proof,
            response: op.body.clone(),
            run_epoch: bigint(result.run_epoch)?,
        })
        .await
        .map(|_| ())
    }

    async fn enqueue(&self, row: Creation) -> Outcome {
        let sender = self
            .ingress
            .lock()
            .map_err(|_| CLOSED)?
            .clone()
            .ok_or(CLOSED)?;
        let permit = tokio::time::timeout(self.max_wait, sender.reserve_owned())
            .await
            .map_err(|_| BUSY)?
            .map_err(|_| CLOSED)?;
        let (reply, result) = oneshot::channel();
        drop(permit.send(Job { row, reply }));
        result.await.unwrap_or(Err(UNKNOWN))
    }

    /// Stop accepting from all clones and drain admitted work. The caller owns the pool.
    pub async fn close(&self) {
        self.ingress.lock().expect("commit sender lock").take();
        let mut task = self.task.lock().await;
        if let Some(handle) = task.as_mut() {
            if handle.await.is_err() {
                tracing::error!("lifecycle writer aborted");
            }
            task.take();
        }
    }
}

pub async fn persist(db: &Database, item: &Item, event: &Event, body: &Value) -> Outcome {
    let row = Creation::new(item, event, body)?;
    commit(db, &[&row]).await.pop().ok_or(UNKNOWN)?
}

pub(super) async fn readback(
    db: &Database,
    requests: &[&ReservationRef],
) -> Result<HashMap<Key, PgRow>, ApiError> {
    if requests.is_empty() {
        return Ok(HashMap::new());
    }
    let (orgs, ops): (Vec<_>, Vec<_>) = requests
        .iter()
        .map(|r| (r.org_id.as_str(), r.operation_id.as_str()))
        .unzip();
    let rows=sqlx::query("SELECT org_id::text,operation_id,box_id,request_hash,attempt_no,creation_result_id,creation_result_hash,
        creation_response,runner_id::text,owner_version,box_op_seq,instance_id,run_epoch,state,
        COALESCE(b.creation_superseded, EXISTS(SELECT FROM box_lifecycle_intent i WHERE i.org_id=b.org_id AND i.box_id=b.box_id
            AND (i.target_box_op_seq>b.box_op_seq OR
                (i.precedes_creation AND i.target_box_op_seq=2 AND i.creation_operation_id=b.operation_id)))) AS superseded
        FROM box_lifecycle b WHERE (org_id,operation_id) IN
            (SELECT org::uuid,op FROM unnest($1::text[],$2::text[]) AS wanted(org,op))")
        .bind(orgs).bind(ops).fetch_all(db.pool()).await.map_err(|_|UNAVAILABLE)?;
    Ok(rows
        .into_iter()
        .map(|row| ((row.get("org_id"), row.get("operation_id")), row))
        .collect())
}

enum Failure {
    RejectedRow,
    Unavailable,
}

/// Isolate a constraint failure only after a confirmed rollback. Never split an ambiguous commit.
async fn commit(db: &Database, rows: &[&Creation]) -> Vec<Outcome> {
    match write(db, rows).await {
        Ok(replies) => replies,
        Err(Failure::RejectedRow) if rows.len() > 1 => {
            let mut replies = Vec::with_capacity(rows.len());
            for row in rows {
                let result = write(db, &[*row])
                    .await
                    .ok()
                    .and_then(|mut batch| batch.pop())
                    .unwrap_or(Err(UNAVAILABLE));
                replies.push(result);
            }
            replies
        }
        Err(_) => vec![Err(UNAVAILABLE); rows.len()],
    }
}

fn statement_failure(error: &sqlx::Error) -> cp_common::telemetry::client::CallResult {
    use cp_common::telemetry::client::CallResult;
    if error
        .as_database_error()
        .is_some_and(|e| e.code().as_deref() == Some("57014"))
    {
        CallResult::Timeout
    } else {
        CallResult::Error
    }
}

async fn write(db: &Database, rows: &[&Creation]) -> Result<Vec<Outcome>, Failure> {
    let mut tx = db.begin().await.map_err(|_| Failure::Unavailable)?;
    use cp_common::telemetry::client::CallResult;
    let transaction = db.transaction_timer(rows.len());
    // Every writer locks the same org/box before checking early Stop/Delete intents.
    // Sort first so overlapping batches acquire these locks in the same order.
    let mut locks: Vec<_> = rows
        .iter()
        .map(|row| format!("{}:{}", row.binding.org_id, row.binding.box_id))
        .collect();
    locks.sort_unstable();
    locks.dedup();
    let locked = sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(k,0)) FROM unnest($1::text[]) AS keys(k)",
    )
    .bind(locks)
    .execute(&mut *tx)
    .await;
    if let Err(e) = locked {
        transaction.finish(statement_failure(&e));
        return Err(Failure::Unavailable);
    }
    let mut insert=QueryBuilder::<Postgres>::new("INSERT INTO box_lifecycle
        (box_id,org_id,operation_id,request_hash,attempt_no,creation_result_id,creation_result_hash,
         creation_response,region_id,runner_id,owner_version,box_op_seq,run_epoch,instance_id,state,
         created_at,updated_at,name,usage_start_ms,usage_epoch,spec_cpu_milli,spec_mem_mib,spec_disk_bytes,
         creation_superseded)
         SELECT v.*, EXISTS(SELECT FROM box_lifecycle_intent i
             WHERE i.org_id=v.org_id AND i.box_id=v.box_id
               AND i.creation_operation_id=v.operation_id AND i.target_box_op_seq=2)
         FROM (");
    insert.push_values(rows, |mut values, row| {
        let r = &row.binding;
        values
            .push_bind(&r.box_id)
            .push_bind(&r.org_id)
            .push_unseparated("::text::uuid")
            .push_bind(&r.operation_id)
            .push_bind(&row.hash)
            .push_bind(i64::from(r.attempt_no))
            .push_bind(&row.result_id)
            .push_bind(&row.digest)
            .push_bind(&row.proof)
            .push_bind(&r.region_id)
            .push_bind(&r.runner_id)
            .push_unseparated("::text::uuid")
            .push("1")
            .push("1")
            .push_bind(row.run_epoch)
            .push_bind(&row.instance_id)
            .push_bind(&row.state)
            .push("statement_timestamp()")
            .push("statement_timestamp()")
            .push_bind(row.response["name"].as_str());
        if let Some([cpu, mem, disk]) = row.allocation {
            values
                .push("floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint")
                .push_bind(row.run_epoch)
                .push_bind(cpu)
                .push_bind(mem)
                .push_bind(disk);
        } else {
            values
                .push("NULL::bigint")
                .push("NULL::bigint")
                .push("NULL::bigint")
                .push("NULL::bigint")
                .push("NULL::bigint");
        }
    });
    insert.push(
        ") AS v(box_id,org_id,operation_id)
         ON CONFLICT (org_id,operation_id) DO NOTHING
         RETURNING org_id::text,operation_id,box_id,creation_superseded",
    );
    let inserted = match insert.build().fetch_all(&mut *tx).await {
        Ok(rows) => rows,
        Err(error) => {
            let rollback = tx.rollback().await;
            transaction.finish(statement_failure(&error));
            rollback.map_err(|_| Failure::Unavailable)?;
            return Err(
                if error
                    .as_database_error()
                    .and_then(|e| e.code())
                    .is_some_and(|c| c.starts_with("23"))
                {
                    Failure::RejectedRow
                } else {
                    Failure::Unavailable
                },
            );
        }
    };
    let committed = db.commit(tx).await;
    let committed_at = std::time::Instant::now();
    transaction.finish(match &committed {
        Ok(()) => CallResult::Ok,
        Err(cp_database::Error::UnknownWrite(_)) => CallResult::Unknown,
        Err(_) => CallResult::Error,
    });
    let mut confirmed: HashMap<Key, (String, bool)> = match committed {
        Ok(()) => inserted
            .into_iter()
            .map(|row| {
                (
                    (row.get("org_id"), row.get("operation_id")),
                    (row.get("box_id"), row.get("creation_superseded")),
                )
            })
            .collect(),
        Err(cp_database::Error::UnknownWrite(_)) => HashMap::new(),
        Err(_) => return Err(Failure::Unavailable),
    };
    // RETURNING is unordered. If a key appears twice, neither caller can
    // assume it won. Verify both against the persisted evidence instead.
    if confirmed.len() < rows.len() {
        let mut seen = HashSet::new();
        for row in rows {
            if !seen.insert((&row.binding.org_id, &row.binding.operation_id)) {
                confirmed.remove(&row.key());
            }
        }
    }
    let mut missing = Vec::new();
    let mut replies = Vec::with_capacity(rows.len());
    let mut positions = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let decision = confirmed
            .remove(&row.key())
            .and_then(|(id, superseded)| (id == row.binding.box_id).then_some(superseded));
        if decision.is_some()
            && let Some(write) = &row.persistence
        {
            write.inserted(committed_at);
        }
        match decision {
            Some(false) if row.typed => replies.push(Ok(Value::Null)),
            Some(false) => replies.push(Ok(row.response.clone())),
            Some(true) => replies.push(Err(STALE)),
            None if row.typed => replies.push(Err(UNKNOWN)),
            None => {
                positions.push(index);
                missing.push(&row.binding);
                replies.push(Err(UNKNOWN));
            }
        }
    }
    if !missing.is_empty() {
        let saved = readback(db, &missing).await;
        for index in positions {
            let row = rows[index];
            replies[index] = saved
                .as_ref()
                .ok()
                .and_then(|records| records.get(&row.key()))
                .ok_or(UNKNOWN)
                .and_then(|stored| verify_stored(stored, &row.binding, &row.hash));
        }
    }
    Ok(replies)
}
