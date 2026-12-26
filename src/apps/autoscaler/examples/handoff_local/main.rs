//! Fixed-clock simulation. Only the fixture producer writes Valkey.
mod handoff;
use cp_autoscaler::{Sample, Waiting, assess, effective};
use cp_contracts::{
    config::PoolConfig,
    redis::native::*,
    redis::{Fields, HashRecord, Key},
    samples::{native_host as host, *},
    scheduling::*,
};
use cp_database::Database;
use cp_valkey::{Effect, Valkey};
use redis::{cmd, from_redis_value};
use std::io;
use uuid::Uuid;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const NOW: u64 = 1_800_000_000_000;

fn rows() -> Vec<Waiting> {
    (0..10)
        .map(|i| Waiting {
            operation: queued(i, NOW),
            pod: "api".into(),
            deadline_ms: NOW + 1000,
        })
        .collect()
}
fn hosts() -> Vec<Sample> {
    [State::Ready, State::Expired, State::Draining, State::Full]
        .into_iter()
        .enumerate()
        .map(|(i, state)| {
            let (mut reg, mut s, mut l) = host(NOW, state);
            let id = Uuid::from_u128(500 + i as u128).to_string();
            reg.runner_id = id.clone();
            reg.vm_instance_id = (500 + i).to_string();
            s.runner_id = id.clone();
            l.runner_id = id;
            if i == 0 {
                for _ in 0..6 {
                    s.usage = s.usage.checked_add(unit()).unwrap();
                }
            }
            (reg, s, l)
        })
        .collect()
}

