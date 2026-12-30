mod registration;
pub(crate) use registration::ControlCheck;
#[cfg(test)]
mod tests;

use super::{Cache, operation::Target};
use crate::{Overcommit, ResultOf, UNAVAILABLE, middleware::ScheduleStep::BindRunner};
use cp_contracts::{
    dispatch::{CapacityPosition, ControlState},
    redis::{Fields, Key},
    types::MAX_LUA,
};
use std::net::SocketAddr;
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Debug, Clone)]
pub(crate) struct Host {
    pub id: String,
    pub addr: SocketAddr,
    pub process: String,
    pub position: CapacityPosition,
    pub control: ControlState,
}

const REGISTRATION: &[&str] = &[
    "runner_id",
    "region_id",
    "runner_process_id",
    "stream_epoch",
    "rpc_addr",
    "control_rev",
    "draining",
    "retiring",
    "route_until_ms",
];
const LEDGER: &[&str] = &[
    "runner_id",
    "region_id",
    "runner_process_id",
    "stream_epoch",
    "ledger_epoch",
    "applied_through",
];

#[derive(Clone)]
pub(crate) struct Lease {
    pub host: Host,
    until: u64,
}

impl Lease {
    pub fn covers(&self, runner: &str, accept_until: u64) -> bool {
        let now = crate::now();
        self.host.id == runner
            && !self.host.control.retiring
            && uuid::Uuid::parse_str(&self.host.process)
                .is_ok_and(|v| !v.is_nil() && v.to_string() == self.host.process)
            && (1..=MAX_LUA).contains(&self.host.position.stream_epoch)
            && self.until > now
            && self.until >= accept_until
            && self.until <= now + 60_000
    }
}

pub(crate) struct Snapshot {
    pub host: Host,
    pub registration: Fields,
    pub sample: Fields,
    pub ledger: Fields,
}

/// Heartbeat sequence numbers are local to one process.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct HostVersion {
    process: Option<String>,
    heartbeat: Option<String>,
    revision: Option<String>,
}

