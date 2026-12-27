use super::candidates::Candidate;
use crate::{
    ResultOf, UNAVAILABLE,
    store::runner::{HostVersion, RunnerStore},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(super) type Hosts = HashMap<String, Arc<Candidate>>;
type Refresh = oneshot::Sender<ResultOf<()>>;
const REFRESH_BATCH: usize = 128;
const PROBE_BATCH: usize = 64;

#[cfg(test)]
mod tests;

pub(super) struct Replica {
    pub hosts: watch::Receiver<Arc<Hosts>>,
    refresh: mpsc::Sender<Refresh>,
}

impl Replica {
    pub fn new(store: RunnerStore, tasks: &TaskTracker, stop: CancellationToken) -> Self {
        let (tx, hosts) = watch::channel(Arc::new(Hosts::new()));
        let (refresh, mut rx) = mpsc::channel::<Refresh>(REFRESH_BATCH);
        tasks.spawn(async move {
            let mut progress = Progress::default();
            store.catalog.refresh(&store.cache).await;
            let period = Duration::from_secs(10);
            let offset = Duration::from_millis(uuid::Uuid::new_v4().as_u64_pair().0 % 10_000);
            let mut policy = tokio::time::interval_at(tokio::time::Instant::now() + offset, period);
            policy.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut requests = Vec::with_capacity(REFRESH_BATCH);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = policy.tick() => {
                        store.catalog.refresh(&store.cache).await;
                        continue;
                    }
                    n = rx.recv_many(&mut requests, REFRESH_BATCH) => if n == 0 { break },
                    _ = interval.tick() => {}
                }
                let result = progress.advance(&store, &tx, requests.is_empty()).await;
                if result.is_err() {
                    progress = Progress::default();
                    if !tx.borrow().is_empty() {
                        tx.send_replace(Arc::new(Hosts::new()));
                    }
                }
                for reply in requests.drain(..) {
                    let _ = reply.send(result);
                }
            }
        });
        Self { hosts, refresh }
    }

    pub async fn refresh(&self) -> ResultOf<()> {
        let (tx, rx) = oneshot::channel();
        // The operation deadline bounds this wait. A full batch is internal
        // backpressure, not evidence that a reservation outcome is unknown.
        self.refresh.send(tx).await.map_err(|_| UNAVAILABLE)?;
        rx.await.map_err(|_| UNAVAILABLE)?
    }
}

#[derive(Default)]
struct Progress {
    cursor: Option<u64>,
    versions: HashMap<String, HostVersion>,
    probes: VecDeque<String>,
}

impl Progress {
    /// Read the directory only when building a replica. Bound each catch-up
    /// by its starting watermark so concurrent writes cannot extend it.
    async fn advance(
        &mut self,
        store: &RunnerStore,
        tx: &watch::Sender<Arc<Hosts>>,
        periodic: bool,
    ) -> ResultOf<()> {
        let mut changed = HashSet::new();
        let mut from = match self.cursor {
            Some(cursor) => cursor,
            None => {
                let before = store.watermark().await?;
                changed.extend(store.directory().await?);
                before
            }
        };
        let through = store.watermark().await?;
        if through < from {
            return Err(UNAVAILABLE);
        }
        while from < through {
            let rows = store.changes(from, through).await?;
            from = rows.last().ok_or(UNAVAILABLE)?.0;
            changed.extend(rows.into_iter().map(|(_, id)| id));
        }
        if periodic {
            self.check_versions(store, &mut changed).await?;
        }
        if !changed.is_empty() {
            self.replace(store, tx, changed.into_iter().collect())
                .await?;
        }
        self.cursor = Some(through);
        Ok(())
    }

    /// Runner writes heartbeats directly. Include registrations that have
    /// not produced their first usable sample, even if no candidate exists.
    async fn check_versions(
        &mut self,
        store: &RunnerStore,
        changed: &mut HashSet<String>,
    ) -> ResultOf<()> {
        let count = self.probes.len().min(PROBE_BATCH);
        let ids: Vec<_> = self
            .probes
            .iter()
            .take(count)
            .filter(|id| !changed.contains(*id))
            .cloned()
            .collect();
        self.probes.rotate_left(count);
        if !ids.is_empty() {
            let versions = store.versions(&ids).await?;
            for (id, version) in ids.into_iter().zip(versions) {
                if self.versions.get(&id) != Some(&version) {
                    changed.insert(id);
                }
            }
        }
        Ok(())
    }

    async fn replace(
        &mut self,
        store: &RunnerStore,
        tx: &watch::Sender<Arc<Hosts>>,
        ids: Vec<String>,
    ) -> ResultOf<()> {
        let snapshots = store.snapshots(&ids).await?;
        let mut updates = HashMap::with_capacity(ids.len());
        for id in ids {
            if !self.versions.contains_key(&id) {
                self.probes.push_back(id.clone());
            }
            self.versions.insert(id.clone(), HostVersion::default());
            updates.insert(id, None);
        }
        for mut snapshot in snapshots {
            store.reconcile_sample(&mut snapshot).await?;
            let id = snapshot.host.id.clone();
            // Redis retains the checks across API restarts. A full local
            // channel can wait for the next refresh of this host.
            if snapshot.ledger.contains_key("pending_exits") {
                let _ = store.exits.try_send(id.clone());
            }
            self.versions.insert(id.clone(), snapshot.version());
            let candidate = Candidate::sample(snapshot, store.overcommit).map(Arc::new);
            updates.insert(id, candidate);
        }
        // A refresh replies through its oneshot. Publishing an identical
        // view would let idle waiters wake one another indefinitely.
        tx.send_if_modified(|hosts| {
            let mut changed = false;
            for (id, candidate) in updates {
                if hosts.get(&id) != candidate.as_ref() {
                    changed = true;
                    if let Some(candidate) = candidate {
                        Arc::make_mut(hosts).insert(id, candidate);
                    } else {
                        Arc::make_mut(hosts).remove(&id);
                    }
                }
            }
            changed
        });
        Ok(())
    }
}
