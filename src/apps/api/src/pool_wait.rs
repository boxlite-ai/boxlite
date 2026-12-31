//! Aggregate existing client timings without emitting a log for every operation.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, filter::Targets, layer::Context};

const PG: &str = "cp_database::transaction";
const CACHE: &str = "cp_valkey::pool";

#[derive(Clone, Default)]
pub(super) struct Waits {
    pg: Arc<Counters>,
    cache: Arc<Counters>,
}

#[derive(Default)]
struct Counters {
    samples: AtomicU64,
    total_us: AtomicU64,
    over_1ms: AtomicU64,
}

impl Waits {
    pub(super) fn layer(self) -> impl Layer<tracing_subscriber::Registry> {
        self.with_filter(
            Targets::new()
                .with_target(PG, tracing::Level::DEBUG)
                .with_target(CACHE, tracing::Level::DEBUG),
        )
    }

    pub(super) async fn report(self) {
        let mut last = [0, 0];
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            for (i, (pool, counters)) in [("postgres", &self.pg), ("valkey", &self.cache)]
                .iter()
                .enumerate()
            {
                let samples = counters.samples.load(Relaxed);
                if samples != last[i] {
                    last[i] = samples;
                    tracing::info!(
                        pool,
                        samples,
                        total_us = counters.total_us.load(Relaxed),
                        over_1ms = counters.over_1ms.load(Relaxed),
                        "API cumulative pool waits"
                    );
                }
            }
        }
    }
}

impl<S: Subscriber> Layer<S> for Waits {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = match event.metadata().target() {
            PG => Timing(&self.pg),
            CACHE => Timing(&self.cache),
            _ => return,
        };
        event.record(&mut visitor);
    }
}

struct Timing<'a>(&'a Counters);

impl Visit for Timing<'_> {
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "wait_us" {
            self.0.total_us.fetch_add(value, Relaxed);
            if value > 1000 {
                self.0.over_1ms.fetch_add(1, Relaxed);
            }
            self.0.samples.fetch_add(1, Relaxed);
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn only_count_timed_acquisitions_from_the_two_clients() {
        let waits = Waits::default();
        let subscriber = tracing_subscriber::registry().with(waits.clone().layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "cp_database::transaction", wait_us=1001u64, idle=88u64);
            tracing::debug!(target: "cp_valkey::pool", wait_us=1000u64, count=7u64);
            tracing::debug!(target: "cp_valkey::pool", count=8u64);
            tracing::debug!(target: "other", wait_us=9999u64);
        });
        assert_eq!(waits.pg.samples.load(Relaxed), 1);
        assert_eq!(waits.pg.total_us.load(Relaxed), 1001);
        assert_eq!(waits.pg.over_1ms.load(Relaxed), 1);
        assert_eq!(waits.cache.samples.load(Relaxed), 1);
        assert_eq!(waits.cache.total_us.load(Relaxed), 1000);
        assert_eq!(waits.cache.over_1ms.load(Relaxed), 0);
    }
}
