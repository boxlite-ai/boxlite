use super::{CapacityStore, Host};
use crate::{ResultOf, UNKNOWN, store::lifecycle::Owner};
use cp_contracts::{
    redis::{Fields, Key},
    types::Resources,
};

/// The launch remains bound for the life of the run, even after its
/// idempotency reply has expired. The release is a hint, not a verdict.
pub(crate) struct Run<'a> {
    pub org: &'a str,
    pub id: &'a str,
    pub runner: &'a str,
    pub owner: u64,
    pub epoch: u64,
}

pub(crate) struct RunBalance {
    pub running: bool,
    pub accepted_seq: u64,
}

impl<'a> Run<'a> {
    pub fn current(org: &'a str, id: &'a str, owner: &'a Owner) -> Self {
        Self {
            org,
            id,
            runner: &owner.runner,
            owner: owner.owner,
            epoch: owner.epoch,
        }
    }

    pub fn released(host: &'a Host, member: &'a str) -> ResultOf<Self> {
        let mut parts = member.split(':');
        let org = parts.next().ok_or(UNKNOWN)?;
        let id = parts.next().ok_or(UNKNOWN)?;
        let mut number = || {
            parts
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or(UNKNOWN)
        };
        let owner = number()?;
        let epoch = number()?;
        if number()? != host.position.stream_epoch
            || number()? != host.position.ledger_epoch
            || parts.next().is_some()
            || uuid::Uuid::parse_str(org).is_err()
            || id.len() != 12
            || !id.bytes().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(UNKNOWN);
        }
        Ok(Self {
            org,
            id,
            runner: &host.id,
            owner,
            epoch,
        })
    }
}

impl CapacityStore {
    pub async fn due_exits(&self, runner: &str, limit: usize) -> ResultOf<Vec<String>> {
        let db = &self.runners.cache;
        let ledger = db.key(Key::Ledger(runner))?;
        db.due(&format!("{ledger}:exits"), limit).await
    }

    /// A new Start may already own the Box. Retire only the binding
    /// captured by the original launch's release.
    pub async fn finish_exit(&self, run: &Run<'_>, member: &str, launch: &str) -> ResultOf<()> {
        let db = &self.runners.cache;
        let ledger = db.key(Key::Ledger(run.runner))?;
        if launch.split_once(":hold:").map(|p| p.0) != ledger.strip_suffix(":ledger") {
            return Err(UNKNOWN);
        }
        let _: i32 = db
            .eval(
                release_script!(
                    "local ledger, exits, launch = unpack(KEYS)
                 local function get(field) return redis.call('hget',launch,field) end
                 if redis.call('zrem',exits,ARGV[1])==1 and get('released_launch')==launch
                    and get('org')==ARGV[2] and get('box')==ARGV[3]
                    and get('owner')==ARGV[4] and get('run')==ARGV[5] then
                    release_launch(launch)
                 end
                 if redis.call('zcard',exits)==0 then redis.call('hdel',ledger,'pending_exits') end
                 return 1"
                ),
                &[
                    ledger.clone(),
                    format!("{ledger}:exits"),
                    launch.to_string(),
                ],
                &[
                    member,
                    run.org,
                    run.id,
                    &run.owner.to_string(),
                    &run.epoch.to_string(),
                ],
            )
            .await?;
        Ok(())
    }

    /// Check the exact retained disk and compute balance. A zero total on the
    /// host, or even on this Box without the matching launch, proves nothing.
    pub async fn balance(
        &self,
        run: &Run<'_>,
        amount: Resources,
        host: &Host,
    ) -> ResultOf<RunBalance> {
        let db = &self.runners.cache;
        let ledger = db.key(Key::Ledger(run.runner))?;
        let key = format!("{ledger}:box:{}:{}", run.org, run.id);
        let b: Fields = db
            .eval(
                "if redis.call('hget',KEYS[1],'runner_process_id')~=ARGV[1]
                 or redis.call('hget',KEYS[1],'stream_epoch')~=ARGV[2]
                 or redis.call('hget',KEYS[1],'ledger_epoch')~=ARGV[3] then return {} end
                 return redis.call('hgetall',KEYS[2])",
                &[ledger, key],
                &[
                    &host.process,
                    &host.position.stream_epoch.to_string(),
                    &host.position.ledger_epoch.to_string(),
                ],
            )
            .await?;
        let number = |field: &str| {
            b.get(field)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or(UNKNOWN)
        };
        let accepted_seq = number("accepted_seq")?;
        if number("owner")? != run.owner
            || number("run")? != run.epoch
            || number("disk")? != amount.disk_bytes
            || accepted_seq == 0
        {
            return Err(UNKNOWN);
        }
        let launch = b.get("launch").filter(|l| !l.is_empty()).ok_or(UNKNOWN)?;
        let running = match (number("cpu")?, number("mem")?, b.get("released_launch")) {
            (0, 0, Some(released)) if released == launch => false,
            (cpu, mem, None) if cpu == amount.cpu_milli && mem == amount.memory_mib => true,
            _ => return Err(UNKNOWN),
        };
        Ok(RunBalance {
            running,
            accepted_seq,
        })
    }
}
