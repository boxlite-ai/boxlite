//! Runner-owned activity and auto-stop hints. Valkey never authorizes a stop.
use cp_contracts::{
    redis::{HashRecord, Key},
    runner::RunnerSnapshot,
    types::MAX_LUA,
};
use cp_valkey::Valkey;
use std::{collections::BTreeMap, io, sync::Mutex};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Run {
    pub box_id: String,
    pub run_epoch: u64,
    pub owner_version: u64,
}

impl Run {
    fn member(&self) -> String {
        format!("{}:{}", self.box_id, self.run_epoch)
    }
}

/// Supply the current local session state when recording exec/attach changes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sessions {
    pub executing: bool,
    pub attached: bool,
    pub reconnect_until_ms: u64,
}

struct Activity {
    run: Run,
    last_ms: u64,
    timeout_ms: Option<u64>,
    sessions: Sessions,
    stopping: bool,
}

impl Activity {
    fn deadline(&self) -> Option<u64> {
        if self.stopping {
            return None;
        }
        self.timeout_ms.map(|ms| self.last_ms + ms)
    }
}

type Changes = BTreeMap<String, Option<u64>>;

#[derive(Default)]
struct Index {
    active: BTreeMap<String, Activity>,
    pending: Changes,
    rebuild: u64,
}

impl Index {
    fn update(&mut self, run: &Run, change: impl FnOnce(&mut Activity) -> bool) -> bool {
        let Some(activity) = self.active.get_mut(&run.box_id) else {
            return false;
        };
        if activity.run != *run || activity.stopping {
            return false;
        }
        let old = activity.deadline();
        if !change(activity) {
            return false;
        }
        if old != activity.deadline() {
            self.pending.insert(run.member(), activity.deadline());
        }
        true
    }

    // Keep the dirty map intact until a positive reply, including on future cancellation.
    fn acknowledge(&mut self, batch: &Changes, rebuild: u64) {
        if self.rebuild == rebuild {
            self.rebuild = 0;
            self.pending
                .retain(|id, value| batch.get(id) != Some(value));
        }
    }
}

pub struct Heartbeat {
    runner_id: String,
    host_epoch: u64,
    keys: [String; 3],
    index: Mutex<Index>,
    publish: tokio::sync::Mutex<()>,
}

fn valid(last: u64, timeout: Option<u64>) -> bool {
    timeout != Some(0) && last.saturating_add(timeout.unwrap_or_default()) <= MAX_LUA
}

