//! All ownership decisions use the primary. No database connection crosses
//! a scheduling wait or Runner call.
use super::operation::Operation;
use crate::{
    Action, ApiError, CONFLICT, NOT_FOUND, ResultOf, UNAVAILABLE, UNKNOWN,
    backend::lifecycle::Writer,
};
use cp_contracts::{
    dispatch::{ExecutionOutcome, ExecutionResult, ReportImageDigestRequest},
    types::Resources,
};
use cp_database::{BatchPolicy, Database};
use prost::Message;
use serde_json::Value;
use sqlx::{
    Postgres, Row,
    postgres::{PgArguments, PgRow},
    query::Query,
};

mod cleanup;
pub(crate) use cleanup::{CleanupProgress, VerifiedRemoval};
mod creation;
pub(crate) use creation::Creation;
pub(crate) mod access;
mod lookup;
mod observation;
mod route;
#[cfg(test)]
mod tests;

pub(crate) struct LifecycleStore {
    db: Database,
    region: String,
    writer: Writer,
    // Commerce's database-only fixtures exercise the same transaction code.
    cache: Option<super::Cache>,
    reads: lookup::Reads,
}

pub(crate) struct Owner {
    pub pending_image: Option<Box<super::images::Image>>,
    pub creation: String,
    pub runner: String,
    pub instance: String,
    /// Last committed lifecycle operation for this Box.
    pub box_op_seq: u64,
    pub owner: u64,
    pub epoch: u64,
    pub state: String,
    pub body: Value,
    pub amount: Resources,
    pub pending: Option<String>,
}

pub(crate) enum Lookup {
    Replay(Value),
    Current(Option<Owner>),
}

pub(crate) struct Committed {
    pub result: ExecutionResult,
    pub response: Value,
}

impl Committed {
    pub fn replay(self) -> ResultOf<Value> {
        match self.result.outcome() {
            ExecutionOutcome::Succeeded => Ok(self.response),
            ExecutionOutcome::Failed => Err(ApiError::new(502, "runner_operation_failed")),
            _ => Err(UNKNOWN),
        }
    }
}

fn value(bytes: &[u8]) -> ResultOf<Value> {
    serde_json::from_slice(bytes).map_err(|_| UNKNOWN)
}

fn number(n: u64) -> ResultOf<i64> {
    n.try_into().map_err(|_| UNKNOWN)
}

fn desired(action: Action) -> ResultOf<&'static str> {
    match action {
        Action::Start => Ok("STARTED"),
        Action::Stop => Ok("STOPPED"),
        Action::Delete => Ok("DESTROYED"),
        _ => Err(crate::INVALID),
    }
}

impl LifecycleStore {
    pub fn new(db: Database, cache: super::Cache, bound: usize) -> ResultOf<Self> {
        Self::build(db, cache.region.clone(), Some(cache), bound)
    }

    #[cfg(test)]
    pub fn primary(db: Database, region: String, bound: usize) -> ResultOf<Self> {
        Self::build(db, region, None, bound)
    }

    fn build(
        db: Database,
        region: String,
        cache: Option<super::Cache>,
        bound: usize,
    ) -> ResultOf<Self> {
        let writer = Writer::new(db.clone(), BatchPolicy::default(), bound)?;
        Ok(Self {
            db,
            region,
            writer,
            cache,
            reads: Default::default(),
        })
    }

    pub async fn close(&self) {
        self.writer.close().await;
        if let Some(cache) = &self.cache {
            cache.invalidations.close();
            cache.invalidations.wait().await;
        }
    }

    /// A pending intent, retained disk, or gap in durable usage prevents
    /// retirement. Once an interval is in the outbox any Pod can send it.
    pub async fn has_dependents(&self, runner: &str) -> ResultOf<bool> {
        super::usage::UsageStore(self.db.clone())
            .drained(runner)
            .await
            .map(|drained| !drained)
            .map_err(|_| UNAVAILABLE)
    }

    pub async fn read(&self, org: &str, id: &str) -> ResultOf<Option<Owner>> {
        let row = self.snapshot(org, id, None).await?;
        Self::owner(&row, id)
    }

    /// A completed operation takes precedence even if the Box was deleted
    /// or the same key was presented for a different Box.
    pub async fn lookup(&self, op: &Operation) -> ResultOf<Lookup> {
        let row = self.snapshot(&op.org, &op.box_id, Some(&op.id)).await?;
        if row.get::<Option<&str>, _>("box_id").is_some() {
            return Self::decode_committed(&row, op)?
                .replay()
                .map(Lookup::Replay);
        }
        Self::owner(&row, &op.box_id).map(Lookup::Current)
    }

