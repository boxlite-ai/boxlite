use super::Cache;
use crate::{ApiError, INVALID, Overcommit, ResultOf, UNAVAILABLE};
use cp_contracts::{
    dispatch::{CapacityPosition, ControlState, RegisterRunnerRequest, RegisterRunnerResponse},
    redis::{Fields, Key},
    types::MAX_LUA,
};
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub(crate) struct Host {
    pub id: String,
    pub addr: SocketAddr,
    pub process: String,
    pub position: CapacityPosition,
    pub ledger: u64,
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
    pub cache: Cache,
    pub overcommit: Overcommit,
    pub minimum_score: u8,
}

impl RunnerStore {
    /// Caller verifies the proof, assigned disk, address and physical resources
    /// against trusted provisioning data before this write.
    pub async fn register(&self, req: RegisterRunnerRequest) -> ResultOf<RegisterRunnerResponse> {
        let r = &req.runner_id;
        let p = &req.runner_process_id;
        let addr: SocketAddr = req.rpc_addr.parse().map_err(|_| INVALID)?;
        let physical = req.physical.ok_or(INVALID)?;
        if Uuid::parse_str(r).is_err()
            || Uuid::parse_str(p).is_err()
            || req.protocol_version != "dispatch-v1"
            || req.runtime_version.is_empty()
            || req.disk_identity.is_empty()
            || req.identity_proof.is_empty()
            || !addr.ip().is_loopback()
            || addr.port() == 0
            || !(1..=MAX_LUA).contains(&req.stream_epoch)
            || req.acked_seq > req.event_seq
            || req.event_seq > MAX_LUA
            || !(1..=MAX_LUA).contains(&physical.cpu_milli)
            || !(1..=MAX_LUA).contains(&physical.mem_mib)
            || physical.disk_bytes > MAX_LUA
        {
            return Err(INVALID);
        }
        let reg = self.cache.key(Key::Registration(r))?;
        let (ledger_epoch, acked_seq): (u64, u64) = self
            .cache
            .eval(
                include_str!("register.lua"),
                &[
                    reg.clone(),
                    self.cache.key(Key::Ledger(r))?,
                    format!("{reg}:processes"),
                ],
                &[
                    p,
                    &req.disk_identity,
                    &addr.to_string(),
                    &self.cache.region,
                    &req.stream_epoch.to_string(),
                    &req.event_seq.to_string(),
                    &req.acked_seq.to_string(),
                    &physical.cpu_milli.to_string(),
                    &physical.mem_mib.to_string(),
                    &serde_json::to_string(&req.capabilities).map_err(|_| INVALID)?,
                    &self.cache.epoch.to_string(),
                    r,
                    &physical.disk_bytes.to_string(),
                    &req.runtime_version,
                    &req.protocol_version,
                ],
            )
            .await?;
        if ledger_epoch == 0 {
            return Err(ApiError::new(409, "invalid_runner_incarnation"));
        }
        let _: i64 = self
            .cache
            .eval(
                "return redis.call('sadd',KEYS[1],ARGV[1])",
                &[self.cache.key(Key::Directory(&self.cache.region))?],
                &[r],
            )
            .await?;
        // Warm replicas discover new IDs through the stream. A retry by
        // this process preserves its ledger and can publish the missing ID.
        self.publish(r).await?;
        Ok(RegisterRunnerResponse {
            runner_id: req.runner_id,
            runner_process_id: req.runner_process_id,
            ledger_epoch,
            region_id: self.cache.region.clone(),
            position: Some(CapacityPosition {
                stream_epoch: req.stream_epoch,
                acked_seq,
            }),
            control: Some(ControlState::default()),
        })
    }

    pub async fn directory(&self) -> ResultOf<Vec<String>> {
        self.cache
            .read(redis::cmd("SMEMBERS").arg(self.cache.key(Key::Directory(&self.cache.region))?))
            .await
    }

