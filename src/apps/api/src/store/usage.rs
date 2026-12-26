//! SQL boundaries for periodic settlement, delivery, and retirement.
mod collection;
pub(crate) use collection::Collector;

use cp_commerce::{Allocation, ClosedPeriod};
use cp_database::Database;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

// Keep the daily transaction short for concurrent Stop. A claim only
// touches closed intervals and can amortize a larger batch.
pub(crate) const CLAIM_BATCH: usize = 512;
pub(crate) const ROLLOVER_BATCH: i64 = 64;

#[derive(Clone)]
pub(crate) struct UsageStore(pub Database);

pub(crate) struct Batch {
    pub claim: String,
    pub ids: Vec<i64>,
    pub periods: Vec<ClosedPeriod>,
}

fn allocation(row: &PgRow) -> Result<Allocation, sqlx::Error> {
    Ok(Allocation {
        organization_id: row.try_get("org_id")?,
        box_id: row.try_get("box_id")?,
        region: row.try_get("region_id")?,
        start_at_ms: row.try_get("start_ms")?,
        cpu: row.try_get::<i64, _>("cpu_milli")? as f64 / 1000.,
        gpu: 0.,
        mem: row.try_get::<i64, _>("mem_mib")? as f64 / 1024.,
        disk: row.try_get::<i64, _>("disk_bytes")? as f64 / (1_u64 << 30) as f64,
    })
}

impl UsageStore {
    pub async fn rollover(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(concat!(
            include_str!("usage/rollover.sql"),
            include_str!("usage/close.sql"),
            " SELECT count(*) FROM changed"
        ))
        .bind(ROLLOVER_BATCH)
        .fetch_one(self.0.pool())
        .await
    }

    /// A single statement persists the lease and releases the connection
    /// before the caller serializes or sends any HTTP request.
    pub async fn claim(&self) -> Result<Batch, sqlx::Error> {
        let claim = Uuid::new_v4().to_string();
        let rows = sqlx::query(
            "WITH due AS (
                SELECT id FROM usage_outbox
                WHERE available_at <= statement_timestamp()
                ORDER BY available_at,id LIMIT $1 FOR UPDATE SKIP LOCKED
             )
             UPDATE usage_outbox u SET claim=$2::text::uuid,attempts=u.attempts+1,
                  available_at=statement_timestamp()+interval '60 seconds'
             FROM due d WHERE u.id=d.id
             RETURNING u.id,org_id::text,box_id,region_id,start_ms,end_ms,cpu_milli,mem_mib,disk_bytes"
        )
        // An idle poll can cache a plan that scans the entire next backlog.
        .persistent(false)
        .bind(CLAIM_BATCH as i64)
        .bind(&claim)
        .fetch_all(self.0.pool())
        .await?;
        let mut batch = Batch {
            claim,
            ids: Vec::with_capacity(rows.len()),
            periods: Vec::with_capacity(rows.len()),
        };
        for row in rows {
            batch.ids.push(row.try_get("id")?);
            batch.periods.push(ClosedPeriod {
                allocation: allocation(&row)?,
                end_at_ms: row.try_get("end_ms")?,
            });
        }
        Ok(batch)
    }

    /// An expired sender cannot acknowledge another API's retry or change its delay.
    pub async fn finish(
        &self,
        claim: &str,
        ids: &[i64],
        accepted: bool,
    ) -> Result<u64, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE usage_outbox SET claim=NULL,
               delivered_at=CASE WHEN $3 THEN statement_timestamp() END,
               available_at=CASE WHEN NOT $3 THEN statement_timestamp() +
                 least(900,1 << least(attempts,10)) * interval '1 second' END
             WHERE id=ANY($1) AND claim=$2::text::uuid AND delivered_at IS NULL
               AND available_at > statement_timestamp()",
        )
        .bind(ids)
        .bind(claim)
        .bind(accepted)
        .execute(self.0.pool())
        .await?
        .rows_affected())
    }

    pub async fn backlog(&self) -> Result<(i64, i64), sqlx::Error> {
        sqlx::query_as(
            "SELECT count(*),coalesce(extract(epoch FROM statement_timestamp()-min(created_at))::bigint,0)
             FROM usage_outbox WHERE available_at IS NOT NULL"
        ).fetch_one(self.0.pool()).await
    }

    /// This is only the durable usage check. The caller must also verify
    /// the Runner's final journal, capacity and outstanding dispatches.
    pub async fn drained(&self, runner: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(include_str!("usage/drained.sql"))
            .bind(runner)
            .fetch_one(self.0.pool())
            .await
    }
}
