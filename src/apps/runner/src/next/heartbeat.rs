mod sample;
use super::*;
use cp_contracts::redis::{
    Fields, HashRecord, Key as RedisKey,
    native::{RunnerSnapshot, SAMPLE_TTL_MS},
};
use cp_contracts::types::Resources as Usage;
use cp_valkey::{Config, Effect, Valkey};
use redis::Cmd;
pub use sample::{HostSample, LinuxSampler, Load, SampleSource};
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
    fn send(&self, commands: Vec<Cmd>) -> BoxFuture<'_, io::Result<()>>;
}

const IDLE_CHANGES: usize = 256;
// The first publication can also clear the index, write the snapshot and clear its drain reason.
const SNAPSHOT_COMMANDS: usize = 3;

#[derive(Debug)]
pub struct RedisHeartbeat(Valkey);

impl RedisHeartbeat {
    pub async fn connect(url: &str) -> io::Result<Self> {
        let config = Config {
            max_commands: IDLE_CHANGES + SNAPSHOT_COMMANDS,
            ..Config::default()
        };
        Valkey::connect(url, &config)
            .await
            .map(Self)
            .map_err(io::Error::other)
    }
}

impl HeartbeatSink for RedisHeartbeat {
    fn send(&self, commands: Vec<Cmd>) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let count = commands.len();
            let replies = self
                .0
                .pipeline(commands, Effect::Write)
                .await
                .map_err(io::Error::other)?;
            if replies.len() != count {
                return Err(invalid("incomplete heartbeat pipeline"));
            }
            // A later HSET can succeed even when an idle deadline write failed.
            for reply in replies {
                reply.extract_error().map_err(io::Error::other)?;
            }
            Ok(())
        })
    }
}

fn command(name: &str, args: impl redis::ToRedisArgs) -> Cmd {
    let mut cmd = redis::cmd(name);
    cmd.arg(args);
    cmd
}

struct Run {
    org: String,
    owner: u64,
    box_op_seq: u64,
    probe: bool,
    instance: String,
    epoch: u64,
    idle: u64,
    last: u64,
    users: usize,
    sessions: usize,
    registry: Option<Arc<sessions::Registry>>,
    reconnect: u64,
    blocked: bool,
}
impl Drop for Run {
    fn drop(&mut self) {
        if let Some(registry) = &self.registry {
            registry.end.cancel();
        }
    }
}
#[derive(Default)]
struct Index {
    active: HashMap<String, Run>,
    dirty: BTreeMap<String, Option<u64>>,
}
impl Index {
    fn verify(
        &mut self,
        id: &str,
        instance: &str,
        epoch: u64,
        target: Option<&ExecRequest>,
    ) -> Result<&mut Run, &'static str> {
        let r = self.active.get_mut(id).ok_or("invalid_state")?;
        if r.blocked
            || r.instance != instance
            || r.epoch != epoch
            || target.is_some_and(|t| {
                t.org_id != r.org || r.box_op_seq != t.box_op_seq || r.owner != t.owner_version
            })
        {
            return Err("invalid_state");
        }
        Ok(r)
    }

    fn refresh(&mut self, id: &str) {
        let r = &self.active[id];
        if r.idle > 0 && !r.blocked {
            let at = r.last.saturating_add(r.idle).max(r.reconnect);
            self.dirty.insert(format!("{id}:{}", r.epoch), Some(at));
        }
    }
}
#[derive(Clone, Default)]
pub struct Activity(Arc<Mutex<Index>>);

// A launch borrows the index. An attached socket or background command
// outlives its RPC and counts towards idle prevention, not the launch limit.
enum ActivityOwner<'a> {
    Command(&'a Activity),
    Session(Activity),
}

