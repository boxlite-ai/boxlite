mod sample;
use super::*;
use cp_contracts::redis::{Fields, Key as RedisKey};
pub use sample::{HostSample, LinuxSampler, SampleSource};
use std::collections::BTreeMap;

#[derive(Clone, Default, serde::Deserialize)]
pub struct HostInfo {
    pub supports_privileged: bool,
    pub nested_virtualization_enabled: bool,
    pub data_disk_provider: String,
    pub data_disk_project: String,
    pub data_disk_zone: String,
    pub data_disk_name: String,
    pub data_disk_type: String,
    pub domain: String,
    pub api_url: String,
    pub proxy_url: String,
    pub reserved_cpu_milli: u64,
    pub reserved_mem_mib: u64,
}

pub trait HeartbeatSink: Send + Sync {
    fn send(&self, commands: redis::Pipeline) -> BoxFuture<'_, io::Result<()>>;
}
pub struct RedisHeartbeat(pub redis::aio::ConnectionManager);
impl HeartbeatSink for RedisHeartbeat {
    fn send(&self, commands: redis::Pipeline) -> BoxFuture<'_, io::Result<()>> {
        let mut conn = self.0.clone();
        Box::pin(async move {
            commands
                .query_async::<()>(&mut conn)
                .await
                .map_err(io::Error::other)
        })
    }
}

struct Run {
    instance: String,
    epoch: u64,
    idle: u64,
    last: u64,
    users: usize,
    reconnect: u64,
    blocked: bool,
}
#[derive(Default)]
struct Index {
    active: HashMap<String, Run>,
    dirty: BTreeMap<String, Option<u64>>,
}
impl Index {
    fn refresh(&mut self, id: &str) {
        let r = &self.active[id];
        if r.idle > 0 && !r.blocked {
            let at = r.last.saturating_add(r.idle).max(r.reconnect);
            self.dirty.insert(format!("{id}:{}", r.epoch), Some(at));
        }
    }
}
#[derive(Default)]
pub struct Activity(Mutex<Index>);

/// Keep this guard for the lifetime of a command or attached session.
pub struct Access<'a> {
    activity: &'a Activity,
    id: String,
    epoch: u64,
    grace: Duration,
}
impl Access<'_> {
    pub fn reconnect_for(&mut self, grace: Duration) {
        self.grace = grace;
    }
}
impl Drop for Access<'_> {
    fn drop(&mut self) {
        let mut index = self.activity.0.lock().unwrap();
        if let Some(r) = index
            .active
            .get_mut(&self.id)
            .filter(|r| r.epoch == self.epoch)
        {
            r.users -= 1;
            r.last = now();
            r.reconnect = r.reconnect.max(
                r.last
                    .saturating_add(self.grace.as_millis().try_into().unwrap_or(u64::MAX)),
            );
            index.refresh(&self.id);
        }
    }
}
impl Activity {
    pub fn enter(&self, id: &str, instance: &str, epoch: u64) -> Option<Access<'_>> {
        let mut index = self.0.lock().unwrap();
        let r = index.active.get_mut(id)?;
        if r.blocked || r.instance != instance || r.epoch != epoch {
            return None;
        }
        r.users += 1;
        r.last = now();
        index.refresh(id);
        Some(Access {
            activity: self,
            id: id.into(),
            epoch,
            grace: Duration::ZERO,
        })
    }
    pub(super) fn running(&self, w: &Work) {
        let id = &w.item.box_id;
        let mut index = self.0.lock().unwrap();
        let r = index.active.entry(id.clone()).or_insert_with(|| Run {
            instance: w.id.clone(),
            epoch: w.epoch,
            idle: w.idle_ms,
            last: now(),
            blocked: false,
            users: 0,
            reconnect: 0,
        });
        r.blocked = false;
        index.refresh(id);
    }
    pub(super) fn end(&self, id: &str, epoch: u64) {
        let mut index = self.0.lock().unwrap();
        if index
            .active
            .get(id)
            .is_some_and(|r| r.epoch == epoch && r.idle > 0)
        {
            index.dirty.insert(format!("{id}:{epoch}"), None);
        }
        if index.active.get(id).is_some_and(|r| r.epoch == epoch) {
            index.active.remove(id);
        }
    }
    pub(super) fn block(&self, id: &str, epoch: u64) {
        if let Some(r) = self
            .0
            .lock()
            .unwrap()
            .active
            .get_mut(id)
            .filter(|r| r.epoch == epoch)
        {
            r.blocked = true;
        }
    }
    pub(super) fn suspend(&self, id: &str, epoch: u64) {
        let mut index = self.0.lock().unwrap();
        if let Some(r) = index.active.get_mut(id).filter(|r| r.epoch == epoch) {
            r.blocked = true;
            if r.idle > 0 {
                index.dirty.insert(format!("{id}:{epoch}"), None);
            }
        }
    }
    pub(super) fn try_stop(&self, id: &str, epoch: u64, time: u64) -> bool {
        let mut index = self.0.lock().unwrap();
        let Some(r) = index.active.get_mut(id).filter(|r| r.epoch == epoch) else {
            return false;
        };
        if r.idle == 0 || r.users > 0 || r.reconnect > time || r.last.saturating_add(r.idle) > time
        {
            index.refresh(id);
            return false;
        }
        r.blocked = true;
        true
    }
}