    async fn snapshot(&self, org: &str, id: &str, key: Option<&str>) -> ResultOf<PgRow> {
        sqlx::query(
            "SELECT done.request_hash, done.response, done.terminal, done.box_id,
                b.operation_id, b.runner_id::text, b.instance_id, b.box_op_seq, b.owner_version,
                b.run_epoch, b.state, b.creation_response,
                CASE WHEN b.image_digest IS NULL THEN b.image_ref END AS image_ref,
                CASE WHEN b.image_digest IS NULL THEN b.image_name END AS image_name,
                CASE WHEN b.image_digest IS NULL THEN b.image_tag END AS image_tag,
                to_char(b.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS updated,
                (SELECT i.operation_id FROM box_lifecycle_intent i
                    WHERE i.org_id=b.org_id AND i.box_id=b.box_id AND i.target_box_op_seq>b.box_op_seq
                    ORDER BY i.target_box_op_seq DESC LIMIT 1) AS pending
             FROM (VALUES ($1::text::uuid, $2::text)) AS request(org_id, box_id)
             LEFT JOIN box_lifecycle_intent done
               ON done.org_id=request.org_id AND done.operation_id=$4 AND done.terminal IS NOT NULL
             LEFT JOIN box_lifecycle b
               ON done.box_id IS NULL AND b.org_id=request.org_id AND b.box_id=request.box_id
              AND b.region_id=$3 AND NOT b.delete_requested AND b.state IN ('STARTED','STOPPED')",
        )
        .bind(org)
        .bind(id)
        .bind(&self.region)
        .bind(key)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)
    }

    fn owner(row: &PgRow, id: &str) -> ResultOf<Option<Owner>> {
        let Some(creation) = row.get::<Option<String>, _>("operation_id") else {
            return Ok(None);
        };
        let mut proof = value(row.get("creation_response"))?;
        let amount = serde_json::from_value(proof["amount"].take()).map_err(|_| UNKNOWN)?;
        let state: String = row.get("state");
        let mut body = proof["body"].take();
        if body["box_id"] != id {
            return Err(UNKNOWN);
        }
        body["status"] = if state == "STARTED" {
            "running"
        } else {
            "stopped"
        }
        .into();
        body["updated_at"] = Value::String(row.get("updated"));
        Ok(Some(Owner {
            pending_image: Self::image(row).map(Box::new),
            creation,
            runner: row.get("runner_id"),
            instance: row
                .get::<Option<String>, _>("instance_id")
                .ok_or(NOT_FOUND)?,
            box_op_seq: row.get::<i64, _>("box_op_seq") as u64,
            owner: row.get::<i64, _>("owner_version") as u64,
            epoch: row.get::<i64, _>("run_epoch") as u64,
            state,
            body,
            amount,
            pending: row.get("pending"),
        }))
    }

