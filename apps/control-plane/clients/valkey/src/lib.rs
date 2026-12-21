//! Multiplexed connections to one Envoy endpoint. Services supply scripts and reconcile writes.
use cp_contracts::redis::slot;
use redis::{
    Arg, Client, Cmd, Pipeline, Value,
    aio::{ConnectionManager, ConnectionManagerConfig},
};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, RwLock, Semaphore},
    time::{sleep, timeout},
};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub connections: usize,
    pub pipelines_per_connection: u32,
    pub max_commands: usize,
    pub acquire_timeout: Duration,
    pub connect_timeout: Duration,
    pub response_timeout: Duration,
    pub drain_timeout: Duration,
    pub rotate_interval: Duration,
    pub reconnect_retries: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connections: 1,
            pipelines_per_connection: 8,
            max_commands: 256,
            acquire_timeout: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(2),
            response_timeout: Duration::from_secs(2),
            drain_timeout: Duration::from_secs(10),
            rotate_interval: Duration::from_millis(250),
            reconnect_retries: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Read,
    Write,
}

#[derive(thiserror::Error)]
pub enum Error {
    #[error("invalid Valkey pool settings")]
    InvalidConfig,
    #[error("pipeline has an invalid command, size or effect")]
    InvalidCommand,
    #[error("Lua keys must share a slot")]
    CrossSlot,
    #[error("Valkey pool closed")]
    Closed,
    #[error("Valkey pipeline capacity unavailable before send")]
    Busy,
    #[error("Valkey connection unavailable")]
    Connect(#[source] redis::RedisError),
    #[error("Valkey read interrupted")]
    RetryRead(#[source] redis::RedisError),
    #[error("Valkey write outcome unknown, reconcile before retry")]
    UnknownWrite(#[source] redis::RedisError),
    #[error("Valkey connection drain timed out")]
    DrainTimeout,
}
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

struct Lane {
    connection: ConnectionManager,
    permits: Arc<Semaphore>,
}

fn timed_out() -> redis::RedisError {
    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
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
    client: Client,
    config: Config,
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
    pub async fn connect(url: &str, config: &Config) -> Result<Self, Error> {
        let config = *config;
        if config.connections == 0
            || config.max_commands == 0
            || config.pipelines_per_connection == 0
            || config.pipelines_per_connection as usize > Semaphore::MAX_PERMITS
            || config.acquire_timeout.is_zero()
            || config.connect_timeout.is_zero()
            || config.response_timeout.is_zero()
            || config.drain_timeout.is_zero()
        {
            return Err(Error::InvalidConfig);
        }
        let client = Client::open(url).map_err(|_| Error::InvalidConfig)?;
        let mut lanes = Vec::new();
        for _ in 0..config.connections {
            lanes.push(Lane::open(&client, config).await?);
        }
        Ok(Self {
            client,
            config,
            active: RwLock::new(lanes),
            next: AtomicUsize::new(0),
            maintenance: Mutex::new(()),
        })
    }

    /// Results preserve command order, including each Value::ServerError.
    /// There is no cross-command atomicity. Never resend a partial write as a whole.
    pub async fn pipeline(&self, commands: Vec<Cmd>, effect: Effect) -> Result<Vec<Value>, Error> {
        if commands.is_empty() || commands.len() > self.config.max_commands {
            return Err(Error::InvalidCommand);
        }
        let mut pipe = redis::pipe();
        for command in commands {
            validate_command(&command, effect)?;
            pipe.add_command(command);
        }
        self.send(pipe, effect).await
    }

    /// Use EVAL directly. The proxy can send EVALSHA and SCRIPT LOAD to different nodes.
    pub async fn eval(&self, script: &str, keys: &[&str], args: &[&str]) -> Result<Value, Error> {
        validate_keys(keys)?;
        let mut pipe = redis::pipe();
        pipe.cmd("EVAL")
            .arg(script)
            .arg(keys.len())
            .arg(keys)
            .arg(args);
        let mut values = self.send(pipe, Effect::Write).await?;
        // A Lua runtime error can occur after a partial mutation.
        values
            .pop()
            .ok_or_else(|| Error::UnknownWrite(timed_out()))?
            .extract_error()
            .map_err(Error::UnknownWrite)
    }

    async fn send(&self, pipe: Pipeline, effect: Effect) -> Result<Vec<Value>, Error> {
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

fn validate_keys(keys: &[&str]) -> Result<(), Error> {
    let Some(first) = keys.first() else {
        return Err(Error::InvalidCommand);
    };
    let expected = slot(first);
    if keys.iter().any(|key| slot(key) != expected) {
        return Err(Error::CrossSlot);
    }
    Ok(())
}

fn validate_command(command: &Cmd, effect: Effect) -> Result<(), Error> {
    let Some(Arg::Simple(name)) = command.args_iter().next() else {
        return Err(Error::InvalidCommand);
    };
    let name = std::str::from_utf8(name)
        .map_err(|_| Error::InvalidCommand)?
        .to_ascii_uppercase();
    match name.as_str() {
        "PING" | "GET" | "HGET" | "HMGET" | "HGETALL" | "HLEN" | "HEXISTS" | "SMEMBERS"
        | "SCARD" | "SISMEMBER" | "ZRANGE" | "ZRANGEBYSCORE" | "ZSCORE" | "ZCARD" | "PTTL"
        | "TTL" | "EXISTS" | "TYPE" => Ok(()),
        "SET" | "HSET" | "HDEL" | "HINCRBY" | "DEL" | "SADD" | "SREM" | "ZADD" | "ZREM"
        | "PEXPIRE" | "EXPIRE" | "INCR" | "INCRBY"
            if effect == Effect::Write =>
        {
            Ok(())
        }
        _ => Err(Error::InvalidCommand),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_retry_semantics_are_checked_before_io() {
        validate_keys(&["bl:v1:dev:runner:{r1}:reg", "bl:v1:dev:runner:{r1}:ledger"]).unwrap();
        assert!(matches!(
            validate_keys(&["{r1}:hold", "{o:01}:op"]),
            Err(Error::CrossSlot)
        ));
        assert!(matches!(validate_keys(&[]), Err(Error::InvalidCommand)));
        assert!(validate_command(&redis::cmd("set"), Effect::Read).is_err());
        assert!(validate_command(&redis::cmd("EVAL"), Effect::Write).is_err());
        assert!(validate_command(&redis::cmd("hmget"), Effect::Read).is_ok());
    }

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
