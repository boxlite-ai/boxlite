//! API-owned tasks. SQL claims expire independently of the originating Pod.
mod delivery;
#[cfg(test)]
mod tests;

use crate::store::usage::{Collector, ROLLOVER_BATCH, UsageStore};
use cp_commerce::{Balance, BillingState, Commerce};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const HTTP_BUDGET: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_secs(5);
pub(crate) type Balances = watch::Receiver<Option<Arc<HashSet<String>>>>;

#[derive(Clone)]
pub(crate) struct Worker {
    usage: UsageStore,
    client: Commerce,
}

impl Worker {
    pub fn start(
        usage: UsageStore,
        client: Commerce,
        background: &tokio::runtime::Handle,
        tasks: &TaskTracker,
        stop: CancellationToken,
    ) -> Balances {
        let worker = Self { usage, client };
        let (published, view) = watch::channel(None);
        tasks.spawn_on(
            stop.run_until_cancelled_owned(async move {
                tokio::join!(
                    repeat(Duration::from_secs(1), || async {
                        Ok(worker.usage.rollover().await? == ROLLOVER_BATCH)
                    }),
                    repeat(Duration::from_millis(500), || worker.deliver()),
                    repeat(POLL, || worker.snapshot()),
                    repeat(POLL, || worker.collect()),
                    worker.follow_balances(published)
                );
            }),
            background,
        );
        view
    }

    async fn follow_balances(&self, published: watch::Sender<Option<Arc<HashSet<String>>>>) {
        let mut generation = -1;
        loop {
            match self.usage.balances(generation).await {
                Ok(Some((version, ids))) => {
                    generation = version;
                    published.send_replace(Some(Arc::new(ids.into_iter().collect())));
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error=%e, "shared balances unavailable"),
            }
            sleep(POLL).await;
        }
    }

    async fn snapshot(&self) -> Result<bool, sqlx::Error> {
        let role = Collector::Allocations;
        let Some(claim) = self.usage.acquire(role).await? else {
            return Ok(false);
        };
        match self.usage.snapshot().await {
            Ok(snapshot) => {
                if self.usage.can_send(role, &claim).await?
                    && !matches!(
                        timeout(
                            HTTP_BUDGET,
                            self.client.publish_snapshot(snapshot.as_of, &snapshot.open)
                        )
                        .await,
                        Ok(Ok(()))
                    )
                {
                    tracing::warn!(
                        "allocation snapshot unconfirmed, next run will read a new cutoff"
                    );
                }
            }
            Err(e) => tracing::warn!(error=%e, "incomplete allocation snapshot withheld"),
        }
        self.usage.finish_snapshot(&claim).await?;
        Ok(false)
    }

    async fn collect(&self) -> Result<bool, sqlx::Error> {
        let role = Collector::Balances;
        let Some(claim) = self.usage.acquire(role).await? else {
            return Ok(false);
        };
        if !self.usage.can_send(role, &claim).await? {
            return Ok(false);
        }
        let changes = timeout(HTTP_BUDGET, self.client.billing_states())
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(decisions);
        let (blocked, cleared) = changes.unwrap_or_else(|| {
            tracing::warn!("balance poll unverified, preserving prior negative balances");
            (Vec::new(), Vec::new())
        });
        self.usage
            .finish_balances(&claim, &blocked, &cleared)
            .await?;
        let (pending, oldest_seconds) = self.usage.backlog().await?;
        tracing::info!(pending, oldest_seconds, "usage delivery backlog");
        Ok(false)
    }
}

fn decisions(rows: Vec<BillingState>) -> Option<(Vec<String>, Vec<String>)> {
    let mut seen = HashSet::new();
    let mut negative = Vec::new();
    let mut clear = Vec::new();
    for row in rows {
        let org = uuid::Uuid::parse_str(&row.organization_id)
            .ok()?
            .to_string();
        if !seen.insert(org.clone()) {
            return None;
        }
        match row.billing_state {
            Balance::Negative => negative.push(org),
            Balance::Zero | Balance::Positive => clear.push(org),
            Balance::Error => {}
        }
    }
    Some((negative, clear))
}

/// Drain a full batch immediately. Idle or failed jobs wait independently.
async fn repeat<F: Future<Output = Result<bool, sqlx::Error>>>(
    idle: Duration,
    mut step: impl FnMut() -> F,
) {
    loop {
        match step().await {
            Ok(true) => tokio::task::yield_now().await,
            Ok(false) => sleep(idle).await,
            Err(e) => {
                tracing::warn!(error=%e, "Commerce database work deferred");
                sleep(idle).await;
            }
        }
    }
}