/// Keep this guard for the lifetime of a command or attached session.
pub struct Access<'a> {
    owner: ActivityOwner<'a>,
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
        let activity = match &self.owner {
            ActivityOwner::Command(activity) => *activity,
            ActivityOwner::Session(activity) => activity,
        };
        let mut index = activity.0.lock().unwrap();
        if let Some(r) = index
            .active
            .get_mut(&self.id)
            .filter(|r| r.epoch == self.epoch)
        {
            match self.owner {
                ActivityOwner::Session(_) => r.sessions -= 1,
                ActivityOwner::Command(_) => r.users -= 1,
            }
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
    /// Listing executions validates the same binding without extending idle time.
    pub(super) fn observe(&self, r: &ExecRequest) -> Result<(), &'static str> {
        self.0
            .lock()
            .unwrap()
            .verify(&r.box_id, &r.instance_id, r.run_epoch, Some(r))
            .map(|_| ())
    }
    pub fn enter(&self, id: &str, instance: &str, epoch: u64) -> Option<Access<'_>> {
        self.acquire(id, instance, epoch, None).ok()
    }
    pub(super) fn command(&self, r: &ExecRequest) -> Result<Access<'_>, &'static str> {
        self.acquire(&r.box_id, &r.instance_id, r.run_epoch, Some(r))
    }
    pub(super) fn session(
        &self,
        r: &ExecRequest,
    ) -> Result<(Access<'static>, Arc<sessions::Registry>), &'static str> {
        let mut index = self.0.lock().unwrap();
        let run = index.verify(&r.box_id, &r.instance_id, r.run_epoch, Some(r))?;
        let registry = run.registry.get_or_insert_default().clone();
        run.sessions += 1;
        run.last = now();
        index.refresh(&r.box_id);
        Ok((
            Access {
                owner: ActivityOwner::Session(self.clone()),
                id: r.box_id.clone(),
                epoch: r.run_epoch,
                grace: Duration::ZERO,
            },
            registry,
        ))
    }
    fn acquire(
        &self,
        id: &str,
        instance: &str,
        epoch: u64,
        target: Option<&ExecRequest>,
    ) -> Result<Access<'_>, &'static str> {
        let mut index = self.0.lock().unwrap();
        let r = index.verify(id, instance, epoch, target)?;
        r.users += 1;
        r.last = now();
        index.refresh(id);
        Ok(Access {
            owner: ActivityOwner::Command(self),
            id: id.into(),
            epoch,
            grace: Duration::ZERO,
        })
    }
    pub(super) fn running(&self, w: &Work) {
        let id = &w.item.box_id;
        let mut index = self.0.lock().unwrap();
        if let Some(old) = index
            .active
            .get(id)
            .filter(|r| r.epoch != w.epoch || r.instance != w.id)
        {
            let epoch = old.epoch;
            index.active.remove(id);
            index.dirty.insert(format!("{id}:{epoch}"), None);
        }
        let r = index.active.entry(id.clone()).or_insert_with(|| Run {
            org: w.item.org_id.clone(),
            owner: if w.item.kind() == Kind::Create {
                store::INITIAL_OWNER_VERSION
            } else {
                w.item.owner_version
            },
            box_op_seq: w.item.box_op_seq,
            probe: false,
            instance: w.id.clone(),
            epoch: w.epoch,
            idle: w.idle_ms,
            last: now(),
            blocked: false,
            users: 0,
            sessions: 0,
            registry: None,
            reconnect: 0,
        });
        r.box_op_seq = w.item.box_op_seq;
        r.blocked = false;
        index.refresh(id);
    }
    pub(super) fn require_probe(&self, id: &str, epoch: u64) {
        if let Some(r) = self
            .0
            .lock()
            .unwrap()
            .active
            .get_mut(id)
            .filter(|r| r.epoch == epoch)
        {
            r.probe = true;
        }
    }
    pub(super) fn needs_probe(&self, id: &str, epoch: u64) -> bool {
        self.0
            .lock()
            .unwrap()
            .active
            .get(id)
            .is_some_and(|r| r.epoch == epoch && r.probe)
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
        if r.idle == 0
            || r.users > 0
            || r.sessions > 0
            || r.reconnect > time
            || r.last.saturating_add(r.idle) > time
        {
            index.refresh(id);
            return false;
        }
        r.blocked = true;
        true
    }
}

#[test]
fn listing_does_not_extend_idle_time_and_reconnect_is_scoped_to_one_run() {
    let activity = Activity::default();
    let mut work = Work {
        item: super::tests::create("box"),
        id: "vm".into(),
        epoch: 1,
        before: String::new(),
        resources: Resources::default(),
        idle_ms: 10_000,
    };
    activity.running(&work);
    let request = ExecRequest {
        box_id: "box".into(),
        instance_id: work.id.clone(),
        org_id: work.item.org_id.clone(),
        run_epoch: 1,
        owner_version: store::INITIAL_OWNER_VERSION,
        box_op_seq: 1,
        ..Default::default()
    };
    activity
        .0
        .lock()
        .unwrap()
        .active
        .get_mut("box")
        .unwrap()
        .last = 1;
    activity.observe(&request).unwrap();
    assert!(activity.try_stop("box", 1, 10_001));
    activity.running(&work);
    let (mut attached, registry) = activity.session(&request).unwrap();
    attached.reconnect_for(Duration::from_secs(300));
    assert!(!activity.try_stop("box", 1, u64::MAX));
    let disconnected = now();
    drop(attached);
    assert!(!activity.try_stop("box", 1, disconnected + 299_999));
    assert!(activity.try_stop("box", 1, now() + 300_000));
    work.epoch = 2;
    activity.running(&work);
    assert!(registry.end.is_cancelled());
    assert_eq!(activity.observe(&request), Err("invalid_state"));
    assert!(activity.try_stop("box", 2, now() + 10_000));
}