impl Snapshot {
    pub fn version(&self) -> HostVersion {
        HostVersion {
            process: self.sample.get("runner_process_id").cloned(),
            heartbeat: self.sample.get("heartbeat_seq").cloned(),
            revision: self.ledger.get("revision").cloned(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RunnerStore {
    pub private_port: Option<u16>,
    pub exits: tokio::sync::mpsc::Sender<String>,
    pub cache: Cache,
    pub catalog: super::catalog::Catalog,
    pub overcommit: Overcommit,
    pub minimum_score: u8,
}

impl RunnerStore {
    fn accepts(&self, addr: SocketAddr) -> bool {
        match self.private_port {
            Some(port) => {
                matches!(addr, SocketAddr::V4(v4) if v4.ip().is_private() && v4.port() == port)
            }
            None => addr.ip().is_loopback() && addr.port() != 0,
        }
    }

    pub async fn directory(&self) -> ResultOf<Vec<String>> {
        self.cache
            .read(redis::cmd("SMEMBERS").arg(self.cache.key(Key::Directory(&self.cache.region))?))
            .await
    }

    pub async fn host(&self, id: &str) -> ResultOf<Host> {
        self.lease(id).await.map(|v| v.host)
    }

    /// bind.lua matched the target's process, epochs and control revision
    /// against a live, non-draining registration in the same slot as the hold.
    pub fn bound_lease(
        &self,
        t: &Target,
        through: u64,
        address: &str,
        until: u64,
    ) -> Option<Lease> {
        let addr = address.parse().ok()?;
        if !self.accepts(addr)
            || t.ledger != self.cache.epoch
            || !(1..=MAX_LUA).contains(&t.control_rev)
        {
            return None;
        }
        Some(Lease {
            until,
            host: Host {
                id: t.runner.clone(),
                process: t.process.clone(),
                addr,
                control: ControlState {
                    control_version: t.control_rev,
                    draining: false,
                    retiring: false,
                },
                position: CapacityPosition {
                    stream_epoch: t.stream,
                    ledger_epoch: t.ledger,
                    acked_seq: through,
                },
            },
        })
    }

    pub async fn lease(&self, id: &str) -> ResultOf<Lease> {
        let snapshot = self
            .snapshots(&[id.to_owned()])
            .await?
            .pop()
            .ok_or(UNAVAILABLE)?;
        let deadline = snapshot
            .registration
            .get("route_until_ms")
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or(UNAVAILABLE)?;
        let now = crate::now();
        (deadline > now && deadline <= now + 60_000)
            .then_some(Lease {
                host: snapshot.host,
                until: deadline,
            })
            .ok_or(UNAVAILABLE)
    }

    pub fn projections(&self, id: &str) -> ResultOf<[redis::Cmd; 2]> {
        Ok([
            super::projection(self.cache.key(Key::Registration(id))?, REGISTRATION),
            super::projection(self.cache.key(Key::Ledger(id))?, LEDGER),
        ])
    }

    pub fn projected_lease(
        &self,
        id: &str,
        replies: &mut impl Iterator<Item = redis::Value>,
    ) -> Option<Lease> {
        let reg = super::fields(replies.next()?, REGISTRATION)?;
        let ledger = super::fields(replies.next()?, LEDGER)?;
        Some(Lease {
            host: self.parse_host(id, &reg, &ledger)?,
            until: reg.get("route_until_ms")?.parse().ok()?,
        })
    }

    pub async fn versions(&self, ids: &[String]) -> ResultOf<Vec<HostVersion>> {
        let mut cmds = Vec::with_capacity(ids.len() * 3);
        for id in ids {
            let hb = self.cache.key(Key::Snapshot(id))?;
            cmds.push(redis::cmd("HGET").arg(&hb).arg("runner_process_id").clone());
            cmds.push(redis::cmd("HGET").arg(&hb).arg("heartbeat_seq").clone());
            cmds.push(
                redis::cmd("HGET")
                    .arg(self.cache.key(Key::Ledger(id))?)
                    .arg("revision")
                    .clone(),
            );
        }
        let mut fields = self.cache.batch::<Option<String>>(cmds).await?.into_iter();
        ids.iter()
            .map(|_| {
                Ok(HostVersion {
                    process: fields.next().ok_or(UNAVAILABLE)?,
                    heartbeat: fields.next().ok_or(UNAVAILABLE)?,
                    revision: fields.next().ok_or(UNAVAILABLE)?,
                })
            })
            .collect()
    }

    /// Sample progress is independent of the journal acknowledgement. If the
    /// sample leads the prefix, the next capacity update retries this cut.
    pub async fn reconcile_sample(&self, snapshot: &mut Snapshot) -> ResultOf<()> {
        let sample = &snapshot.sample;
        let Some(seq) = sample.get("snapshot_seq") else {
            return Ok(());
        };
        if Some(seq) == snapshot.ledger.get("applied_snapshot_seq") {
            return Ok(());
        }
        let host = &snapshot.host;
        let id = &host.id;
        let updated: Option<Fields> = self
            .cache
            .eval(
                concat!(
                    include_str!("../backend/core.lua"),
                    "\n",
                    include_str!("sample.lua"),
                    "\nif adopt(KEYS[1],KEYS[2],KEYS[3],KEYS[4],unpack(ARGV)) then
                        return redis.call('hgetall',KEYS[3])
                    end return false"
                ),
                &[
                    self.cache.key(Key::Registration(id))?,
                    self.cache.key(Key::Snapshot(id))?,
                    self.cache.key(Key::Ledger(id))?,
                    self.cache.key(Key::Uncovered(id))?,
                ],
                &[
                    id,
                    &host.process,
                    &host.position.ledger_epoch.to_string(),
                    &host.position.stream_epoch.to_string(),
                    &self.cache.region,
                    seq,
                    &crate::now().to_string(),
                    &self
                        .catalog
                        .version(crate::Action::Start)
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                ],
            )
            .await?;
        if let Some(ledger) = updated {
            snapshot.registration.insert(
                "physical_disk_bytes".into(),
                sample
                    .get("physical_disk_bytes")
                    .ok_or(UNAVAILABLE)?
                    .clone(),
            );
            snapshot.host.position.acked_seq = ledger
                .get("applied_through")
                .and_then(|s| s.parse().ok())
                .ok_or(UNAVAILABLE)?;
            snapshot.ledger = ledger;
        }
        Ok(())
    }

    /// An administrative read must never refresh a route or adopt a heartbeat.
    pub async fn inspect(&self, id: &str) -> ResultOf<Snapshot> {
        let mut cmds = Vec::new();
        for key in [Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)] {
            cmds.push(redis::cmd("HGETALL").arg(self.cache.key(key)?).clone());
        }
        let [registration, sample, ledger] = self
            .cache
            .batch::<Fields>(cmds)
            .await?
            .try_into()
            .map_err(|_| UNAVAILABLE)?;
        let host = self
            .parse_host(id, &registration, &ledger)
            .ok_or(UNAVAILABLE)?;
        Ok(Snapshot {
            host,
            registration,
            sample,
            ledger,
        })
    }

    pub async fn snapshots(&self, ids: &[String]) -> ResultOf<Vec<Snapshot>> {
        let mut hosts = Vec::new();
        for batch in ids.chunks(64) {
            let mut cmds = Vec::with_capacity(batch.len() * 3);
            for id in batch {
                for key in [Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)] {
                    cmds.push(redis::cmd("HGETALL").arg(self.cache.key(key)?).clone());
                }
            }
            let mut fields = BindRunner
                .child("api.read_host")
                .finish(self.cache.batch::<Fields>(cmds).await)?
                .into_iter();
            for id in batch {
                let mut registration = fields.next().ok_or(UNAVAILABLE)?;
                let sample = fields.next().ok_or(UNAVAILABLE)?;
                let ledger = fields.next().ok_or(UNAVAILABLE)?;
                if let Some(host) = self.parse_host(id, &registration, &ledger) {
                    // Keep the version even before the first usable heartbeat.
                    // The replica can then probe only for changes.
                    self.renew_route(&host, &mut registration, &sample).await?;
                    hosts.push(Snapshot {
                        host,
                        registration,
                        sample,
                        ledger,
                    });
                }
            }
        }
        Ok(hosts)
    }

    async fn renew_route(&self, host: &Host, reg: &mut Fields, sample: &Fields) -> ResultOf<()> {
        let Some(seq) = sample.get("heartbeat_seq") else {
            return Ok(());
        };
        if sample.get("runner_process_id") != Some(&host.process)
            || reg.get("last_heartbeat") == Some(seq)
        {
            return Ok(());
        }
        let now = crate::now();
        let id = &host.id;
        let renew = BindRunner.child("api.renew_route");
        let expiry: u64 = renew.finish(self.cache.eval(
            concat!(include_str!("route.lua"), "\n",
                    "if redis.call('hget',KEYS[2],'heartbeat_seq') ~= ARGV[6] then return 0 end\n",
                    "return route(KEYS[1],KEYS[2],ARGV[1],ARGV[2],ARGV[3],ARGV[4],ARGV[7],tonumber(ARGV[5]))"),
            &[self.cache.key(Key::Registration(id))?,self.cache.key(Key::Snapshot(id))?],
            &[&host.process,&host.position.stream_epoch.to_string(),id,&self.cache.region,&now.to_string(),seq,&host.position.ledger_epoch.to_string()],
        ).await)?;
        if expiry > 0 {
            reg.insert("route_until_ms".into(), expiry.to_string());
            reg.insert("last_heartbeat".into(), seq.clone());
        }
        Ok(())
    }

    fn parse_host(&self, id: &str, reg: &Fields, ledger: &Fields) -> Option<Host> {
        if reg.get("runner_id")? != id
            || ledger.get("runner_id")? != id
            || reg.get("region_id")? != &self.cache.region
            || ledger.get("region_id")? != &self.cache.region
            || reg.get("stream_epoch")? != ledger.get("stream_epoch")?
            || reg.get("runner_process_id")? != ledger.get("runner_process_id")?
        {
            return None;
        }
        let addr: SocketAddr = reg.get("rpc_addr")?.parse().ok()?;
        if !self.accepts(addr)
            || ledger.get("ledger_epoch")?.parse::<u64>().ok()? != self.cache.epoch
        {
            return None;
        }
        Some(Host {
            id: id.to_owned(),
            addr,
            process: reg.get("runner_process_id")?.clone(),
            control: ControlState {
                control_version: reg
                    .get("control_rev")?
                    .parse()
                    .ok()
                    .filter(|v| (1..=MAX_LUA).contains(v))?,
                draining: parse_flag(reg.get("draining")?)?,
                retiring: parse_flag(reg.get("retiring")?)?,
            },
            position: CapacityPosition {
                ledger_epoch: self.cache.epoch,
                stream_epoch: ledger.get("stream_epoch")?.parse().ok()?,
                acked_seq: ledger.get("applied_through")?.parse().ok()?,
            },
        })
    }

    fn stream_keys(&self) -> ResultOf<[String; 2]> {
        let root = self.cache.key(Key::Directory(&self.cache.region))?;
        let tag = format!("{root}:{{changes.{}}}", self.cache.region);
        Ok([format!("{tag}:seq"), format!("{tag}:events")])
    }

    pub fn reservation_hints(
        &self,
        tasks: &TaskTracker,
        stop: CancellationToken,
    ) -> mpsc::Sender<String> {
        let (tx, rx) = mpsc::channel(1024);
        tasks.spawn(self.clone().publish_hints(rx, stop));
        tx
    }

    async fn publish_hints(self, mut rx: mpsc::Receiver<String>, stop: CancellationToken) {
        const BATCH: usize = 64;
        let mut ids = Vec::with_capacity(BATCH);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled(), if !rx.is_closed() => {
                    rx.close();
                    continue;
                }
                n = rx.recv_many(&mut ids, BATCH) => if n == 0 { break },
            }
            // Only merge changes already in hand. A concurrent reservation
            // must trigger another read even if its Runner is in this batch.
            ids.sort_unstable();
            ids.dedup();
            let batch: Vec<_> = ids.iter().map(String::as_str).collect();
            if self.publish(&batch).await.is_err() {
                tracing::warn!(count = ids.len(), "runner change hints lost");
            }
            ids.clear();
        }
    }

