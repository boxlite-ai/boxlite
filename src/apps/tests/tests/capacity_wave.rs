//! Run against the dedicated local capacity profile. Only guest execution,
//! credentials, Commerce and the OTLP collector are simulated.
#[path = "../../crates/common/examples/support/spans.rs"]
mod spans;
#[allow(dead_code)]
mod support;
#[path = "capacity_wave/topology.rs"]
mod topology;

use cp_contracts::{
    dispatch::Resources,
    redis::{Fields, Key},
};
use cp_runner::next::Runner;
use futures::{StreamExt, TryStreamExt, stream};
use redis::AsyncCommands;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use support::{LOCAL, Test, recorder, response};
use tokio::runtime::{Builder, Runtime};
use topology::{Pod, Pool};
use uuid::Uuid;

#[test]
#[ignore = "requires CP_GROUP=capacity"]
fn three_api_two_runner_wave() -> Test {
    let rt = |threads| {
        Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
    };
    let pods = [rt(4)?, rt(4)?, rt(4)?];
    let runners = [rt(32)?, rt(32)?];
    rt(4)?.block_on(run(&pods, &runners))
}

async fn run(apis: &[Runtime], hosts: &[Runtime]) -> Test {
    let env = Uuid::new_v4().simple().to_string();
    let mut redis = redis::Client::open(topology::proxy(0)?)?
        .get_connection_manager()
        .await?;
    let mut policy = cp_contracts::samples::pool();
    policy.regions[0].region_id = "local".into();
    policy.regions[0].zones = vec!["local-a".into()];
    policy.regions[0].policy_version = 4;
    redis::cmd("HSET")
        .arg(Key::Regions.name(&env)?)
        .arg(policy.fields()?)
        .query_async::<()>(&mut redis)
        .await?;
    let cfg = cp_api::Settings {
        links: cp_api::RunnerLinks::Loopback,
        environment: env.clone(),
        ledger_epoch: 12,
        required_capabilities: vec!["image".into()],
        ..Default::default()
    };
    let mut pool = Pool {
        orgs: (0..10).map(|_| Uuid::new_v4().to_string()).collect(),
        hosts: vec![],
    };
    let mut sockets = vec![];
    let mut ready = vec![];
    for runtime in hosts {
        let (server, tx) = runtime.spawn(support::runner_endpoint()).await??;
        pool.hosts.push(support::inventory(
            pool.orgs[0].clone(),
            support::verified_runner()?,
            &env,
            server.addr(),
            Resources {
                cpu_milli: 32000,
                mem_mib: 131072,
                disk_bytes: 640 << 30,
            },
        ));
        sockets.push(server);
        ready.push(tx);
    }
    let pool = Arc::new(pool);
    let metrics = Arc::new(Mutex::new(Vec::new()));
    let data = metrics.clone();
    let mut sink = recorder::Server::start(move |req| {
        spans::write(
            &mut *data.lock().unwrap(),
            &serde_json::from_slice(req.body()).unwrap(),
        )
        .unwrap();
        recorder::reply(200, "{}")
    })
    .await;
    let otlp = sink.url.clone();
    let drain = tokio::spawn(async move {
        loop {
            sink.receive().await;
        }
    });
    let mut pods = vec![];
    for (i, runtime) in apis.iter().enumerate() {
        pods.push(
            runtime
                .spawn(Pod::start(cfg.clone(), pool.clone(), otlp.clone(), i))
                .await??,
        );
    }
    let dir = tempfile::tempdir()?;
    let mut runners = vec![];
    for (i, tx) in ready.into_iter().enumerate() {
        let disk = dir.path().join(i.to_string());
        std::fs::create_dir(&disk)?;
        let task = topology::start_host(
            i,
            pool.hosts[i].clone(),
            cfg.clone(),
            pods[i].control.clone(),
            tx,
            disk.join("runner.sqlite"),
        );
        runners.push(hosts[i].spawn(task).await??);
    }
    for host in &pool.hosts {
        let id = &host.runner.runner_id;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let snap: Fields = redis.hgetall(Key::Snapshot(id).name(&env)?).await?;
                let ledger: Fields = redis.hgetall(Key::Ledger(id).name(&env)?).await?;
                if snap.get("accepting_create").is_some_and(|v| v == "1")
                    && snap.contains_key("snapshot_seq")
                    && snap.get("snapshot_seq") == ledger.get("applied_snapshot_seq")
                {
                    return Test::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await??;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(45))
        .build()?;
    for (batch, waves) in [(10, 1), (100, 1), (100, 4)] {
        let count = batch * waves;
        let mut created = Vec::with_capacity(count);
        for _ in 0..waves {
            // Start the next wave immediately, before the previous journal drains.
            created.extend(wave(&client, &pods, &pool, batch).await?);
        }
        let last_response = Instant::now();
        settle(&runners).await?;
        println!(
            "settled {count} creates in {:?} after last reply",
            last_response.elapsed()
        );
        for h in &pool.hosts {
            let ledger: Fields = redis
                .hgetall(Key::Ledger(&h.runner.runner_id).name(&env)?)
                .await?;
            for key in ["holds", "held_cpu_milli", "held_mem_mib", "held_disk_bytes"] {
                assert_eq!(ledger[key], "0", "{key}");
            }
        }
        if count >= 100 {
            summary("client", created.iter().map(|r| r.ms).collect());
            report(&metrics, &created).await?;
        }
        let ids: Vec<_> = created.iter().map(|r| r.id.clone()).collect();
        let check = |state: &'static str| {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM box_lifecycle WHERE box_id=ANY($1) AND state=$2",
            )
            .bind(ids.clone())
            .bind(state)
            .fetch_one(pods[0].db.pool())
        };
        assert_eq!(check("STARTED").await?, count as i64);
        stream::iter(created)
            .map(|item| {
                response(
                    client
                        .delete(format!("{}/{}?force=true", item.url, item.id))
                        .bearer_auth(item.org),
                    204,
                )
            })
            .buffer_unordered(10)
            .try_collect::<Vec<_>>()
            .await?;
        settle(&runners).await?;
        assert_eq!(check("DESTROYED").await?, count as i64);
        for (r, h) in runners.iter().zip(&pool.hosts) {
            let ledger: Fields = redis
                .hgetall(Key::Ledger(&h.runner.runner_id).name(&env)?)
                .await?;
            assert_eq!(r.progress().allocated, Resources::default());
            assert_eq!(
                ledger["applied_through"],
                r.progress().acked_seq.to_string()
            );
            for key in [
                "held_cpu_milli",
                "held_mem_mib",
                "held_disk_bytes",
                "allocated_cpu_milli",
                "allocated_mem_mib",
                "allocated_disk_bytes",
                "holds",
            ] {
                assert_eq!(ledger[key], "0", "{key}");
            }
        }
    }
    for runner in runners {
        assert!(runner.shutdown().await);
    }
    for socket in sockets {
        socket.shutdown().await?;
    }
    for pod in pods {
        pod.close().await?;
    }
    drain.abort();
    Ok(())
}