async fn seed(v: &Valkey, env: &str) -> Result<()> {
    let mut writes = vec![];
    let mut put = |key: Key, fields: Fields| -> Result<()> {
        writes.push(cmd("HSET").arg(key.name(env)?).arg(fields).clone());
        Ok(())
    };
    put(Key::Regions, pool().fields()?)?;
    let mut ids = vec![];
    for (r, s, l) in hosts() {
        let id = &r.runner_id;
        put(Key::Registration(id), r.fields()?)?;
        put(Key::Snapshot(id), s.fields()?)?;
        put(Key::Ledger(id), l.fields()?)?;
        ids.push(id.clone());
    }
    for w in rows() {
        put(
            Key::Operation("07", &w.operation.operation_id),
            w.operation.fields()?,
        )?;
    }
    let map = |a: &[(&str, u64)]| {
        a.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    put(
        Key::Entitlements(ORG),
        map(&[
            ("quota_version", 1),
            ("org_limit", 100),
            ("unlimited", 0),
            ("expires_at_ms", NOW + 30000),
        ]),
    )?;
    put(
        Key::Quota("07", ORG),
        map(&[
            ("quota_version", 1),
            ("granted", 15),
            ("held", 0),
            ("used", 10),
        ]),
    )?;
    put(
        Key::QueueLimit("07", ORG),
        map(&[
            ("limit_version", 1),
            ("queue_granted", 100),
            ("queued_count", 10),
        ]),
    )?;
    writes.push(
        cmd("SADD")
            .arg(Key::Directory("us-east5").name(env)?)
            .arg(ids)
            .clone(),
    );
    for w in rows() {
        writes.push(
            cmd("ZADD")
                .arg(Key::Queue("07", "api").name(env)?)
                .arg(w.deadline_ms)
                .arg(w.operation.operation_id)
                .clone(),
        );
    }
    for r in v.pipeline(writes, Effect::Write).await? {
        r.extract_error()?;
    }
    Ok(())
}
async fn read(
    v: &Valkey,
    env: &str,
) -> Result<(PoolConfig, Vec<Sample>, Vec<Waiting>, OrganizationQuota)> {
    let mut idx = v
        .pipeline(
            vec![
                cmd("SMEMBERS")
                    .arg(Key::Directory("us-east5").name(env)?)
                    .clone(),
                cmd("ZRANGE")
                    .arg(Key::Queue("07", "api").name(env)?)
                    .arg(0)
                    .arg(-1)
                    .arg("WITHSCORES")
                    .clone(),
            ],
            Effect::Read,
        )
        .await?
        .into_iter();
    let mut ids: Vec<String> = from_redis_value(&idx.next().ok_or("missing ids")?)?;
    ids.sort_unstable();
    if ids.is_empty() {
        return Err("missing fixture host directory".into());
    }
    let queue: Vec<(String, u64)> = from_redis_value(&idx.next().ok_or("missing queue")?)?;
    let mut keys = vec![
        Key::Regions,
        Key::Entitlements(ORG),
        Key::Quota("07", ORG),
        Key::QueueLimit("07", ORG),
    ];
    for id in &ids {
        keys.extend([Key::Registration(id), Key::Snapshot(id), Key::Ledger(id)]);
    }
    for (op, _) in &queue {
        keys.push(Key::Operation("07", op));
    }
    let commands = keys
        .into_iter()
        .map(|key| Ok(cmd("HGETALL").arg(key.name(env)?).clone()))
        .collect::<Result<Vec<_>>>()?;
    let mut data = v.pipeline(commands, Effect::Read).await?.into_iter();
    let mut next = || -> Result<Fields> {
        Ok(from_redis_value(
            &data.next().ok_or("incomplete pipeline")?,
        )?)
    };
    let cfg = PoolConfig::read(&next()?)?;
    let grant = OrganizationQuota::from_hashes(ORG, "07", NOW, &next()?, &next()?, &next()?, 100)?;
    let mut samples = vec![];
    for id in ids {
        let i = RunnerInfo::read(&next()?)?;
        if i.runner_id != id {
            return Err("wrong host".into());
        }
        samples.push((
            i,
            RunnerSnapshot::read(&next()?)?,
            RunnerLedger::read(&next()?)?,
        ));
    }
    let mut waiting = vec![];
    for (id, deadline_ms) in queue {
        let operation = CreateOperation::read(&next()?)?;
        if operation.operation_id != id {
            return Err("wrong operation".into());
        }
        waiting.push(Waiting {
            operation,
            pod: "api".into(),
            deadline_ms,
        });
    }
    Ok((cfg, samples, waiting, grant))
}
fn endpoint(name: &str, scheme: &str) -> Result<String> {
    let raw = std::env::var(name)?;
    let u = url::Url::parse(&raw).map_err(|_| io::Error::other("invalid local URL"))?;
    if u.scheme() != scheme
        || u.host_str() != Some("127.0.0.1")
        || u.port().is_none()
        || u.query().is_some()
    {
        return Err("only isolated local endpoints allowed".into());
    }
    Ok(raw)
}
#[tokio::main]
async fn main() -> Result<()> {
    let env = format!("local-{}", Uuid::new_v4());
    let online = std::env::var_os("CP_DATABASE_URL").is_some()
        || std::env::var_os("CP_VALKEY_URL").is_some();
    let (config, samples, waiting, grant) = if online {
        let v = Valkey::connect(&endpoint("CP_VALKEY_URL", "redis")?, &Default::default()).await?;
        seed(&v, &env).await?;
        let a = read(&v, &env).await?;
        assert_eq!(a, read(&v, &env).await?);
        let source = cp_autoscaler::valkey_source::Source {
            cache: &v,
            env: &env,
            region: "us-east5",
            project: "local",
        };
        let data = source
            .sample(&["api".into()], &["07".into()], NOW)
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        assert_eq!(data.config, a.0);
        assert_eq!(data.samples, a.1);
        assert_eq!(
            effective(NOW, "us-east5", &data.waiting, &data.grants)
                .unwrap()
                .count,
            5
        );
        let key = Key::Operation("07", "op1").name(&env)?;
        v.pipeline(vec![cmd("DEL").arg(key).clone()], Effect::Write)
            .await?[0]
            .clone()
            .extract_error()?;
        assert!(
            source
                .sample(&["api".into()], &["07".into()], NOW)
                .await
                .is_err()
        );
        v.close().await?;
        a
    } else {
        (pool(), hosts(), rows(), quota())
    };
    config.validate()?;
    let region = &config.regions[0];
    let demand = effective(NOW, &region.region_id, &waiting, &[grant]).ok_or("incomplete queue")?;
    let cap = assess(
        NOW,
        &region.region_id,
        &samples,
        &demand,
        samples[0].0.physical,
    )
    .ok_or("inconsistent samples")?;
    assert!(
        region.allow_scale_out
            && cap.missing_hosts <= region.max_instances.saturating_sub(samples.len() as u32)
    );
    assert_eq!(demand.count, 5);
    assert_eq!(cap.deficit.cpu_milli, 3000);
    assert!(!cap.complete);
    assert!(samples.iter().any(|(i, s, l)| i.drained_sample(s, l, NOW)));
    println!(
        "10 queued, 5 eligible, deficit {:?}, {} host needed, scale-in blocked by stale sample",
        cap.deficit, cap.missing_hosts
    );
    if online {
        let db = Database::connect(
            &endpoint("CP_DATABASE_URL", "postgres")?,
            &Default::default(),
        )
        .await?;
        handoff::exercise(&db, &env, &region.region_id, cap.missing_hosts).await?;
        db.close().await?;
    }
    Ok(())
}