    pub async fn notify_reservation(&self, hints: &mpsc::Sender<String>, id: &str) {
        let span = BindRunner.child("api.capacity_notify");
        if hints.try_send(id.to_owned()).is_ok() {
            span.ok();
        } else if span.finish(self.publish(&[id]).await).is_err() {
            tracing::warn!(runner = id, "runner change hint lost");
        }
    }

    /// Host state and the regional feed live in different slots. Replicas
    /// also check known hosts' versions to repair a missed publication.
    pub async fn notify(&self, id: &str) {
        if self.publish(&[id]).await.is_err() {
            tracing::warn!(runner = id, "runner change hint lost");
        }
    }

    async fn publish(&self, ids: &[&str]) -> ResultOf<()> {
        self.cache
            .eval::<i32>(
                "for _,id in ipairs(ARGV) do
                    local n=redis.call('incr',KEYS[1])
                    redis.call('xadd',KEYS[2],'MAXLEN','~',8192,n..'-0','host',id)
                 end
                 return #ARGV",
                &self.stream_keys()?,
                ids,
            )
            .await?;
        Ok(())
    }

    pub async fn watermark(&self) -> ResultOf<u64> {
        let seq: Option<u64> = self
            .cache
            .read(redis::cmd("GET").arg(&self.stream_keys()?[0]))
            .await?;
        Ok(seq.unwrap_or(0))
    }

    pub async fn changes(&self, cursor: u64, through: u64) -> ResultOf<Vec<(u64, String)>> {
        let rows: Vec<(u64, String)> = self
            .cache
            .eval(
                "local rows=redis.call('xrange',KEYS[2],ARGV[1],ARGV[2],'COUNT',256)
             local out={}
             for _,entry in ipairs(rows) do
                table.insert(out,{string.match(entry[1],'^%d+'),entry[2][2]})
             end
             return out",
                &self.stream_keys()?,
                &[&format!("{}-0", cursor + 1), &format!("{through}-0")],
            )
            .await?;
        for (expected, (seq, _)) in (cursor + 1..).zip(&rows) {
            if expected != *seq {
                return Err(UNAVAILABLE);
            }
        }
        Ok(rows)
    }
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}