impl State {
    fn retired(&self, s: Stats) -> bool {
        s.control.retiring
            && s.pending_results == 0
            && s.event_seq == s.acked_seq
            && s.inflight == 0
            && self.scheduler.idle()
    }
    pub fn check_retired(&self) {
        if self.retired(self.db.stats()) {
            self.beat.notify_one();
        }
    }
    pub fn accepting(&self) -> bool {
        let s = self.db.stats();
        self.ready.load(Ordering::Acquire)
            && self.healthy.load(Ordering::Acquire)
            && self.db.writable()
            && !self.draining.load(Ordering::Acquire)
            && !s.control.draining
            && !s.control.retiring
            && !s.full(&self.cfg)
    }
    fn fields(&self, n: u64, sample: HostSample) -> io::Result<Fields> {
        let s = self.db.stats();
        let r = &self.cfg.registration;
        let host = &self.cfg.host;
        let phys = r.physical.unwrap_or_default();
        let mut map = Fields::new();
        let runtime = self.healthy.load(Ordering::Acquire);
        let disk = self.db.writable() && s.fault.is_none();
        let reason = if s.control.retiring {
            "retire"
        } else if self.draining.load(Ordering::Acquire) {
            "upgrade"
        } else if !runtime || !disk {
            "local_fault"
        } else if s.control.draining {
            "api_control"
        } else {
            ""
        };
        if !reason.is_empty() {
            map.insert("draining_reason".into(), reason.into());
        }
        let health = serde_json::json!([
            {"service_name":"runtime","healthy":runtime,"error_reason":""},
            {"service_name":"disk","healthy":disk,"error_reason":s.fault.unwrap_or("")}
        ]);
        let accepting = self.accepting();
        macro_rules! put { ($($name:literal:$v:expr),*)=>{$(map.insert($name.into(),($v).to_string());)*}; }
        put!("runner_id":r.runner_id,"region_id":self.region,"runner_process_id":r.runner_process_id,
            "app_version":env!("CARGO_PKG_VERSION"),"capabilities":serde_json::to_string(&r.capabilities)?,
            "service_health":health,"domain":host.domain,"api_url":host.api_url,"proxy_url":host.proxy_url,
            "data_disk_provider":host.data_disk_provider,"data_disk_name":host.data_disk_name,"data_disk_type":host.data_disk_type,
            "data_disk_project":host.data_disk_project,"data_disk_zone":host.data_disk_zone);
        for (name, value) in [
            ("stream_epoch", s.stream_epoch),
            ("heartbeat_seq", n),
            ("heartbeat_ts", now()),
            ("supports_privileged", host.supports_privileged as u64),
            (
                "nested_virtualization_enabled",
                host.nested_virtualization_enabled as u64,
            ),
            ("accepting_create", accepting as u64),
            ("accepting_start", accepting as u64),
            ("draining", (!reason.is_empty()) as u64),
            ("retiring", s.control.retiring as u64),
            ("retired", self.retired(s) as u64),
            ("physical_cpu_milli", phys.cpu_milli),
            ("physical_mem_mib", phys.mem_mib),
            ("physical_disk_bytes", phys.disk_bytes),
            ("reserved_cpu_milli", host.reserved_cpu_milli),
            ("reserved_mem_mib", host.reserved_mem_mib),
            ("allocated_cpu_milli", s.allocated.cpu_milli),
            ("allocated_mem_mib", s.allocated.mem_mib),
            ("allocated_disk_bytes", s.allocated.disk_bytes),
            ("started_boxes", s.started),
            ("event_seq", s.event_seq),
            ("acked_seq", s.acked_seq),
            ("pending_results", s.pending_results),
            ("host_overhead_cpu_milli", sample.host_overhead_cpu_milli),
            ("host_overhead_mem_mib", sample.host_overhead_mem_mib),
            ("cpu_load_avg", sample.cpu_load_avg),
            ("cpu_util_pct", sample.cpu_util_pct),
            ("mem_util_pct", sample.mem_util_pct),
            ("disk_used_bytes", sample.disk_used_bytes),
            ("disk_total_bytes", sample.disk_total_bytes),
            ("cpu_psi_some", sample.cpu_psi_some),
            ("mem_psi_some", sample.mem_psi_some),
        ] {
            if value > cp_contracts::types::MAX_LUA {
                return Err(invalid("heartbeat integer out of range"));
            }
            map.insert(name.into(), value.to_string());
        }
        Ok(map)
    }
    pub async fn publish(&self, n: u64, first: bool) -> io::Result<()> {
        let id = &self.cfg.registration.runner_id;
        let key = |k: RedisKey<'_>| k.name(&self.cfg.environment).map_err(invalid);
        let index = key(RedisKey::AutoStop(id))?;
        let snapshot = key(RedisKey::Snapshot(id))?;
        let fields = self.fields(n, self.sample.read().await?)?;
        let changes: Vec<_> = self
            .activity
            .0
            .lock()
            .unwrap()
            .dirty
            .iter()
            .take(256)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut pipe = redis::pipe();
        if first {
            pipe.cmd("DEL").arg(&index).ignore();
        }
        for (member, deadline) in &changes {
            match deadline {
                Some(at) if *at <= cp_contracts::types::MAX_LUA => {
                    pipe.cmd("ZADD").arg(&index).arg(at).arg(member).ignore()
                }
                Some(_) => return Err(invalid("idle deadline out of range")),
                None => pipe.cmd("ZREM").arg(&index).arg(member).ignore(),
            };
        }
        pipe.cmd("HSET").arg(&snapshot).arg(&fields).ignore();
        if !fields.contains_key("draining_reason") {
            pipe.cmd("HDEL")
                .arg(&snapshot)
                .arg("draining_reason")
                .ignore();
        }
        tokio::time::timeout(self.cfg.rpc.timeout, self.heartbeat.send(pipe)).await??;
        let mut guard = self.activity.0.lock().unwrap();
        for (k, v) in changes {
            if guard.dirty.get(&k) == Some(&v) {
                guard.dirty.remove(&k);
            }
        }
        Ok(())
    }
}
