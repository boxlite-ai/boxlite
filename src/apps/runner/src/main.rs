//! Native Runner. The launch configuration and kernel belong to the host.
mod native;
#[cfg(test)]
mod native_tests;
mod otlp;
use cp_runner::next::{
    BacklogLimit, HostInfo, InstanceRuntime, LinuxSampler, LocalRuntime, RedisHeartbeat, Runner,
    Settings,
    protocol::{RegisterRunnerRequest, Resources},
    trace::Traces,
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
    #[serde(flatten)]
    tuning: Tuning,
}

#[derive(Deserialize)]
struct Tuning {
    admission: Option<usize>,
    starts: Option<usize>,
    processing: Option<usize>,
    wait_max_seconds: Option<u32>,
    runtime_timeout_seconds: Option<u32>,
    drain_wait_seconds: Option<u32>,
}

impl Tuning {
    fn apply(self, settings: &mut Settings) {
        if let Some(value) = self.admission {
            settings.admission = value;
        }
        if let Some(value) = self.starts {
            settings.starts = value;
        }
        if let Some(value) = self.processing {
            settings.processing = value;
        }
        if let Some(value) = self.wait_max_seconds {
            settings.wait_max = Duration::from_secs(value.into());
        }
        if let Some(value) = self.runtime_timeout_seconds {
            settings.runtime_timeout = Duration::from_secs(value.into());
        }
        if let Some(value) = self.drain_wait_seconds {
            settings.drain_wait = Duration::from_secs(value.into());
        }
    }
}
fn required(name: &str) -> io::Result<String> {
    std::env::var(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("missing {name}")))
}

fn init_logging(logs: Option<otlp::Logs>, traces: Option<&Traces>) {
    use tracing_subscriber::{filter::Targets, prelude::*};
    let runner = Targets::new().with_target("cp_runner", tracing::Level::INFO);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(io::stdout)
                .with_ansi(false)
                .with_filter(runner.clone()),
        )
        .with(logs.map(|layer| layer.with_filter(runner)))
        .with(traces.map(Traces::layer))
        .init();
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let endpoint = std::env::var("CP_OTLP_URL").ok();
    let exporter = endpoint.as_deref().map(otlp::Export::start).transpose()?;
    let traces = match endpoint.as_deref().map(Traces::start).transpose() {
        Ok(traces) => traces,
        Err(error) => {
            if let Some(exporter) = exporter {
                exporter.shutdown().await;
            }
            return Err(error);
        }
    };
    init_logging(exporter.as_ref().map(|e| e.logs.clone()), traces.as_ref());
    let result = run(exporter.as_ref().map(|e| e.rpc.clone())).await;
    if let (Some(exporter), Some(traces)) = (exporter, traces) {
        let flush = async { tokio::join!(exporter.shutdown(), traces.shutdown()) };
        if tokio::time::timeout(Duration::from_secs(3), flush)
            .await
            .is_err()
        {
            eprintln!("Runner telemetry shutdown timed out");
        }
    }
    result
}

async fn run(telemetry: Option<cp_common::telemetry::Telemetry>) -> io::Result<()> {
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
    for addr in [c.listen, c.api] {
        if !matches!(addr, SocketAddr::V4(v4) if v4.ip().is_private() && v4.port() != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a private dispatch address",
            ));
        }
    }
    let tls = cp_rpc::tls::MutualTls::load(
        std::path::Path::new("/etc/boxlite/tls"),
        &format!("{}.runner.{}.internal", c.runner_id, c.environment),
    )?;
    let expires = tokio::time::sleep(
        tls.expires_at()
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    );
    tokio::pin!(expires);
    let expired = || io::Error::other("Runner RPC credentials expired");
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
    c.tuning.apply(&mut settings);
    let transport = cp_rpc::DispatchClient::authenticated(
        c.api,
        settings.rpc.clone(),
        tls.clone(),
        format!("api.{}.internal", settings.environment),
    )?;
    let mut control =
        native::NativeControl::new(transport, &settings.environment, native::IDENTITY.into())?;
    control.telemetry = telemetry;
    let api = Arc::new(control);
    let heartbeat = Arc::new(RedisHeartbeat::connect(&required("RUNNER_REDIS_URL")?).await?);
    let sampler = Arc::new(LinuxSampler::new(
        c.data_dir.clone(),
        c.cgroup_parent.clone(),
    ));
    let local = LocalRuntime::open_for_runner(
        &settings,
        c.data_dir.join("runtime"),
        c.cgroup_parent,
        kernel,
    );
    let runtime = async move { Ok(Arc::new(local.await?) as Arc<dyn InstanceRuntime>) };
    let mut term = signal(SignalKind::terminate())?;
    let runner = tokio::select! {
        result=Runner::register(settings,runtime,api,heartbeat,sampler)=>result?,
        _=term.recv()=>return Ok(()),
        _=&mut expires=>return Err(expired()),
    };
    let server = match runner.listen_tls(c.listen, tls).await {
        Ok(server) => server,
        Err(error) => {
            runner.shutdown().await;
            return Err(error);
        }
    };
    let result = tokio::select! {
        result = runner.run_until_termination(term) => result,
        _ = server.closed() => {
            runner.shutdown().await;
            Err(io::Error::other("Runner RPC listener stopped"))
        }
        _ = expires => {
            runner.shutdown().await;
            Err(expired())
        }
    };
    server.shutdown().await?;
    result.map(|_| ())
}

#[cfg(test)]
#[test]
fn runner_logs_go_to_stdout() {
    const CHILD: &str = "CP_RUNNER_LOG_TEST";
    if std::env::var_os(CHILD).is_some() {
        init_logging(None, None);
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
