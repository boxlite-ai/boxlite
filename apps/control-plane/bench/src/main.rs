//! Closed-loop local harness. Write samples only after the measured interval.
mod data;
mod network;

use serde_json::json;
use std::{
    env,
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::JoinSet};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

enum Target {
    Http(network::Http),
    Rpc(network::Rpc),
    Sql(data::Pg),
    Valkey(data::Cache),
}

impl Target {
    async fn send(&self, id: u64, sample: &mut Sample) -> Result<()> {
        match self {
            Self::Http(http) => http.send().await,
            Self::Rpc(rpc) => rpc.send(id, sample).await,
            Self::Sql(pg) => pg.send(id, sample).await,
            Self::Valkey(cache) => cache.send().await,
        }
    }
    async fn close(self) -> Result<()> {
        match self {
            Self::Http(http) => http.close().await,
            Self::Rpc(rpc) => rpc.close().await,
            Self::Sql(pg) => pg.close().await,
            Self::Valkey(cache) => cache.close().await,
        }
    }
}

#[derive(Default)]
struct Sample {
    id: u64,
    queue: Duration,
    wait: Duration,
    total: Duration,
    status: &'static str,
}

fn usage() -> io::Result<(f64, i64)> {
    let mut stats = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes one initialized rusage on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above returned success.
    let stats = unsafe { stats.assume_init() };
    let seconds = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 * 1e-6;
    let bytes = if cfg!(target_os = "macos") {
        stats.ru_maxrss
    } else {
        stats.ru_maxrss * 1024
    };
    Ok((seconds(stats.ru_utime) + seconds(stats.ru_stime), bytes))
}

struct Phase {
    samples: Vec<Sample>,
    elapsed: Duration,
    cpu: f64,
    peak: i64,
}

async fn phase(
    target: &Arc<Target>,
    workers: usize,
    budget: usize,
    offset: u64,
    count: u64,
) -> Result<Phase> {
    let next = Arc::new(AtomicU64::new(0));
    let permits = Arc::new(Semaphore::new(budget));
    let mut tasks = JoinSet::new();
    let (cpu_start, _) = usage()?;
    let start = Instant::now();
    for _ in 0..workers {
        let next = next.clone();
        let target = target.clone();
        let permits = permits.clone();
        tasks.spawn(async move {
            let mut rows = vec![];
            loop {
                let id = next.fetch_add(1, Ordering::Relaxed);
                if id >= count {
                    break;
                }
                let mut sample = Sample {
                    id: id + offset,
                    ..Default::default()
                };
                let arrival = Instant::now();
                tokio::task::yield_now().await;
                sample.queue = arrival.elapsed();
                let wait = Instant::now();
                let permit = permits
                    .acquire()
                    .await
                    .expect("benchmark gate remains open");
                sample.wait = wait.elapsed();
                let request = target.send(sample.id, &mut sample);
                let outcome = tokio::time::timeout(Duration::from_secs(10), request).await;
                sample.total = arrival.elapsed();
                drop(permit);
                sample.status = match outcome {
                    Ok(Ok(())) => "ok",
                    Err(_) => "unknown",
                    Ok(Err(error)) => {
                        if rows.is_empty() {
                            eprintln!("first request failed: {error}");
                        }
                        if matches!(
                            error.downcast_ref::<cp_database::Error>(),
                            Some(cp_database::Error::UnknownWrite(_))
                        ) || matches!(
                            error.downcast_ref::<cp_valkey::Error>(),
                            Some(cp_valkey::Error::UnknownWrite(_))
                        ) || error.is::<io::Error>()
                            || error.is::<reqwest::Error>()
                        {
                            "unknown"
                        } else {
                            "error"
                        }
                    }
                };
                rows.push(sample);
            }
            rows
        });
    }
    let mut samples = vec![];
    while let Some(result) = tasks.join_next().await {
        samples.extend(result?);
    }
    let elapsed = start.elapsed();
    let (cpu_end, peak) = usage()?;
    Ok(Phase {
        samples,
        elapsed,
        cpu: cpu_end - cpu_start,
        peak,
    })
}

fn setting(name: &str, default: u64, max: u64) -> Result<u64> {
    let value = env::var(name)
        .unwrap_or_else(|_| default.to_string())
        .parse()?;
    if !(1..=max).contains(&value) {
        return Err(format!("invalid {name}").into());
    }
    Ok(value)
}

#[tokio::main(worker_threads = 4)]
async fn main() -> Result<()> {
    let name = env::args().nth(1).ok_or("scenario required")?;
    let root = PathBuf::from(env::var("CP_BENCH_DIR")?).canonicalize()?;
    if root.starts_with(env::current_dir()?) {
        return Err("store samples outside worktree".into());
    }
    let workers = setting("CP_CONCURRENCY", 16, 128)? as usize;
    let warmup = setting("CP_WARMUP", 256, 100_000)?;
    let count = setting("CP_COUNT", 4096, 1_000_000)?;
    let (target, connections, budget, batch, work) = match name.as_str() {
        "http" | "tower" => (
            Target::Http(network::Http::start(name == "tower", workers).await?),
            workers,
            workers,
            1,
            "128 byte echo",
        ),
        "rpc" | "rpc-double" => (
            Target::Rpc(network::Rpc::start(name == "rpc-double").await?),
            1,
            62,
            1,
            "128 byte item",
        ),
        "sql" | "sql-batch" => {
            let batch = if name == "sql" { 1 } else { 32 };
            (
                Target::Sql(data::Pg::start(batch).await?),
                4,
                workers,
                batch,
                "128 bytes per row",
            )
        }
        "pipeline" | "lua" => (
            Target::Valkey(data::Cache::start(name == "lua").await?),
            1,
            8,
            8,
            "8 INCR on one key",
        ),
        _ => return Err("unsupported scenario".into()),
    };
    let target = Arc::new(target);
    let warm = phase(&target, workers, budget, 0, warmup).await?;
    let measurement = phase(&target, workers, budget, warmup, count).await?;
    let close = Arc::try_unwrap(target)
        .map_err(|_| "unfinished requests")?
        .close()
        .await;
    let mut out = BufWriter::new(File::create(root.join(format!("{name}.csv")))?);
    writeln!(out, "id,phase,queue_ns,connection_wait_ns,total_ns,status")?;
    for (label, run) in [("warmup", &warm), ("measure", &measurement)] {
        for row in &run.samples {
            writeln!(
                out,
                "{},{},{},{},{},{}",
                row.id,
                label,
                row.queue.as_nanos(),
                row.wait.as_nanos(),
                row.total.as_nanos(),
                row.status
            )?;
        }
    }
    out.flush()?;
    close?;
    println!(
        "{}",
        json!({
            "scenario":name,"connections_max":connections,"concurrency":workers,
            "driver_permits":budget,"batch":batch,"payload":work,"warmup":warmup,
            "warmup_s":warm.elapsed.as_secs_f64(),"count":count,
            "elapsed_s":measurement.elapsed.as_secs_f64(),"cpu_s":measurement.cpu,
            "peak_rss_bytes":measurement.peak,"simulation_ms":0,"tokio_threads":4
        })
    );
    Ok(())
}
