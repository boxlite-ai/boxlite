//! Local services receive the environment that the control plane would inject into a release.

use std::{collections::BTreeMap, io::Write, path::Path, process::Stdio, time::Duration};

use anyhow::{Context as _, Result, ensure};
use clap::Args;
use futures::{StreamExt, stream::FuturesUnordered};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
    sync::watch,
};

use super::{Context, Proxy, Shutdown, send};

#[derive(Debug, Args)]
pub struct DevArgs {
    /// Set BOXLITE_DEV_USER for local services.
    #[arg(long = "as", value_name = "EMAIL")]
    user: Option<String>,
    /// Run the manifest's runtime.build commands before starting services.
    #[arg(long)]
    build: bool,
    /// Port for the local owner database connection (0 chooses a free port).
    #[arg(long, default_value_t = 0)]
    db_port: u16,
}

#[derive(Deserialize)]
struct DevEnv {
    env: BTreeMap<String, String>,
    database: Option<Database>,
}
#[derive(Deserialize)]
struct Database {
    name: String,
}
#[derive(Deserialize)]
struct Project {
    runtime: Runtime,
    services: Vec<Service>,
}
#[derive(Deserialize)]
struct Runtime {
    build: Vec<String>,
}
#[derive(Deserialize)]
struct Service {
    name: String,
    port: Option<u16>,
    command: Option<String>,
    #[serde(rename = "static")]
    static_dir: Option<String>,
}

pub(super) async fn execute(args: DevArgs, ctx: &Context<'_>) -> Result<()> {
    let shutdown = Shutdown::new()?;
    let spec = serde_json::from_value(super::super::project::manifest(&ctx.env)?)?;
    let req = ctx.api().await?.request(
        reqwest::Method::GET,
        &["apps", ctx.app()?, "envs", &ctx.env, "dev-env"],
    )?;
    let DevEnv { mut env, database } = send(req).await?.json().await?;
    let proxy = if let Some(db) = database {
        let proxy = Proxy::start(ctx, &db.name, args.db_port, true).await?;
        if !ctx.json {
            println!("DATABASE_URL={} (local proxy)", proxy.database_url);
        }
        env.insert("DATABASE_URL".to_owned(), proxy.database_url.to_string());
        Some(proxy)
    } else {
        None
    };
    if let Some(user) = args.user {
        env.insert("BOXLITE_DEV_USER".to_owned(), user);
    }
    write_dotenv(&env, Path::new(".env.local"))?;
    let (stop, rx) = watch::channel(false);
    let run = async {
        let services = run_project(spec, env, args.build, ctx.json, rx);
        tokio::pin!(services);
        tokio::select! {
            result = &mut services => result,
            signal = shutdown.wait() => {
                signal?;
                stop.send_replace(true);
                services.await
            }
        }
    };
    match proxy {
        Some(proxy) => proxy.run_until(run).await,
        None => run.await,
    }
}

fn write_dotenv(vars: &BTreeMap<String, String>, path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    for (name, value) in vars {
        if value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@?=&%+-".contains(&b))
        {
            writeln!(output, "{name}={value}")?;
        } else {
            writeln!(output, "{name}={}", serde_json::to_string(value)?)?;
        }
    }
    output
        .persist(path)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

async fn run_project(
    spec: Project,
    env: BTreeMap<String, String>,
    build: bool,
    json: bool,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    if build {
        for line in spec.runtime.build {
            if *stop.borrow() {
                return Ok(());
            }
            run_process(
                Command::new("sh").args(["-c", &line]),
                "build",
                &env,
                json,
                stop.clone(),
            )
            .await?;
        }
    }
    let mut services = FuturesUnordered::new();
    for service in spec.services {
        services.push(run_service(service, &env, json, stop.clone()));
    }
    while let Some(result) = services.next().await {
        result?;
    }
    Ok(())
}

async fn run_service(
    service: Service,
    env: &BTreeMap<String, String>,
    json: bool,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    if *stop.borrow() {
        return Ok(());
    }
    if let Some(dir) = service.static_dir {
        let path = Path::new(&dir);
        ensure!(
            path.is_dir(),
            "static directory {dir} is missing (run with --build to build it)"
        );
        let listener = tokio::net::TcpListener::bind((
            std::net::Ipv4Addr::LOCALHOST,
            service.port.unwrap_or(3000),
        ))
        .await?;
        log_line(
            &service.name,
            &format!("Serving {dir} at http://{}", listener.local_addr()?),
            json,
        );
        let files = tower_http::services::ServeDir::new(path);
        let router = axum::Router::new()
            .fallback_service(files)
            .layer(axum::middleware::from_fn(hide_dotfiles));
        axum::serve(listener, router)
            .with_graceful_shutdown(stopped(stop))
            .await?;
        return Ok(());
    }
    let line = service
        .command
        .context("service requires a command or static directory")?;
    let mut command = Command::new("sh");
    command
        .args(["-c", &line])
        .env("BOXLITE_SERVICE", &service.name);
    if let Some(port) = service.port {
        command.env("PORT", port.to_string());
    }
    run_process(&mut command, &service.name, env, json, stop).await
}

async fn hide_dotfiles(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse};
    let path = percent_encoding::percent_decode_str(request.uri().path()).decode_utf8_lossy();
    if path
        .trim_start_matches('/')
        .split('/')
        .enumerate()
        .any(|(i, s)| s.starts_with('.') && !(i == 0 && s == ".well-known"))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|value| *value).await;
}

