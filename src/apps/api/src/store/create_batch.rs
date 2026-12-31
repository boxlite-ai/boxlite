//! Coalesce only writes already waiting when the flush task first runs.
//! Each caller still owns its transition, retry decision and recovery record.
use super::{Cache, ResultOf, UNKNOWN};
use redis::{FromRedisValue, Value};
use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::oneshot;

const LIMIT: usize = 32;
const MAX_BYTES: usize = 32 * 1024;

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum Group {
    Runner(String),
    Admission(&'static str),
    Dispatch(&'static str),
}

macro_rules! operation {
    () => {
        concat!(
            include_str!("../backend/core.lua"),
            "\n",
            include_str!("quota/evidence.lua"),
            "\n",
            include_str!("operation.lua")
        )
    };
}
macro_rules! reservation {
    ($tail:expr) => {
        concat!(
            include_str!("../backend/core.lua"),
            "\n",
            include_str!("sample.lua"),
            "\n",
            include_str!("score.lua"),
            "\n",
            include_str!("route.lua"),
            "\n",
            "local checked\nlocal function apply(KEYS, ARGV)\n",
            include_str!("bind.lua"),
            "\nend\n",
            $tail
        )
    };
}

#[derive(Copy, Clone)]
enum Script {
    Operation,
    Reservation,
}

impl Script {
    fn source(&self) -> &'static str {
        match self {
            Self::Operation => operation!(),
            Self::Reservation => reservation!("return apply(KEYS,ARGV)"),
        }
    }

    fn batch(&self) -> &'static str {
        match self {
            Self::Operation => concat!(
                "local nk,na=9,16\nlocal function apply(KEYS,ARGV)\n",
                operation!(),
                "\nend\n",
                include_str!("create_batch.lua")
            ),
            Self::Reservation => reservation!(concat!(
                "local nk,na=5,27\n",
                include_str!("create_batch.lua")
            )),
        }
    }
}

struct Row {
    keys: Vec<String>,
    args: Vec<String>,
    reply: oneshot::Sender<Value>,
}

#[derive(Default)]
struct Ready {
    rows: Vec<Row>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Batches {
    pending: Mutex<HashMap<Group, Ready>>,
    active: AtomicUsize,
}

struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Cache {
    pub(super) async fn reserve<T: FromRedisValue>(
        &self,
        runner: Option<&str>,
        keys: [String; 5],
        args: [&str; 27],
    ) -> ResultOf<T> {
        self.submit(
            Script::Reservation,
            runner.map(|id| Group::Runner(id.to_owned())),
            keys.into(),
            &args,
        )
        .await
    }

    pub(super) async fn transition<T: FromRedisValue>(
        &self,
        group: Option<Group>,
        keys: [String; 9],
        args: [&str; 16],
    ) -> ResultOf<T> {
        self.submit(Script::Operation, group, keys.into(), &args)
            .await
    }

    async fn submit<T: FromRedisValue>(
        &self,
        script: Script,
        group: Option<Group>,
        keys: Vec<String>,
        args: &[&str],
    ) -> ResultOf<T> {
        let Some(group) = group else {
            return self.eval(script.source(), &keys, args).await;
        };
        // A solitary caller stays on the direct path. This counter is a
        // scheduling hint only, never a grant or a load limit.
        let idle = self.batches.active.fetch_add(1, Ordering::Relaxed) == 0;
        let _active = Active(&self.batches.active);
        let bytes = keys.iter().map(String::len).sum::<usize>()
            + args.iter().map(|a| a.len()).sum::<usize>();
        if idle || bytes > MAX_BYTES {
            return self.eval(script.source(), &keys, args).await;
        }
        let (reply, rx) = oneshot::channel();
        let row = Row {
            keys,
            args: args.iter().map(|s| s.to_string()).collect(),
            reply,
        };
        let (first, sealed) = self.batches.enqueue(&group, row, bytes);
        if let Some(sealed) = sealed {
            let cache = self.clone();
            tokio::spawn(async move {
                cache.flush(script, sealed.rows).await;
            });
        }
        if first {
            let cache = self.clone();
            tokio::spawn(async move {
                // Let runnable peers submit before draining. No timer or
                // dependency on the next arrival, even under cancellation.
                tokio::task::yield_now().await;
                let batch = cache
                    .batches
                    .pending
                    .lock()
                    .unwrap()
                    .remove(&group)
                    .unwrap();
                cache.flush(script, batch.rows).await;
            });
        }
        T::from_owned_redis_value(rx.await.map_err(|_| UNKNOWN)?).map_err(|_| UNKNOWN)
    }

    async fn flush(&self, script: Script, mut rows: Vec<Row>) {
        rows.retain(|r| !r.reply.is_closed());
        if rows.is_empty() {
            return;
        }
        let keys: Vec<_> = rows
            .iter()
            .flat_map(|row| row.keys.iter().map(String::as_str))
            .collect();
        let args: Vec<_> = rows
            .iter()
            .flat_map(|row| row.args.iter().map(String::as_str))
            .collect();
        let source = if rows.len() == 1 {
            script.source()
        } else {
            script.batch()
        };
        tracing::debug!(items = rows.len(), keys = keys.len(), "create write batch");
        let result = self.db.eval(source, &keys, &args).await;
        let replies = match result {
            Ok(value) if rows.len() == 1 => vec![value],
            Ok(Value::Array(items)) if items.len() == rows.len() => items,
            _ => {
                // Dropped senders report UNKNOWN. Never replay an uncertain batch.
                tracing::warn!(items = rows.len(), "create write outcome unknown");
                return;
            }
        };
        for (row, value) in rows.into_iter().zip(replies) {
            if value != Value::Nil {
                let _ = row.reply.send(value);
            }
        }
    }
}

impl Batches {
    fn enqueue(&self, group: &Group, row: Row, bytes: usize) -> (bool, Option<Ready>) {
        let mut pending = self.pending.lock().unwrap();
        let batch = pending.entry(group.clone()).or_default();
        let first = batch.rows.is_empty();
        let sealed = (batch.rows.len() >= LIMIT || batch.bytes + bytes > MAX_BYTES)
            .then(|| std::mem::take(batch));
        batch.bytes += bytes;
        batch.rows.push(row);
        (first, sealed)
    }
}

#[cfg(test)]
mod tests;
