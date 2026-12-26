//! Native Runner. The launch configuration and kernel belong to the host.
use cp_runner::next::{
    BacklogLimit, HostInfo, InstanceRuntime, LinuxSampler, LocalRuntime, RedisHeartbeat, Runner,
    Settings,
    protocol::{RegisterRunnerRequest, Resources},
};
use serde::Deserialize;
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Deserialize)]
struct Budget {
    items: u64,
    bytes: u64,
    age_seconds: u64,
}
impl From<Budget> for BacklogLimit {
    fn from(b: Budget) -> Self {
        Self {
            items: b.items,
            bytes: b.bytes,
            age: Duration::from_secs(b.age_seconds),
        }
    }
}
#[derive(Deserialize)]
struct Config {
    data_dir: PathBuf,
    cgroup_parent: PathBuf,
    runner_id: String,
    disk_identity: String,
    image_digest: String,
    identity_proof: Vec<u8>,
    environment: String,
    listen: SocketAddr,
    api: SocketAddr,
    capabilities: Vec<String>,
    host: HostInfo,
    cpu_milli: u64,
    mem_mib: u64,
    disk_bytes: u64,
    queue: usize,
    results: Budget,
    events: Budget,
}
fn required(name: &str) -> io::Result<String> {
    std::env::var(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("missing {name}")))
}

fn init_logging() {
    use tracing_subscriber::{filter::Targets, prelude::*};
    let runner = Targets::new().with_target("cp_runner", tracing::Level::INFO);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(io::stdout)
                .with_ansi(false)
                .with_filter(runner),
        )
        .init();
}

#[tokio::main]
async fn main() -> io::Result<()> {
    init_logging();
    let config = std::env::args_os().nth(1).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "usage: cp-runner CONFIG.json")
    })?;
    let c: Config = serde_json::from_slice(&tokio::fs::read(config).await?)?;
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native Runner requires Linux x86_64 with KVM",
        ));
    }
    let kernel = PathBuf::from(required("VMM_KERNEL")?);
    let r = RegisterRunnerRequest {
        runner_id: c.runner_id,
        disk_identity: c.disk_identity,
        identity_proof: c.identity_proof,
        image_digest: c.image_digest,
        rpc_addr: c.listen.to_string(),
        capabilities: c.capabilities,
        protocol_version: "dispatch-v1".into(),
        runtime_version: boxlite::VERSION.into(),
        physical: Some(Resources {
            cpu_milli: c.cpu_milli,
            mem_mib: c.mem_mib,
            disk_bytes: c.disk_bytes,
        }),
        ..Default::default()
    };
    let mut settings = Settings::new(
        c.data_dir.join("runner.sqlite"),
        r,
        c.environment,
        c.results.into(),
        c.events.into(),
        c.queue,
    );
    settings.host = c.host;
    let api = Arc::new(cp_rpc::DispatchClient::new(c.api, settings.rpc.clone())?);
    let redis = redis::Client::open(required("RUNNER_REDIS_URL")?).map_err(io::Error::other)?;
    let heartbeat = Arc::new(RedisHeartbeat(
        redis
            .get_connection_manager()
            .await
            .map_err(io::Error::other)?,
    ));
    let sampler = Arc::new(LinuxSampler::new(
        c.data_dir.clone(),
        c.cgroup_parent.clone(),
    ));
    let runtime = async move {
        let options = boxlite::BoxliteOptions {
            home_dir: c.data_dir.join("runtime"),
            ..Default::default()
        };
        Ok(
            Arc::new(LocalRuntime::open(options, c.cgroup_parent, kernel).await?)
                as Arc<dyn InstanceRuntime>,
        )
    };
    let mut term = signal(SignalKind::terminate())?;
    let runner = tokio::select! {
        result=Runner::register(settings,runtime,api,heartbeat,sampler)=>result?,
        _=term.recv()=>return Ok(()),
    };
    let server = runner.listen(c.listen).await?;
    let result = runner.run_until_termination(term).await;
    server.shutdown().await?;
    result.map(|_| ())
}

#[cfg(test)]
#[test]
fn runner_logs_go_to_stdout() {
    const CHILD: &str = "CP_RUNNER_LOG_TEST";
    if std::env::var_os(CHILD).is_some() {
        init_logging();
        tracing::warn!(target: "cp_runner::next::recovery", "test recovery warning");
        tracing::info!(target: "unrelated", "unrelated event");
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runner_logs_go_to_stdout", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("test recovery warning"));
    assert!(!stdout.contains("unrelated event"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("test recovery warning"));
}