    /// Failed launches have no live owner. The primary retains their outcome
    /// even after the Create reply expires or the key names another attempt.
    pub async fn failed_creation(&self, op: &Operation) -> ResultOf<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM box_lifecycle
             WHERE org_id=$1::text::uuid AND box_id=$2 AND region_id=$3
               AND operation_id=$4 AND state='FAILED')",
        )
        .bind(&op.org)
        .bind(&op.box_id)
        .bind(&self.region)
        .bind(&op.creation)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)
    }

    pub async fn has_intent(&self, op: &Operation) -> ResultOf<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM box_lifecycle_intent
            WHERE org_id=$1::text::uuid AND box_id=$2 AND operation_id=$3
              AND creation_operation_id=$4 AND target_box_op_seq=$5 AND terminal IS NULL)",
        )
        .bind(&op.org)
        .bind(&op.box_id)
        .bind(&op.id)
        .bind(&op.creation)
        .bind(number(op.box_op_seq)?)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)
    }

    async fn write_intent(
        &self,
        op: &Operation,
        query: Query<'_, Postgres, PgArguments>,
    ) -> ResultOf<u64> {
        // No INSERT can reach the primary until acquisition succeeds. Once
        // execution starts, a lost reply must leave the intent recoverable.
        let mut connection = self.db.pool().acquire().await.map_err(|error| {
            tracing::warn!(
                operation = op.id,
                pool_timeout = matches!(error, sqlx::Error::PoolTimedOut),
                "could not acquire a connection for lifecycle intent"
            );
            UNAVAILABLE
        })?;
        // A missing owner lets Stop/Delete claim sequence number 2 before Create.
        // Use the writer's lock for both the claim and its cancellation.
        // READ COMMITTED gives the next statement a fresh snapshot after waiting.
        if op.box_op_seq == 2
            && op.instance.is_empty()
            && matches!(op.action, Action::Stop | Action::Delete)
        {
            use sqlx::Connection;
            let mut tx = connection.begin().await.map_err(|_| UNAVAILABLE)?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
                .bind(format!("{}:{}", op.org, op.box_id))
                .execute(&mut *tx)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let written = query.execute(&mut *tx).await.map_err(|_| UNKNOWN)?;
            tx.commit().await.map_err(|_| UNKNOWN)?;
            return Ok(written.rows_affected());
        }
        Ok(query
            .execute(&mut *connection)
            .await
            .map_err(|_| UNKNOWN)?
            .rows_affected())
    }

    pub async fn intend(&self, op: &Operation) -> ResultOf<()> {
        let insert = sqlx::query(
            "INSERT INTO box_lifecycle_intent
                (org_id,box_id,operation_id,creation_operation_id,desired_state,target_box_op_seq,request_hash,
                 precedes_creation)
             SELECT $1::text::uuid,t.box_id,$3,$4,$5,$6,$7,b.box_id IS NULL
             FROM (VALUES ($2::text)) AS t(box_id)
             LEFT JOIN box_lifecycle b ON b.box_id=t.box_id
             WHERE (b.org_id=$1::text::uuid AND b.operation_id=$4 AND b.box_op_seq=$6-1
                    AND b.owner_version=$8 AND NOT b.delete_requested)
                OR ($9 AND $6=2 AND b.box_id IS NULL)
             ON CONFLICT DO NOTHING"
        ).bind(&op.org).bind(&op.box_id).bind(&op.id).bind(&op.creation)
            .bind(desired(op.action)?).bind(number(op.box_op_seq)?).bind(&op.hash).bind(number(op.owner)?)
            .bind(op.instance.is_empty() && matches!(op.action,Action::Stop|Action::Delete));
        if self.write_intent(op, insert).await? != 1 {
            return Err(CONFLICT);
        }
        self.invalidate(op);
        Ok(())
    }

    /// Retain the operation ID even when cancellation arrives before intend().
    /// A late INSERT must conflict without blocking a different operation.
    pub async fn cancel(&self, op: &Operation) -> ResultOf<()> {
        if op.action != Action::Create {
            let cancel = sqlx::query(
                "INSERT INTO box_lifecycle_intent AS i
                    (org_id,box_id,operation_id,creation_operation_id,desired_state,request_hash,target_box_op_seq)
                 VALUES ($1::text::uuid,$2,$3,$4,$5,$6,NULL)
                 ON CONFLICT (org_id,operation_id) DO UPDATE SET target_box_op_seq=NULL
                 WHERE i.box_id=excluded.box_id AND i.creation_operation_id=excluded.creation_operation_id
                   AND i.desired_state=excluded.desired_state AND i.request_hash=excluded.request_hash
                   AND (i.target_box_op_seq=$7 OR i.target_box_op_seq IS NULL) AND i.terminal IS NULL",
            )
            .bind(&op.org)
            .bind(&op.box_id)
            .bind(&op.id)
            .bind(&op.creation)
            .bind(desired(op.action)?)
            .bind(&op.hash)
            .bind(number(op.box_op_seq)?);
            if self.write_intent(op, cancel).await.map_err(|_| UNKNOWN)? != 1 {
                return Err(UNKNOWN);
            }
            self.invalidate(op);
        }
        Ok(())
    }

    pub async fn commit_change(&self, op: &Operation, result: &ExecutionResult) -> ResultOf<()> {
        let state = if result.outcome() == ExecutionOutcome::Succeeded {
            desired(op.action)?
        } else if op.action == Action::Start && result.residual.is_none() {
            "STOPPED"
        } else {
            "PENDING_VERIFY"
        };
        self.write_change(
            op,
            state,
            result.run_epoch,
            &result.image_digest,
            result.image_size_bytes,
            &result.encode_to_vec(),
        )
        .await
    }

    // Cleanup and normal lifecycle outcomes use the very same ownership
    // and operation sequence checks. A lost reply can only replay these exact bytes.
    async fn write_change(
        &self,
        op: &Operation,
        state: &str,
        run_epoch: u64,
        digest: &str,
        image_size: i64,
        terminal: &[u8],
    ) -> ResultOf<()> {
        let response = serde_json::to_vec(&op.body).map_err(|_| UNKNOWN)?;
        let changed = sqlx::query(concat!(
            include_str!("lifecycle/change.sql"),
            include_str!("usage/close.sql"),
            " UPDATE box_lifecycle_intent i SET terminal=$12,response=$13 FROM changed c
              WHERE i.org_id=c.org_id AND i.box_id=c.box_id AND i.operation_id=c.operation_id"
        ))
        .bind(&op.org)
        .bind(&op.box_id)
        .bind(&op.id)
        .bind(&op.hash)
        .bind(number(op.box_op_seq)?)
        .bind(&op.runner)
        .bind(number(op.owner)?)
        .bind(&op.instance)
        .bind(number(op.epoch)?)
        .bind(state)
        .bind(number(run_epoch)?)
        .bind(terminal)
        .bind(&response)
        .bind((state == "STARTED" && super::images::valid_digest(digest)).then_some(digest))
        .bind(&op.creation)
        .bind(&self.region)
        .bind(op.cleaning())
        .bind(image_size.max(0))
        .execute(self.db.pool())
        .await;
        if changed.is_ok_and(|r| r.rows_affected() == 1) {
            self.invalidate(op);
            return Ok(());
        }
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM box_lifecycle_intent WHERE org_id=$1::text::uuid
              AND operation_id=$2 AND box_id=$3 AND creation_operation_id=$4 AND target_box_op_seq=$5
              AND request_hash=$6 AND terminal=$7 AND response=$8)",
        )
        .bind(&op.org)
        .bind(&op.id)
        .bind(&op.box_id)
        .bind(&op.creation)
        .bind(number(op.box_op_seq)?)
        .bind(&op.hash)
        .bind(terminal)
        .bind(&response)
        .fetch_one(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?
        .then_some(())
        .ok_or(UNKNOWN)?;
        self.invalidate(op);
        Ok(())
    }

    pub async fn committed(&self, op: &Operation) -> ResultOf<Option<Committed>> {
        let found = sqlx::query(
            "SELECT request_hash,response,terminal,box_id FROM box_lifecycle_intent
             WHERE org_id=$1::text::uuid AND operation_id=$2 AND terminal IS NOT NULL",
        )
        .bind(&op.org)
        .bind(&op.id)
        .fetch_optional(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?;
        found
            .as_ref()
            .map(|row| Self::decode_committed(row, op))
            .transpose()
    }

    fn decode_committed(row: &PgRow, op: &Operation) -> ResultOf<Committed> {
        if row.get::<Option<&str>, _>("request_hash") != Some(&op.hash) {
            return Err(ApiError::new(409, "idempotency_request_mismatch"));
        }
        let response = value(row.get("response"))?;
        let result =
            ExecutionResult::decode(row.get::<&[u8], _>("terminal")).map_err(|_| UNKNOWN)?;
        if result.org_id != op.org
            || result.operation_id != op.id
            || result.box_id != row.get::<&str, _>("box_id")
            || (op.target.is_some()
                && (result.box_id != op.box_id
                    || result.attempt_no != op.attempt
                    || result.runner_id != op.target()?.runner
                    || result.box_op_seq != op.box_op_seq))
        {
            return Err(UNKNOWN);
        }
        Ok(Committed { result, response })
    }

    pub async fn digest(
        &self,
        r: &ReportImageDigestRequest,
    ) -> ResultOf<Option<super::images::Image>> {
        let changed = sqlx::query(
            "UPDATE box_lifecycle b SET image_digest=$6,image_size_bytes=$8 WHERE runner_id=$1::text::uuid AND org_id=$2::text::uuid
             AND (image_digest IS NULL OR image_digest=$6)
             AND instance_id=$3 AND run_epoch=$4 AND state='STARTED' AND (operation_id=$5 AND attempt_no=$7
             OR EXISTS (SELECT FROM box_lifecycle_intent i WHERE i.org_id=b.org_id AND i.box_id=b.box_id
                AND i.operation_id=$5 AND i.target_box_op_seq=b.box_op_seq AND terminal IS NOT NULL))
             RETURNING image_ref,image_name,image_tag"
        ).bind(&r.runner_id).bind(&r.org_id).bind(&r.instance_id).bind(number(r.run_epoch)?).bind(&r.operation_id)
            .bind(&r.image_digest).bind(i64::from(r.attempt_no)).bind(r.image_size_bytes)
            .fetch_optional(self.db.pool()).await.map_err(|_|UNKNOWN)?.ok_or(NOT_FOUND)?;
        Ok(Self::image(&changed))
    }

    fn image(changed: &PgRow) -> Option<super::images::Image> {
        changed
            .get::<Option<String>, _>("image_ref")
            .map(|reference| super::images::Image {
                reference,
                name: changed.get("image_name"),
                tag: changed.get("image_tag"),
                registered: false,
            })
    }
}