#[derive(Clone, Copy)]
struct Reading {
    at: u64,
    through: u64,
    ledger_epoch: u64,
    pending: Resources,
    load: Load,
}

#[derive(Default)]
pub(super) struct Measurements {
    latest: Mutex<Option<Reading>>,
    cpu: AtomicU64,
    memory: AtomicU64,
    valid_until: AtomicU64,
}

// Both values deny admission. Only a publisher holding `latest` can start
// a new attempt after a failed load, even if a fresh load has arrived since.
const INVALIDATED: u64 = 0;
const PENDING: u64 = 1;

impl Measurements {
    fn begin(&self) -> io::Result<(Reading, u64)> {
        let latest = self.latest.lock().unwrap();
        let reading = latest.as_ref().ok_or(invalid("no valid load sample"))?;
        let mut deadline = self.valid_until.load(Ordering::Acquire);
        if deadline == INVALIDATED {
            deadline = PENDING;
            self.valid_until.store(deadline, Ordering::Release);
        }
        Ok((*reading, deadline))
    }
}

fn usage(r: Resources) -> Usage {
    Usage {
        cpu_milli: r.cpu_milli,
        memory_mib: r.mem_mib,
        disk_bytes: r.disk_bytes,
    }
}

impl State {
    pub(super) fn physical(&self) -> Resources {
        Resources {
            cpu_milli: self.measurements.cpu.load(Ordering::Acquire),
            mem_mib: self.measurements.memory.load(Ordering::Acquire),
            disk_bytes: 0,
        }
    }

    pub(super) async fn refresh_load(&self) -> bool {
        // Freeze both counters from the same committed writer snapshot before
        // reading the kernel. A later completion belongs to the next sample.
        let stats = self.db.stats();
        let at = now();
        let reading = self
            .sample
            .load()
            .await
            .ok()
            .flatten()
            .filter(|l| l.cpu_milli > 0 && l.memory_mib > 0)
            .map(|load| Reading {
                at,
                load,
                through: stats.event_seq,
                ledger_epoch: stats.ledger_epoch,
                pending: stats.pending_start,
            });
        let mut latest = self.measurements.latest.lock().unwrap();
        if reading.is_none() {
            self.measurements
                .valid_until
                .store(INVALIDATED, Ordering::Release);
        }
        let became_ready = reading.is_some()
            && latest.as_ref().map(|r| r.ledger_epoch) != Some(stats.ledger_epoch);
        *latest = reading;
        became_ready
    }

