use crate::{Config, Effect, Error, error::timed_out};
use cp_common::telemetry::client::ClientMetrics;
use redis::{
    Client, Pipeline, Value,
    aio::{ConnectionManager, ConnectionManagerConfig},
};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};
use tokio::{
    sync::{Mutex, RwLock, Semaphore},
    time::{sleep, timeout},
};

struct Lane {
    connection: ConnectionManager,
    permits: Arc<Semaphore>,
}

impl Lane {
    async fn open(client: &Client, config: Config) -> Result<Self, Error> {
        let options = ConnectionManagerConfig::new()
            .set_number_of_retries(config.reconnect_retries)
            .set_connection_timeout(config.connect_timeout)
            .set_response_timeout(config.response_timeout);
        let connection = timeout(
            config.connect_timeout,
            ConnectionManager::new_with_config(client.clone(), options),
        )
        .await
        .map_err(|_| Error::Connect(timed_out()))?
        .map_err(Error::Connect)?;
        Ok(Self {
            connection,
            permits: Arc::new(Semaphore::new(config.pipelines_per_connection as usize)),
        })
    }
}

pub struct Valkey {
    pub(super) metrics: ClientMetrics,
    client: Client,
    pub(super) config: Config,
    active: RwLock<Vec<Lane>>,
    next: AtomicUsize,
    maintenance: Mutex<()>,
}

impl fmt::Debug for Valkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Valkey")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Valkey {
    pub fn with_metrics(mut self, metrics: ClientMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    pub async fn connect(url: &str, config: &Config) -> Result<Self, Error> {
        let config = *config;
        config.validate()?;
        let client = Client::open(url).map_err(|_| Error::InvalidConfig)?;
        let mut lanes = Vec::new();
        for _ in 0..config.connections {
            lanes.push(Lane::open(&client, config).await?);
        }
        Ok(Self {
            metrics: ClientMetrics::default(),
            client,
            config,
            active: RwLock::new(lanes),
            next: AtomicUsize::new(0),
            maintenance: Mutex::new(()),
        })
    }

    pub(super) async fn send(&self, pipe: Pipeline, effect: Effect) -> Result<Vec<Value>, Error> {
        let start = Instant::now();
        let (permit, mut connection) = timeout(self.config.acquire_timeout, async {
            let active = self.active.read().await;
            if active.is_empty() {
                return Err(Error::Closed);
            }
            let index = self.next.fetch_add(1, Ordering::Relaxed) % active.len();
            let lane = &active[index];
            let permit = lane
                .permits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Closed)?;
            Ok((permit, lane.connection.clone()))
        })
        .await
        .map_err(|_| Error::Busy)??;
        let wait_us = start.elapsed().as_micros() as u64;
        let count = pipe.cmd_iter().count();
        let deadline = self.config.response_timeout;
        // Once sent, cancellation by the caller must not return a permit before completion.
        let result = tokio::spawn(async move {
            let _permit = permit;
            timeout(deadline, connection.send_packed_commands(&pipe, 0, count))
                .await
                .unwrap_or_else(|_| Err(timed_out()))
        })
        .await
        .unwrap_or_else(|_| Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into()));
        tracing::debug!(
            pool = "valkey",
            wait_us,
            count,
            ?effect,
            ok = result.is_ok(),
            "pipeline"
        );
        result.map_err(|e| match effect {
            Effect::Read => Error::RetryRead(e),
            Effect::Write => Error::UnknownWrite(e),
        })
    }

    /// Swap each warmed connection before draining the previous generation.
    pub async fn rotate(&self) -> Result<(), Error> {
        let _guard = self.maintenance.lock().await;
        if self.active.read().await.is_empty() {
            return Err(Error::Closed);
        }
        for index in 0..self.config.connections {
            if index > 0 {
                sleep(self.config.rotate_interval).await;
            }
            let ready = Lane::open(&self.client, self.config).await?;
            let old = std::mem::replace(&mut self.active.write().await[index], ready);
            timeout(self.config.drain_timeout, self.drain(old))
                .await
                .map_err(|_| Error::DrainTimeout)??;
        }
        Ok(())
    }

    async fn drain(&self, lane: Lane) -> Result<(), Error> {
        let _all = lane
            .permits
            .acquire_many(self.config.pipelines_per_connection)
            .await
            .map_err(|_| Error::Closed)?;
        Ok(())
    }

    pub async fn close(&self) -> Result<(), Error> {
        let _guard = self.maintenance.lock().await;
        let retired = std::mem::take(&mut *self.active.write().await);
        timeout(self.config.drain_timeout, async {
            for lane in retired {
                self.drain(lane).await?;
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::DrainTimeout)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reject_unbounded_or_zero_limits() {
        let bad = Config {
            pipelines_per_connection: 0,
            ..Config::default()
        };
        let e = Valkey::connect("redis://:secret@127.0.0.1", &bad)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::InvalidConfig));
        assert!(!format!("{e:?}").contains("secret"));
    }
}