    pub async fn host(&self, id: &str) -> ResultOf<Host> {
        self.snapshots(&[id.to_owned()])
            .await?
            .pop()
            .map(|s| s.host)
            .ok_or(UNAVAILABLE)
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

    pub async fn snapshots(&self, ids: &[String]) -> ResultOf<Vec<Snapshot>> {
        let mut hosts = Vec::new();
        for batch in ids.chunks(64) {
            let mut cmds = Vec::with_capacity(batch.len() * 3);
            for id in batch {
                for key in [Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)] {
                    cmds.push(redis::cmd("HGETALL").arg(self.cache.key(key)?).clone());
                }
            }
            let mut fields = self.cache.batch::<Fields>(cmds).await?.into_iter();
            for id in batch {
                let registration = fields.next().ok_or(UNAVAILABLE)?;
                let sample = fields.next().ok_or(UNAVAILABLE)?;
                let ledger = fields.next().ok_or(UNAVAILABLE)?;
                if let Some(host) = self.parse_host(id, &registration, &ledger) {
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

    fn parse_host(&self, id: &str, reg: &Fields, ledger: &Fields) -> Option<Host> {
        if reg.get("runner_id")? != id
            || ledger.get("runner_id")? != id
            || reg.get("region_id")? != &self.cache.region
            || ledger.get("region_id")? != &self.cache.region
            || reg.get("stream_epoch")? != ledger.get("stream_epoch")?
        {
            return None;
        }
        let addr: SocketAddr = reg.get("rpc_addr")?.parse().ok()?;
        if !addr.ip().is_loopback()
            || addr.port() == 0
            || ledger.get("ledger_epoch")?.parse::<u64>().ok()? != self.cache.epoch
        {
            return None;
        }
        Some(Host {
            id: id.to_owned(),
            addr,
            process: reg.get("process_id")?.clone(),
            ledger: self.cache.epoch,
            position: CapacityPosition {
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

    /// Host state and the regional feed live in different slots. Replicas
    /// also check known hosts' versions to repair a missed publication.
    pub async fn notify(&self, id: &str) {
        if self.publish(id).await.is_err() {
            tracing::warn!(runner = id, "runner change hint lost");
        }
    }

    async fn publish(&self, id: &str) -> ResultOf<()> {
        self.cache
            .eval::<String>(
                "local n=redis.call('incr',KEYS[1])
             return redis.call('xadd',KEYS[2],'MAXLEN','~',8192,n..'-0','host',ARGV[1])",
                &self.stream_keys()?,
                &[id],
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    #[ignore = "requires isolated Envoy"]
    async fn registration_requires_a_discoverable_runner() {
        let store = isolated_store().await;
        let request = RegisterRunnerRequest {
            runner_id: Uuid::new_v4().to_string(),
            runner_process_id: Uuid::new_v4().to_string(),
            rpc_addr: "127.0.0.1:9000".into(),
            identity_proof: vec![1],
            disk_identity: "disk".into(),
            protocol_version: "dispatch-v1".into(),
            runtime_version: "test".into(),
            physical: Some(cp_contracts::dispatch::Resources {
                cpu_milli: 2000,
                mem_mib: 2048,
                disk_bytes: 4096,
            }),
            stream_epoch: 1,
            ..Default::default()
        };
        let [seq, _] = store.stream_keys().unwrap();
        store
            .cache
            .eval::<String>(
                "return redis.call('set',KEYS[1],'invalid')",
                std::slice::from_ref(&seq),
                &[],
            )
            .await
            .unwrap();
        assert!(
            store.register(request.clone()).await.is_err(),
            "registration acknowledged despite a failed publication"
        );
        store
            .cache
            .eval::<i32>("return redis.call('del',KEYS[1])", &[seq], &[])
            .await
            .unwrap();
        let reply = store.register(request).await.unwrap();
        assert_eq!(store.changes(0, 1).await.unwrap(), [(1, reply.runner_id)]);
        store.cache.db.close().await.unwrap();
    }

    async fn isolated_store() -> RunnerStore {
        let url = std::env::var("CP_VALKEY_URL").unwrap();
        assert_eq!(url::Url::parse(&url).unwrap().host_str(), Some("127.0.0.1"));
        let db = cp_valkey::Valkey::connect(&url, &Default::default())
            .await
            .unwrap();
        RunnerStore {
            overcommit: Overcommit::default(),
            minimum_score: 1,
            cache: Cache::new(
                Arc::new(db),
                Uuid::new_v4().simple().to_string(),
                "local".into(),
                1,
            )
            .unwrap(),
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated Envoy"]
    async fn independent_regional_cursors_detect_a_trimmed_prefix() {
        let store = isolated_store().await;
        store.notify("r1").await;
        let first = store.watermark().await.unwrap();
        store.notify("r2").await;
        store.notify("r3").await;
        assert_eq!(
            store.changes(first, 3).await.unwrap(),
            [(2, "r2".into()), (3, "r3".into())]
        );
        assert_eq!(store.changes(0, 3).await.unwrap().len(), 3);
        assert_eq!(store.changes(first, 2).await.unwrap(), [(2, "r2".into())]);
        let keys = store.stream_keys().unwrap();
        store
            .cache
            .eval::<i32>("return redis.call('xdel',KEYS[2],'2-0')", &keys, &[])
            .await
            .unwrap();
        assert!(store.changes(first, 3).await.is_err());
        let after = store.watermark().await.unwrap();
        store.notify("r4").await;
        assert_eq!(store.changes(after, 4).await.unwrap(), [(4, "r4".into())]);
        store.cache.db.close().await.unwrap();
    }
}