async fn settle(runners: &[Runner]) -> Test {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !runners.iter().all(|r| {
            let p = r.progress();
            p.acked_seq == p.event_seq && p.pending_results == 0
        }) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;
    println!(
        "capacity event cuts {:?}",
        runners
            .iter()
            .map(|r| r.progress().event_seq)
            .collect::<Vec<_>>()
    );
    Ok(())
}

struct Created {
    org: String,
    url: String,
    id: String,
    trace: String,
    ms: f64,
}

async fn wave(
    client: &reqwest::Client,
    pods: &[Pod],
    pool: &Pool,
    count: usize,
) -> Test<Vec<Created>> {
    let barrier = Arc::new(tokio::sync::Barrier::new(count));
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..count {
        let url = format!("http://{}/v1/boxes", pods[i % pods.len()].http.addr());
        let org = pool.orgs[i % pool.orgs.len()].clone();
        let trace = Uuid::new_v4().simple().to_string();
        let req = client
            .post(&url)
            .bearer_auth(&org)
            .header("traceparent", format!("00-{trace}-1234123412341234-01"))
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .json(&json!({"image":"alpine","cpus":0.125,"memory_mib":128,"disk_size_gb":1}));
        let barrier = barrier.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            let start = Instant::now();
            let res = response(req, 201).await?;
            let ms = start.elapsed().as_secs_f64() * 1000.;
            let id = res["box_id"].as_str().ok_or("missing ID")?.to_string();
            Test::Ok(Created {
                org,
                url,
                id,
                trace,
                ms,
            })
        });
    }
    let mut created = vec![];
    while let Some(result) = tasks.join_next().await {
        created.push(result??);
    }
    assert_eq!(created.len(), count);
    Ok(created)
}

fn summary(label: &str, mut values: Vec<f64>) {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n > 0 {
        println!(
            "{label} n={n} mean={:.2} p50={:.2} p95={:.2} max={:.2} ms",
            values.iter().sum::<f64>() / n as f64,
            values[n.div_ceil(2) - 1],
            values[(n * 95).div_ceil(100) - 1],
            values[n - 1]
        );
    }
}

async fn report(metrics: &Mutex<Vec<u8>>, created: &[Created]) -> Test {
    let traces: HashSet<_> = created.iter().map(|r| r.trace.as_str()).collect();
    for _ in 0..50 {
        let rows = serde_json::Deserializer::from_slice(&metrics.lock().unwrap())
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()?;
        let matching = |name: &str| {
            rows.iter()
                .filter(|v| {
                    v["name"] == name && v["traceId"].as_str().is_some_and(|t| traces.contains(t))
                })
                .filter_map(|v| v["durationMs"].as_f64())
                .collect::<Vec<_>>()
        };
        if matching("api.create").len() == created.len() {
            for name in [
                "api.create",
                "api.schedule",
                "api.select_candidates",
                "api.quota",
                "api.capacity_bind",
                "api.save_dispatched",
                "api.runner_rpc",
                "api.commit_result",
                "api.sync_capacity",
                "api.capacity_terminal",
                "api.capacity_pending",
                "api.capacity_apply",
                "api.capacity_wait",
                "api.capacity_batch",
                "api.pg_write",
            ] {
                summary(name, matching(name));
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("incomplete OTLP create traces".into())
}