    pub(super) async fn sample_load(&self) {
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => if self.refresh_load().await { self.beat.notify_one(); }
            }
        }
    }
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
        self.runtime_ready_for_admission()
            && !s.control.draining
            && !s.control.retiring
            && !s.full(&self.cfg)
    }

    // Inside the writer, admission checks control and backlog against the
    // transaction's current state. The watch snapshot is one commit behind.
    pub(super) fn runtime_ready_for_admission(&self) -> bool {
        let deadline = self.measurements.valid_until.load(Ordering::Acquire);
        self.ready.load(Ordering::Acquire)
            && deadline > PENDING
            && now() <= deadline
            && self.healthy.load(Ordering::Acquire)
            && self.db.writable()
            && !self.draining.load(Ordering::Acquire)
    }
    fn fields(
        &self,
        n: u64,
        reading: Reading,
        deadline: u64,
        sample: HostSample,
    ) -> io::Result<Fields> {
        let s = self.db.stats();
        let r = &self.cfg.registration;
        let host = &self.cfg.host;
        let load = reading.load;
        let until = reading.at.saturating_add(SAMPLE_TTL_MS);
        if now() > until || reading.ledger_epoch != s.ledger_epoch || sample.disk_total_bytes == 0 {
            return Err(invalid("missing or stale resource sample"));
        }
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
        let health = serde_json::json!([
            {"service_name":"runtime","healthy":runtime,"error_reason":""},
            {"service_name":"disk","healthy":disk,"error_reason":s.fault.unwrap_or("")}
        ]);
        self.measurements
            .cpu
            .store(load.cpu_milli, Ordering::Release);
        self.measurements
            .memory
            .store(load.memory_mib, Ordering::Release);
        // Host I/O can span a failed load. Never undo its invalidation.
        self.measurements
            .valid_until
            .compare_exchange(deadline, until, Ordering::Release, Ordering::Relaxed)
            .map_err(|_| invalid("load invalidated during heartbeat"))?;
        let accepting = reason.is_empty() && self.accepting() && s.has_launch_slot(&self.cfg);
        let mut map = RunnerSnapshot {
            runner_id: r.runner_id.clone(),
            region_id: self.region.clone(),
            runner_process_id: r.runner_process_id.clone(),
            stream_epoch: s.stream_epoch,
            ledger_epoch: s.ledger_epoch,
            sampled_through: reading.through,
            heartbeat_seq: n,
            heartbeat_at_ms: reading.at,
            heartbeat_valid_until_ms: until,
            snapshot_seq: n,
            snapshot_at_ms: reading.at,
            snapshot_valid_until_ms: until,
            health: if runtime && disk { "ready" } else { "degraded" }.into(),
            applied_control_rev: Some(s.control.control_version),
            retiring: s.control.retiring,
            retired: self.retired(s),
            accepting_create: accepting,
            accepting_start: accepting,
            physical: Usage {
                cpu_milli: load.cpu_milli,
                memory_mib: load.memory_mib,
                disk_bytes: sample.disk_total_bytes,
            },
            host_overhead: Usage {
                cpu_milli: sample.host_overhead_cpu_milli,
                memory_mib: sample.host_overhead_mem_mib,
                disk_bytes: 0,
            },
            reserved: Usage {
                cpu_milli: host.reserved_cpu_milli,
                memory_mib: host.reserved_mem_mib,
                disk_bytes: 0,
            },
            allocated: usage(s.allocated),
            usage: Usage {
                cpu_milli: load.usage_cpu_milli,
                memory_mib: load.usage_mem_mib,
                disk_bytes: sample.disk_used_bytes,
            },
            pending_start: usage(reading.pending),
            pending_write_bytes: 0,
            event_seq: s.event_seq,
            acked_seq: s.acked_seq,
            pending_exec_events: 0,
            orphan_candidates: None,
        }
        .fields()
        .map_err(invalid)?;
        if !reason.is_empty() {
            map.insert("draining_reason".into(), reason.into());
        }
        macro_rules! put { ($($name:literal:$v:expr),*)=>{$(map.insert($name.into(),($v).to_string());)*}; }
        put!("app_version":env!("CARGO_PKG_VERSION"),"capabilities":serde_json::to_string(&r.capabilities)?,
            "service_health":health,"domain":host.domain,"api_url":host.api_url,"proxy_url":host.proxy_url,
            "data_disk_provider":host.data_disk_provider,"data_disk_name":host.data_disk_name,"data_disk_type":host.data_disk_type,
            "data_disk_project":host.data_disk_project,"data_disk_zone":host.data_disk_zone);
        for (name, value) in [
            ("supports_privileged", host.supports_privileged as u64),
            (
                "nested_virtualization_enabled",
                host.nested_virtualization_enabled as u64,
            ),
            ("draining", (!reason.is_empty()) as u64),
            ("started_boxes", s.started),
            ("pending_results", s.pending_results),
            ("cpu_load_avg", sample.cpu_load_avg),
            ("cpu_util_pct", load.cpu_util_pct),
            ("mem_util_pct", load.mem_util_pct),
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
        let (reading, deadline) = self.measurements.begin()?;
        let sample = self.sample.read(reading.load).await?;
        let fields = self.fields(n, reading, deadline, sample)?;
        let changes: Vec<_> = self
            .activity
            .0
            .lock()
            .unwrap()
            .dirty
            .iter()
            .take(IDLE_CHANGES)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut commands = Vec::with_capacity(changes.len() + SNAPSHOT_COMMANDS);
        if first {
            commands.push(command("DEL", &index));
        }
        for (member, deadline) in &changes {
            commands.push(match deadline {
                Some(at) if *at <= cp_contracts::types::MAX_LUA => {
                    command("ZADD", (&index, at, member))
                }
                Some(_) => return Err(invalid("idle deadline out of range")),
                None => command("ZREM", (&index, member)),
            });
        }
        commands.push(command("HSET", (&snapshot, &fields)));
        if !fields.contains_key("draining_reason") {
            commands.push(command("HDEL", (&snapshot, "draining_reason")));
        }
        tokio::time::timeout(self.cfg.rpc.timeout, self.heartbeat.send(commands)).await??;
        // TODO(auto-stop): on failover, republish current deadlines in batches
        // without resetting idle time. A successful ZADD can be lost, and a
        // continuously idle Box may never dirty its entry again.
        let mut guard = self.activity.0.lock().unwrap();
        for (k, v) in changes {
            if guard.dirty.get(&k) == Some(&v) {
                guard.dirty.remove(&k);
            }
        }
        Ok(())
    }
}