// Manifest commands may start several processes. Give each command its own group,
// including shell grandchildren, so a failed sibling or interrupt stops them together.
struct ProcessGroup(Pid);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = killpg(self.0, Signal::SIGKILL);
    }
}

async fn run_process(
    command: &mut Command,
    name: &str,
    vars: &BTreeMap<String, String>,
    json: bool,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut child = command
        .envs(vars)
        .env_remove("BOXLITE_API_KEY")
        .env_remove("BOXLITE_APP_PLATFORM_CONNECTION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {name}"))?;
    let group = ProcessGroup(Pid::from_raw(child.id().unwrap() as i32));
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let wait = async {
        let status = tokio::select! {
            status = child.wait() => Some(status?),
            _ = stopped(stop) => {
                let _ = killpg(group.0, Signal::SIGTERM);
                if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                    let _ = killpg(group.0, Signal::SIGKILL);
                    child.wait().await?;
                }
                None
            }
        };
        drop(group); // Background children may still hold the output pipes.
        if let Some(status) = status {
            ensure!(status.success(), "{name} exited with {status}");
        }
        Ok(())
    };
    tokio::try_join!(
        copy_lines(stdout, name, json),
        copy_lines(stderr, name, json),
        wait
    )?;
    Ok(())
}

fn log_line(name: &str, line: &str, json_output: bool) {
    if json_output {
        println!("{}", json!({"source":name,"line":line}));
    } else {
        println!("[{name}] {line}");
    }
}

async fn copy_lines(reader: impl AsyncRead + Unpin, name: &str, json: bool) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut bytes = Vec::new();
    while reader.read_until(b'\n', &mut bytes).await? > 0 {
        log_line(
            name,
            String::from_utf8_lossy(&bytes).trim_end_matches(['\n', '\r']),
            json,
        );
        bytes.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn dotenv_retains_quoted_values_and_is_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".env.local");
        let vars = BTreeMap::from([
            ("GREETING".into(), "hello \"world\"\nnext".into()),
            (
                "DATABASE_URL".into(),
                "postgresql://boxlite@127.0.0.1:3999/db?sslmode=disable".into(),
            ),
        ]);
        write_dotenv(&vars, &path)?;
        let lines = std::fs::read_to_string(&path)?;
        assert!(lines.contains("GREETING=\"hello \\\"world\\\"\\nnext\"\n"));
        assert!(
            lines.contains("DATABASE_URL=postgresql://boxlite@127.0.0.1:3999/db?sslmode=disable\n")
        );
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[tokio::test]
    async fn stopping_dev_terminates_the_service_grandchild() -> Result<()> {
        // The shell reports the PID of the background process actually running the service.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("service.pid");
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path())
            .args(["-c", "sleep 60 & echo $! >service.pid; wait"]);
        let (tx, rx) = watch::channel(false);
        let vars = BTreeMap::new();
        let process = run_process(&mut cmd, "web", &vars, true, rx);
        let stop = async {
            let pid = loop {
                if let Ok(contents) = std::fs::read_to_string(&path)
                    && let Ok(pid) = contents.trim().parse::<i32>()
                {
                    break Pid::from_raw(pid);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            tx.send_replace(true);
            while nix::sys::signal::kill(pid, None).is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(process, stop)
        })
        .await??;
        Ok(())
    }
}
