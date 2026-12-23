//! Fixed, single-region lease and cloud handoff simulation. Only scaling_plan
//! is durable here. Lease changes are serialized in memory, never in PostgreSQL.
mod loopback;

use crate::Result;
use cp_database::Database;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const NEXT: &str = "autoscaler-next";
const LEGACY: &str = "autoscaler-legacy";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pod<'a> {
    namespace: &'a str,
    pool: &'static str,
    uid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Grant<'a> {
    pod: Pod<'a>,
    term: Uuid,
}

struct Lease<'a> {
    namespace: &'a str,
    pool: &'static str,
    holder: Option<Grant<'a>>,
}

impl<'a> Lease<'a> {
    fn new(namespace: &'a str, pool: &'static str) -> Self {
        Self {
            namespace,
            pool,
            holder: None,
        }
    }

    fn acquire(&mut self, pod: Pod<'a>) -> Option<Grant<'a>> {
        if self.holder.is_some() || pod.namespace != self.namespace || pod.pool != self.pool {
            return None;
        }
        let grant = Grant {
            pod,
            term: Uuid::new_v4(),
        };
        self.holder = Some(grant.clone());
        Some(grant)
    }

    fn renew(&self, grant: &Grant<'_>) -> bool {
        self.holder.as_ref() == Some(grant)
    }

    fn authorize(&self, grant: &Grant<'_>) -> Result<()> {
        if self.pool != NEXT || !self.renew(grant) {
            return Err("not the current next-pool leader".into());
        }
        Ok(())
    }

    fn prefix(&self) -> String {
        format!("{}:{}:", self.namespace, self.pool)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Order {
    plan_id: String,
    request_id: String,
    region_id: String,
    target_count: u32,
}

trait Cloud {
    /// None indicates an ambiguous outcome. Do not retry the write.
    async fn submit(&self, order: &Order) -> Result<Option<Order>>;
    async fn lookup(&self, request_id: &str) -> Result<Option<Order>>;
}

fn verify(order: &Order, observed: &Order) -> Result<()> {
    if order != observed {
        return Err("cloud receipt disagrees with the saved request".into());
    }
    Ok(())
}

async fn delivered(
    db: &Database,
    lease: &Lease<'_>,
    grant: &Grant<'_>,
    order: &Order,
    revision: i64,
    receipt: &Order,
) -> Result<()> {
    verify(order, receipt)?;
    lease.authorize(grant)?;
    if !order.plan_id.starts_with(&lease.prefix()) {
        return Err("wrong plan scope".into());
    }
    let changed = sqlx::query(
        "UPDATE scaling_plan SET status='delivered', revision=revision+1
         WHERE plan_id=$1 AND request_id=$2 AND region_id=$3 AND target_count=$4
         AND status='pending' AND revision=$5",
    )
    .bind(&order.plan_id)
    .bind(&order.request_id)
    .bind(&order.region_id)
    .bind(i64::from(order.target_count))
    .bind(revision)
    .execute(db.pool())
    .await?;
    if changed.rows_affected() != 1 {
        return Err("stale plan revision".into());
    }
    Ok(())
}

async fn submit(
    db: &Database,
    lease: &Lease<'_>,
    grant: &Grant<'_>,
    cloud: &impl Cloud,
    order: &Order,
) -> Result<bool> {
    lease.authorize(grant)?;
    if !order.plan_id.starts_with(&lease.prefix()) || order.target_count == 0 {
        return Err("invalid regional batch".into());
    }
    // Only the insert winner may POST this batch. A crash before the POST
    // leaves the plan pending until the provider's outcome can be established.
    let inserted = sqlx::query(
        "INSERT INTO scaling_plan(plan_id,request_id,region_id,target_count,status,revision)
         VALUES ($1,$2,$3,$4,'pending',1) ON CONFLICT(plan_id) DO NOTHING",
    )
    .bind(&order.plan_id)
    .bind(&order.request_id)
    .bind(&order.region_id)
    .bind(i64::from(order.target_count))
    .execute(db.pool())
    .await?;
    if inserted.rows_affected() != 1 {
        return Err("existing batch requires reconciliation".into());
    }
    lease.authorize(grant)?;
    let Some(receipt) = cloud.submit(order).await? else {
        return Ok(false);
    };
    delivered(db, lease, grant, order, 1, &receipt).await?;
    Ok(true)
}

/// A new leader discovers pending batches without inheriting the old pod's
/// memory. Missing or mismatched receipts block additional provisioning.
async fn recover(
    db: &Database,
    lease: &Lease<'_>,
    grant: &Grant<'_>,
    cloud: &impl Cloud,
) -> Result<usize> {
    lease.authorize(grant)?;
    let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT plan_id,request_id,region_id,target_count,revision FROM scaling_plan
         WHERE starts_with(plan_id,$1) AND status='pending' ORDER BY plan_id",
    )
    .bind(lease.prefix())
    .fetch_all(db.pool())
    .await?;
    for (plan_id, request_id, region_id, count, revision) in &rows {
        let order = Order {
            plan_id: plan_id.clone(),
            request_id: request_id.clone(),
            region_id: region_id.clone(),
            target_count: u32::try_from(*count)?,
        };
        let receipt = cloud
            .lookup(request_id)
            .await?
            .ok_or("cloud result unknown")?;
        delivered(db, lease, grant, &order, *revision, &receipt).await?;
    }
    Ok(rows.len())
}

pub(super) async fn exercise(db: &Database, env: &str, region: &str, count: u32) -> Result<()> {
    assert_eq!(count, 1);
    let mut next = Lease::new(env, NEXT);
    let mut legacy = Lease::new(env, LEGACY);
    let first = Pod {
        namespace: env,
        pool: NEXT,
        uid: 1,
    };
    let standby = Pod {
        uid: 2,
        ..first.clone()
    };
    let other = legacy
        .acquire(Pod {
            pool: LEGACY,
            ..first.clone()
        })
        .unwrap();
    for drop_reply in [false, true] {
        let cloud = loopback::Local::start(drop_reply).await?;
        let leader = next.acquire(first.clone()).unwrap();
        assert!(next.acquire(standby.clone()).is_none());
        assert!(legacy.renew(&other) && !legacy.renew(&leader) && !next.renew(&other));
        assert_eq!(recover(db, &next, &leader, &cloud).await?, 0);
        let order = Order {
            plan_id: format!("{}{}", next.prefix(), Uuid::new_v4()),
            request_id: Uuid::new_v4().to_string(),
            region_id: region.into(),
            target_count: count,
        };
        assert!(submit(db, &legacy, &other, &cloud, &order).await.is_err());
        assert_eq!(
            submit(db, &next, &leader, &cloud, &order).await?,
            !drop_reply
        );
        next.holder = None;
        let successor = next.acquire(standby.clone()).unwrap();
        // Even a matching late receipt cannot authorize the deposed leader.
        assert!(
            delivered(db, &next, &leader, &order, 1, &order)
                .await
                .is_err()
        );
        assert_eq!(
            recover(db, &next, &successor, &cloud).await?,
            usize::from(drop_reply)
        );
        assert_eq!(recover(db, &next, &successor, &cloud).await?, 0);
        let persisted: (String, String, i64) =
            sqlx::query_as("SELECT request_id,status,revision FROM scaling_plan WHERE plan_id=$1")
                .bind(&order.plan_id)
                .fetch_one(db.pool())
                .await?;
        assert_eq!(persisted, (order.request_id.clone(), "delivered".into(), 2));
        cloud.finish(&order, drop_reply).await?;
        next.holder = None;
        println!(
            "Valkey data verified, PG plan reused across lease transfer, one simulated delivery (lost response: {drop_reply})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_pool_pod_and_term_fence_old_leaders() {
        let mut next = Lease::new("a", NEXT);
        let mut legacy = Lease::new("a", LEGACY);
        let pod = Pod {
            namespace: "a",
            pool: NEXT,
            uid: 1,
        };
        assert!(
            next.acquire(Pod {
                namespace: "b",
                ..pod.clone()
            })
            .is_none()
        );
        assert!(legacy.acquire(pod.clone()).is_none());
        let other = legacy
            .acquire(Pod {
                pool: LEGACY,
                ..pod.clone()
            })
            .unwrap();
        let first = next.acquire(pod.clone()).unwrap();
        assert!(
            next.acquire(Pod {
                uid: 2,
                ..pod.clone()
            })
            .is_none()
        );
        assert!(!next.renew(&other) && !legacy.renew(&first));
        assert!(legacy.authorize(&other).is_err());
        next.holder = None;
        let second = next.acquire(pod).unwrap();
        assert!(next.authorize(&first).is_err());
        assert!(next.authorize(&second).is_ok());
        assert!(legacy.renew(&other));
    }

    #[test]
    fn receipt_must_match_every_saved_parameter() {
        let plan = Order {
            plan_id: "local:autoscaler-next:one".into(),
            request_id: "original".into(),
            region_id: "east".into(),
            target_count: 1,
        };
        assert!(verify(&plan, &plan).is_ok());
        for wrong in [
            Order {
                plan_id: "local:autoscaler-legacy:one".into(),
                ..plan.clone()
            },
            Order {
                request_id: "other".into(),
                ..plan.clone()
            },
            Order {
                region_id: "west".into(),
                ..plan.clone()
            },
            Order {
                target_count: 2,
                ..plan.clone()
            },
        ] {
            assert!(verify(&plan, &wrong).is_err());
        }
    }
}
