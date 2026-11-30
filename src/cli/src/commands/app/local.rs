//! Run a local App or connect local PostgreSQL tools to its hosted database.

mod dev;
mod proxy;

use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::{Context, failure, send};
use proxy::Proxy;

#[derive(Debug, Subcommand)]
pub enum LocalCommand {
    /// Run the project's services locally with the selected environment.
    Dev(dev::DevArgs),
    /// Open psql or a local PostgreSQL port for an ORM.
    Psql(PsqlArgs),
}

#[derive(Debug, Args)]
pub struct PsqlArgs {
    /// Create the next numbered SQL migration locally.
    #[arg(long, value_name="NAME", conflicts_with_all=["proxy","args","command","query","file","port","write"])]
    pub(super) migration: Option<String>,
    /// Execute SQL through the hosted API. Use - to read stdin.
    #[arg(long, conflicts_with_all=["proxy","args","command","file","port"])]
    query: Option<String>,
    /// Show the execution plan for --query.
    #[arg(long, requires = "query")]
    explain: bool,
    /// Print the local database URL and serve connections from ORMs and other clients.
    #[arg(long, conflicts_with_all = ["args", "command", "file"])]
    proxy: bool,
    /// Local PostgreSQL port (default: free port, or 5432 with --proxy).
    #[arg(long)]
    port: Option<u16>,
    /// Connect as the database owner.
    #[arg(long)]
    write: bool,
    /// Pass a command to psql.
    #[arg(short, long)]
    command: Option<String>,
    /// Pass a SQL file to psql.
    #[arg(short, long)]
    file: Option<PathBuf>,
    /// Additional psql arguments following --.
    #[arg(last = true)]
    args: Vec<OsString>,
}

pub async fn execute(cmd: LocalCommand, ctx: &Context<'_>) -> Result<()> {
    match cmd {
        LocalCommand::Dev(args) => dev::execute(args, ctx).await,
        LocalCommand::Psql(PsqlArgs {
            migration: Some(name),
            ..
        }) => migration(&name, ctx),
        LocalCommand::Psql(PsqlArgs {
            query: Some(query),
            write,
            explain,
            ..
        }) => sql(query, write, explain, ctx).await,
        LocalCommand::Psql(args) => psql(args, ctx).await,
    }
}

pub(super) struct Shutdown {
    interrupt: Signal,
    terminate: Signal,
}

impl Shutdown {
    fn new() -> Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }
    async fn wait(mut self) -> Result<()> {
        tokio::select! { _ = self.interrupt.recv() => (), _ = self.terminate.recv() => () }
        Ok(())
    }
}

async fn database_proxy(ctx: &Context<'_>, port: u16, write: bool) -> Result<Proxy> {
    #[derive(Deserialize)]
    struct Info {
        database: Option<String>,
    }
    let info = send(
        ctx.api()
            .await?
            .request(Method::GET, &["apps", ctx.app()?, "envs", &ctx.env, "db"])?,
    )
    .await?
    .json::<Info>()
    .await?;
    let name = info.database.ok_or_else(|| {
        failure(
            "not_found",
            format!("No database in environment {}", ctx.env),
            "Configure [database] in boxlite.toml and run boxlite app deploy.",
        )
    })?;
    Proxy::start(ctx, &name, port, write).await
}

async fn serve(proxy: Proxy, ctx: &Context<'_>, write: bool, shutdown: Shutdown) -> Result<()> {
    if ctx.json {
        println!(
            "{}",
            json!({"event":"listening", "app":ctx.app()?, "env":ctx.env, "host":"127.0.0.1",
            "port":proxy.database_url.port().unwrap(), "role":if write {"owner"} else {"reader"},
            "database_url":proxy.database_url.as_str()})
        );
    } else {
        println!("DATABASE_URL={}", proxy.database_url);
    }
    std::io::stdout().flush()?;
    proxy.run_until(shutdown.wait()).await
}

async fn psql(args: PsqlArgs, ctx: &Context<'_>) -> Result<()> {
    let mut shutdown = Shutdown::new()?;
    let port = args.port.unwrap_or(if args.proxy { 5432 } else { 0 });
    let proxy = database_proxy(ctx, port, args.write).await?;
    if args.proxy {
        return serve(proxy, ctx, args.write, shutdown).await;
    }
    let mut command = tokio::process::Command::new("psql");
    if let Some(query) = args.command {
        command.arg("-c").arg(query);
    }
    if let Some(file) = args.file {
        command.arg("-f").arg(file);
    }
    let mut child = command
        .args(args.args)
        .arg("--dbname")
        .arg(proxy.database_url.as_str())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("start psql (install the PostgreSQL client to open a session)")?;
    proxy
        .run_until(async {
            // psql owns terminal Ctrl-C and can cancel a query over a second tunnel connection.
            tokio::select! {
                status = child.wait() => ensure!(status?.success(), "psql exited unsuccessfully"),
                _ = shutdown.terminate.recv() => child.kill().await?,
            }
            Ok(())
        })
        .await
}

async fn sql(mut query: String, write: bool, explain: bool, ctx: &Context<'_>) -> Result<()> {
    if query == "-" {
        query.clear();
        std::io::stdin().read_to_string(&mut query)?;
    }
    ensure!(!query.trim().is_empty(), "SQL query is empty");
    let req = ctx.api().await?.request(
        Method::POST,
        &["apps", ctx.app()?, "envs", &ctx.env, "db", "sql"],
    )?;
    let result: Value = send(req.json(&json!({"query":query,"write":write,"explain":explain})))
        .await?
        .json()
        .await?;
    if ctx.json {
        return ctx.print(&result);
    }
    if let Some(columns) = result["columns"].as_array().filter(|c| !c.is_empty()) {
        let mut table = comfy_table::Table::new();
        table.set_header(columns.iter().filter_map(Value::as_str));
        for row in result["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_array)
        {
            table.add_row(row.iter().map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            }));
        }
        println!("{table}");
    }
    println!(
        "{} rows{}",
        result["row_count"],
        if result["truncated"] == true {
            " (truncated)"
        } else {
            ""
        }
    );
    Ok(())
}

fn migration(name: &str, ctx: &Context<'_>) -> Result<()> {
    let spec = super::project::manifest(&ctx.env)?;
    let dir = spec["database"]["migrations"]
        .as_str()
        .ok_or_else(|| anyhow!("add [database] to boxlite.toml"))?;
    let slug = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase();
    ensure!(!slug.is_empty(), "supply a name for the migration");
    let dir = PathBuf::from(dir);
    fs::create_dir_all(&dir)?;
    let mut number = 0u64;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?.file_name();
        let Some((prefix, _)) = entry
            .to_str()
            .filter(|s| s.ends_with(".sql"))
            .and_then(|s| s.split_once('_'))
        else {
            continue;
        };
        if let Ok(n) = prefix.parse::<u64>() {
            number = number.max(n);
        }
    }
    let next = number
        .checked_add(1)
        .context("migration number out of range")?;
    let path = dir.join(format!("{next:04}_{slug}.sql"));
    let mut file = fs::File::create_new(&path)?;
    let content = format!("-- {slug}\n");
    file.write_all(content.as_bytes())?;
    ctx.print(&json!({"file":path, "sha256":format!("{:x}", Sha256::digest(content.as_bytes()))}))
}
