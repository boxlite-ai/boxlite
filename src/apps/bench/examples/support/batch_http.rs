//! Match completed HTTP batches against the independent loopback receiver.
#[path = "batch.rs"]
mod batch;
pub use batch::{BATCH, Result};
use batch::{Schedule, Shared, Workload};
use bytes::Bytes;
use cp_common::{
    error::{Error, Kind},
    telemetry::Stats as ExportStats,
};
use cp_http::Config;
use std::{sync::Arc, time::Instant};
use tokio::task::JoinSet;

#[derive(Default)]
pub struct BatchResult {
    pub ok: usize,
    pub rejected: usize,
    pub failed: usize,
}

impl BatchResult {
    pub fn record(&mut self, count: usize, result: std::result::Result<(), Error>) {
        match result {
            Ok(()) => self.ok += count,
            Err(error) if error.kind() == Kind::Rejected => self.rejected += count,
            Err(_) => self.failed += count,
        }
    }
}

pub trait Probe: Send + Sync + Sized + 'static {
    fn response(path: &str, query: &str, body: &[u8]) -> Option<(usize, Bytes)>;
    fn send(
        &self,
        index: usize,
    ) -> impl Future<Output = std::result::Result<BatchResult, Error>> + Send;
    async fn close(&self) -> std::result::Result<(), Error>;
}

impl<T: Probe> Workload for Arc<T> {
    fn response(
        path: &str,
        query: &str,
        bytes: &[u8],
        stats: &Shared,
        _: Schedule,
    ) -> Option<Bytes> {
        let (count, response) = T::response(path, query, bytes)?;
        stats.lock().unwrap().wire_items += count;
        Some(response)
    }
    fn submit(&self, index: usize, plan: Schedule, stats: &Shared, tasks: &mut JoinSet<()>) {
        let due = plan.due(index);
        let end = plan.end;
        let client = self.clone();
        let stats = stats.clone();
        tasks.spawn(async move {
            let batch = client.send(index).await.unwrap_or_else(|err| {
                let mut b = BatchResult::default();
                b.record(BATCH, Err(err));
                b
            });
            let at = Instant::now();
            let mut s = stats.lock().unwrap();
            s.complete(batch.ok, at, due, end);
            s.failed += batch.failed;
            s.rejected += batch.rejected;
            if at <= end {
                s.window_failed += batch.failed;
                s.window_rejected += batch.rejected;
            }
        });
    }

    async fn close(self) -> (bool, ExportStats) {
        (T::close(&self).await.is_ok(), ExportStats::default())
    }
}

pub async fn run<T: Probe>(
    mode: &str,
    args: impl Iterator<Item = String>,
    connect: impl FnOnce(&str, Config) -> Result<T>,
) -> Result {
    batch::run(mode, args, |endpoint, limit| {
        let config = Config {
            max_in_flight: limit,
            ..Default::default()
        };
        connect(endpoint, config).map(Arc::new)
    })
    .await
}