impl Heartbeat {
    pub fn new(env: &str, runner_id: &str, host_epoch: u64) -> io::Result<Self> {
        if host_epoch == 0 || host_epoch > MAX_LUA {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = |key: Key| key.name(env).map_err(io::Error::other);
        Ok(Self {
            runner_id: runner_id.to_owned(),
            host_epoch,
            keys: [
                name(Key::Registration(runner_id))?,
                name(Key::Snapshot(runner_id))?,
                name(Key::AutoStop(runner_id))?,
            ],
            index: Mutex::default(),
            publish: tokio::sync::Mutex::default(),
        })
    }

    /// Register only verified local ownership and activity. Use the start time for a new run.
    pub fn start(&self, run: Run, at_ms: u64, timeout_ms: Option<u64>) -> bool {
        if run.box_id.is_empty()
            || run.box_id.contains(':')
            || run.run_epoch == 0
            || run.owner_version == 0
            || !valid(at_ms, timeout_ms)
        {
            return false;
        }
        let mut index = self.index.lock().unwrap();
        if let Some(old) = index.active.get(&run.box_id) {
            if old.run.owner_version > run.owner_version || old.run.run_epoch >= run.run_epoch {
                return false;
            }
            let previous = old.run.member();
            index.pending.insert(previous, None);
        }
        let activity = Activity {
            run,
            last_ms: at_ms,
            timeout_ms,
            sessions: Sessions::default(),
            stopping: false,
        };
        if activity.deadline().is_some() {
            index
                .pending
                .insert(activity.run.member(), activity.deadline());
        }
        index.active.insert(activity.run.box_id.clone(), activity);
        true
    }

    /// Record activity before allowing a command or attach to enter the runtime.
    pub fn activity(&self, run: &Run, at_ms: u64, sessions: Sessions) -> bool {
        self.index.lock().unwrap().update(run, |a| {
            if at_ms < a.last_ms || !valid(at_ms, a.timeout_ms) {
                return false;
            }
            a.last_ms = at_ms;
            a.sessions = sessions;
            true
        })
    }

    /// None disables auto-stop without losing the last known activity.
    pub fn policy(&self, run: &Run, timeout_ms: Option<u64>) -> bool {
        self.index.lock().unwrap().update(run, |a| {
            if !valid(a.last_ms, timeout_ms) {
                return false;
            }
            a.timeout_ms = timeout_ms;
            true
        })
    }

    /// Stop, delete, migrate out or suspend checking when local facts cannot be verified.
    pub fn retire(&self, run: &Run) -> bool {
        let mut index = self.index.lock().unwrap();
        if !index.active.get(&run.box_id).is_some_and(|a| a.run == *run) {
            return false;
        }
        index.active.remove(&run.box_id);
        index.pending.insert(run.member(), None);
        true
    }

    /// Exactly one check can enter stopping. Repeated checks never launch a second stop.
    pub fn try_stop(&self, runner_id: &str, host_epoch: u64, run: &Run, now_ms: u64) -> bool {
        if runner_id != self.runner_id || host_epoch != self.host_epoch {
            return false;
        }
        self.index.lock().unwrap().update(run, |a| {
            if a.sessions.executing
                || a.sessions.attached
                || now_ms < a.sessions.reconnect_until_ms
                || !a.deadline().is_some_and(|deadline| now_ms >= deadline)
            {
                return false;
            }
            a.stopping = true;
            true
        })
    }

    /// Replace the index on the next heartbeat after reconciling all local runs.
    pub fn rebuild(&self) {
        let mut index = self.index.lock().unwrap();
        index.rebuild += 1;
        index.pending = index
            .active
            .values()
            .filter_map(|a| Some((a.run.member(), Some(a.deadline()?))))
            .collect();
    }

    /// False means a rejected generation or sequence. Retry unknown writes with a
    /// higher heartbeat sequence and the latest local state, never the previous packet.
    pub async fn flush(&self, cache: &Valkey, sample: &RunnerSnapshot) -> io::Result<bool> {
        if sample.runner_id != self.runner_id
            || sample.host_epoch != self.host_epoch
            || sample.heartbeat_seq == 0
            || sample.snapshot_seq == 0
            || sample.acked_seq > sample.event_seq
            || sample.sampled_through > sample.event_seq
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let _writer = self.publish.lock().await;
        let (pending, rebuild) = {
            let index = self.index.lock().unwrap();
            (index.pending.clone(), index.rebuild)
        };
        let mut args = vec![
            sample.runner_id.clone(),
            sample.region_id.clone(),
            sample.host_epoch.to_string(),
            sample.heartbeat_seq.to_string(),
            sample.snapshot_seq.to_string(),
            sample.ledger_epoch.to_string(),
            sample.stream_epoch.to_string(),
            u8::from(rebuild != 0).to_string(),
            pending.len().to_string(),
        ];
        for (id, deadline) in &pending {
            args.extend([
                id.clone(),
                deadline.map(|n| n.to_string()).unwrap_or_default(),
            ]);
        }
        for (name, value) in sample.fields().map_err(io::Error::other)? {
            args.extend([name, value]);
        }
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        let keys = self.keys.each_ref().map(String::as_str);
        let result = cache
            .eval(UPDATE, &keys, &refs)
            .await
            .map_err(io::Error::other)?;
        if redis::from_redis_value::<i64>(&result).map_err(io::Error::other)? != 1 {
            return Ok(false);
        }
        self.index.lock().unwrap().acknowledge(&pending, rebuild);
        Ok(true)
    }
}

// H:reg is API-owned. Fence both writes before touching either Runner-owned key.
// A heartbeat alone cannot move the physical sample's cutoff or expiry.
const UPDATE: &str = r#"
local reg = redis.call('HMGET', KEYS[1], 'runner_id', 'region_id', 'host_epoch')
if reg[1] ~= ARGV[1] or reg[2] ~= ARGV[2] or reg[3] ~= ARGV[3] then return 0 end
local old = redis.call('HMGET', KEYS[2], 'host_epoch', 'heartbeat_seq', 'snapshot_seq', 'ledger_epoch', 'stream_epoch')
local full = true
if old[1] == ARGV[3] then
    if old[4] ~= ARGV[6] or old[5] ~= ARGV[7] or tonumber(old[2]) >= tonumber(ARGV[4])
        or tonumber(old[3]) > tonumber(ARGV[5]) then return 0 end
    full = old[3] ~= ARGV[5]
elseif old[1] and (tonumber(old[1]) > tonumber(ARGV[3]) or ARGV[8] ~= '1') then
    return 0
end
local first = 10 + 2 * tonumber(ARGV[9])
if ARGV[8] == '1' then redis.call('DEL', KEYS[3]) end
for i = 10, first - 1, 2 do
    if ARGV[i+1] == '' then redis.call('ZREM', KEYS[3], ARGV[i])
    else redis.call('ZADD', KEYS[3], ARGV[i+1], ARGV[i]) end
end
local heartbeat = {heartbeat_seq=true, heartbeat_at_ms=true, heartbeat_valid_until_ms=true,
    health=true, applied_control_rev=true, accepting_create=true, accepting_start=true,
    event_seq=true, acked_seq=true, pending_exec_events=true, orphan_candidates=true}
local fields = {}
for i = first, #ARGV, 2 do
    if full or heartbeat[ARGV[i]] then
        fields[#fields+1] = ARGV[i]
        fields[#fields+1] = ARGV[i+1]
    end
end
redis.call('HDEL', KEYS[2], 'applied_control_rev', 'orphan_candidates')
redis.call('HSET', KEYS[2], unpack(fields))
return 1
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> (Heartbeat, Run) {
        let heart = Heartbeat::new("local", "r7", 2).unwrap();
        let run = Run {
            box_id: "abcd12345678".into(),
            run_epoch: 3,
            owner_version: 4,
        };
        assert!(heart.start(run.clone(), 100, Some(10)));
        (heart, run)
    }

    fn pending(heart: &Heartbeat) -> Changes {
        heart.index.lock().unwrap().pending.clone()
    }

    #[test]
    fn late_confirmation_preserves_newest_change_and_cancellation() {
        let (heart, run) = local();
        let sent = pending(&heart);
        assert!(heart.activity(&run, 106, Sessions::default()));
        assert!(heart.activity(&run, 109, Sessions::default()));
        assert!(!heart.activity(&run, 108, Sessions::default()));
        heart.index.lock().unwrap().acknowledge(&sent, 0);
        let sent = pending(&heart);
        assert_eq!(sent, Changes::from([(run.member(), Some(119))]));
        heart.index.lock().unwrap().acknowledge(&sent, 0);
        assert!(heart.policy(&run, Some(10)));
        assert!(pending(&heart).is_empty());
        assert!(heart.policy(&run, Some(3)));
        let delayed = pending(&heart);
        assert_eq!(delayed[&run.member()], Some(112));
        assert!(heart.policy(&run, None));
        heart.index.lock().unwrap().acknowledge(&delayed, 0);
        assert_eq!(pending(&heart)[&run.member()], None);
        assert!(!heart.try_stop("r7", 2, &run, 500));
        assert!(heart.activity(&run, 501, Sessions::default()));
        assert!(heart.policy(&run, Some(12)));
        assert_eq!(pending(&heart)[&run.member()], Some(513));
    }

    #[test]
    fn recovery_replaces_only_verified_enabled_runs() {
        let (heart, old) = local();
        let new = Run {
            run_epoch: 4,
            ..old.clone()
        };
        assert!(heart.start(new.clone(), 102, Some(20)));
        assert_eq!(pending(&heart)[&old.member()], None);
        assert!(!heart.start(old.clone(), 110, Some(10)));
        assert!(!heart.retire(&old));
        assert!(!heart.activity(&old, 130, Sessions::default()));
        assert!(!heart.try_stop("r7", 2, &old, 200));
        let disabled = Run {
            box_id: "other".into(),
            ..new.clone()
        };
        assert!(heart.start(disabled, 101, None));
        heart.rebuild();
        let sent = pending(&heart);
        assert_eq!(sent, Changes::from([(new.member(), Some(122))]));
        heart.rebuild();
        heart.index.lock().unwrap().acknowledge(&sent, 1);
        assert_eq!(
            pending(&heart),
            sent,
            "another loss occurred during rebuild"
        );
        assert!(heart.retire(&new));
        assert_eq!(pending(&heart)[&new.member()], None);
        assert!(!heart.try_stop("r7", 2, &new, 200));
    }

    #[test]
    fn due_check_revalidates_route_sessions_and_local_activity() {
        let (heart, run) = local();
        let stale = Run {
            owner_version: 3,
            ..run.clone()
        };
        assert!(!heart.try_stop("r8", 2, &run, 110));
        assert!(!heart.try_stop("r7", 1, &run, 110));
        assert!(!heart.try_stop("r7", 2, &stale, 110));
        assert!(heart.activity(&run, 109, Sessions::default()));
        assert!(!heart.try_stop("r7", 2, &run, 110));
        for sessions in [
            Sessions {
                executing: true,
                ..Default::default()
            },
            Sessions {
                attached: true,
                ..Default::default()
            },
            Sessions {
                reconnect_until_ms: 121,
                ..Default::default()
            },
        ] {
            assert!(heart.activity(&run, 110, sessions));
            assert!(!heart.try_stop("r7", 2, &run, 120));
        }
        assert!(heart.try_stop("r7", 2, &run, 121));
        assert!(!heart.try_stop("r7", 2, &run, 121));
        assert!(!heart.activity(&run, 121, Sessions::default()));
        assert_eq!(pending(&heart)[&run.member()], None);
    }

    #[test]
    fn racing_exec_and_stop_cannot_both_enter() {
        let (heart, run) = local();
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| heart.try_stop("r7", 2, &run, 110));
            let exec = heart.activity(
                &run,
                110,
                Sessions {
                    executing: true,
                    ..Default::default()
                },
            );
            assert_ne!(stop.join().unwrap(), exec);
        });
    }

    #[test]
    fn invalid_deadline_never_wraps_to_an_early_stop() {
        let (heart, run) = local();
        assert!(!heart.activity(&run, MAX_LUA, Sessions::default()));
        assert!(!heart.policy(&run, Some(u64::MAX)));
        assert!(!heart.policy(&run, Some(0)));
        assert_eq!(pending(&heart)[&run.member()], Some(110));
    }
}
