//! The balance poll and allocation snapshot have independent schedules.
use super::{Allocation, UsageStore, allocation};
use sqlx::Row;
use uuid::Uuid;

pub(crate) const MAX_ALLOCATIONS: usize = 100_000;

pub(crate) struct Snapshot {
    pub as_of: i64,
    pub open: Vec<Allocation>,
}

#[derive(Clone, Copy)]
pub(crate) enum Collector {
    Balances,
    Allocations,
}

impl Collector {
    fn task(self) -> &'static str {
        match self {
            Self::Balances => "balances",
            Self::Allocations => "allocations",
        }
    }
}

impl UsageStore {
    pub async fn acquire(&self, task: Collector) -> Result<Option<String>, sqlx::Error> {
        let claim = Uuid::new_v4().to_string();
        sqlx::query_scalar(
            "UPDATE commerce_task SET claim=$2::text::uuid, available_at=statement_timestamp()+interval '60 seconds'
             WHERE task=$1 AND available_at <= statement_timestamp() RETURNING claim::text"
        ).bind(task.task()).bind(claim).fetch_optional(self.0.pool()).await
    }

    pub async fn can_send(&self, task: Collector, claim: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM commerce_task WHERE task=$1 AND claim=$2::text::uuid
                 AND available_at>statement_timestamp()+interval '20 seconds')",
        )
        .bind(task.task())
        .bind(claim)
        .fetch_one(self.0.pool())
        .await
    }

    pub async fn finish_snapshot(&self, claim: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE commerce_task SET claim=NULL, available_at=statement_timestamp()+interval '5 minutes'
             WHERE task='allocations' AND claim=$1::text::uuid AND available_at>statement_timestamp()"
        ).bind(claim).execute(self.0.pool()).await?;
        Ok(())
    }

    /// One bad row invalidates the whole replacement. A NULL outer row is
    /// the explicit empty snapshot, never a partial read or a missing owner.
    pub async fn snapshot(&self) -> Result<Snapshot, sqlx::Error> {
        let rows = sqlx::query(include_str!("snapshot.sql"))
            .bind(MAX_ALLOCATIONS as i64 + 1)
            .fetch_all(self.0.pool())
            .await?;
        if rows.len() > MAX_ALLOCATIONS {
            return Err(sqlx::Error::Protocol(
                "allocation snapshot exceeds 100000 entries".into(),
            ));
        }
        let as_of = rows
            .first()
            .ok_or(sqlx::Error::RowNotFound)?
            .try_get("as_of")?;
        let mut open = Vec::with_capacity(rows.len());
        for row in rows {
            if row.try_get::<Option<&str>, _>("box_id")?.is_none() {
                continue;
            }
            if row.try_get::<Option<bool>, _>("verified")? != Some(true) {
                return Err(sqlx::Error::Protocol("unverified allocation owner".into()));
            }
            let item = allocation(&row)?;
            if item.start_at_ms > as_of {
                return Err(sqlx::Error::Protocol(
                    "allocation starts after snapshot".into(),
                ));
            }
            open.push(item);
        }
        Ok(Snapshot { as_of, open })
    }

    /// Only verified ZERO and POSITIVE rows can clear a previous negative.
    /// Missing or ERROR rows and failed polls preserve the last known decision.
    pub async fn finish_balances(
        &self,
        claim: &str,
        negative: &[String],
        cleared: &[String],
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE commerce_task SET claim=NULL, available_at=statement_timestamp()+interval '30 seconds',
                generation=generation+1,
                negative_orgs=ARRAY(SELECT unnest(negative_orgs || $2::text[]) EXCEPT SELECT unnest($3::text[]))
             WHERE task='balances' AND claim=$1::text::uuid AND available_at>statement_timestamp()"
        ).bind(claim).bind(negative).bind(cleared).execute(self.0.pool()).await?.rows_affected()==1)
    }

    pub async fn balances(&self, version: i64) -> Result<Option<(i64, Vec<String>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT generation,negative_orgs FROM commerce_task WHERE task='balances' AND generation>$1"
        ).bind(version).fetch_optional(self.0.pool()).await
    }
}
