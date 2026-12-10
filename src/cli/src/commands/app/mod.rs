//! Hosted applications in the selected BoxLite organization.
#[macro_use]
mod output;

mod client;
mod diagnostics;
mod inspect;
mod local;
mod manage;
mod operations;
mod project;
mod workload;

use anyhow::Result;
use clap::{Args, Subcommand};
pub use client::{Api, send};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io, path::Path};
use tokio::sync::OnceCell;

#[derive(Debug, Args)]
pub struct AppArgs {
    /// Select an App (defaults to this project's link).
    #[arg(long, global = true)]
    pub app: Option<String>,
    /// Select an environment (defaults to the linked environment, then main).
    #[arg(long, global = true)]
    pub env: Option<String>,
    /// Emit machine-readable JSON. Streaming commands emit NDJSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Confirm the described operation.
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,
    #[command(subcommand)]
    pub command: AppCommand,
}

#[derive(Debug, Subcommand)]
pub enum AppCommand {
    /// Send an HTTP request to the selected environment's running App.
    #[command(visible_alias = "curl")]
    Request(workload::Request),
    /// Open the App with a one-time sign-in link.
    #[command(hide = true)]
    Open(workload::Open),
    #[command(flatten)]
    Project(project::ProjectCommand),
    #[command(flatten)]
    Manage(manage::ManageCommand),
    #[command(flatten)]
    Local(local::LocalCommand),
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Link {
    pub app: String,
    pub env: String,
    #[serde(default)]
    pub api_url: String,
    #[serde(default)]
    pub base_version: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub base_versions: BTreeMap<String, u64>,
}

pub struct Context<'a> {
    global: &'a crate::cli::GlobalFlags,
    pub link: Option<Link>,
    selected: Option<String>,
    fallback_app: Option<String>,
    pub env: String,
    pub explicit_env: bool,
    pub json: bool,
    pub yes: bool,
    api: OnceCell<Api>,
}
impl<'a> Context<'a> {
    fn new(
        global: &'a crate::cli::GlobalFlags,
        app: Option<String>,
        env: Option<String>,
        json: bool,
        yes: bool,
    ) -> Result<Self> {
        let link: Option<Link> = match fs::read(Path::new(".boxlite/link.json")) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|error| {
                failure(
                    "invalid_link",
                    format!("invalid .boxlite/link.json: {error}"),
                    "delete .boxlite/link.json and run `boxlite app init --app <name>`",
                )
            })?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let explicit_env = env.is_some();
        let env = env
            .or_else(|| link.as_ref().map(|l| l.env.clone()))
            .unwrap_or_else(|| "main".to_owned());
        Ok(Self {
            global,
            link,
            env,
            explicit_env,
            json,
            yes,
            selected: app,
            fallback_app: std::env::var("BOXLITE_APP").ok(),
            api: OnceCell::new(),
        })
    }
    pub fn target<'b>(&'b self, positional: Option<&'b str>) -> Result<&'b str> {
        let explicit = self.selected.as_deref();
        if positional.zip(explicit).is_some_and(|(a, b)| a != b) {
            anyhow::bail!("positional App conflicts with --app")
        }
        let selected = positional.or(explicit);
        let linked = self.link.as_ref().map(|l| l.app.as_str());
        if selected.zip(linked).is_some_and(|(a, b)| a != b) {
            return Err(failure(
                "invalid_link",
                "this directory is linked to another App",
                "use the selected App's project directory",
            ));
        }
        selected
            .or(linked)
            .or(self.fallback_app.as_deref())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                failure(
                    "not_linked",
                    "no App is selected",
                    "pass --app <name> or link the project with `boxlite app init --app <name>`",
                )
            })
    }
    pub fn app(&self) -> Result<&str> {
        self.target(None)
    }
    pub async fn api(&self) -> Result<&Api> {
        self.api
            .get_or_try_init(|| Api::connect(self.global, self.link.as_ref()))
            .await
    }
    pub fn print(&self, v: &Value) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string(v)?);
        } else {
            println!("{}", serde_json::to_string_pretty(v)?);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Failure(Value);
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0["code"] == "insufficient_balance" {
            f.write_str("insufficient_balance: ")?;
        }
        f.write_str(self.0["message"].as_str().unwrap_or("App operation failed"))
    }
}
impl std::error::Error for Failure {}
pub fn detailed_failure(body: Value) -> anyhow::Error {
    Failure(body).into()
}
pub fn failure(code: &str, message: impl Into<String>, next: impl Into<String>) -> anyhow::Error {
    detailed_failure(json!({"code":code,"message":message.into(),"next":next.into()}))
}
pub(crate) fn report_usage(diagnostic: &str, json_output: bool) {
    if json_output {
        let first = diagnostic.lines().next().unwrap_or("invalid App command");
        report(
            failure(
                "usage",
                first.trim_start_matches("error: "),
                "see boxlite app --help",
            ),
            true,
        );
    } else {
        eprint!("{diagnostic}");
    }
}
pub fn report(error: anyhow::Error, json_output: bool) -> i32 {
    let body=error.downcast_ref::<Failure>().map(|e| e.0.clone()).unwrap_or_else(||json!({"code":"usage","message":format!("{error:#}"),"next":"see boxlite app --help"}));
    let exit = match body["code"].as_str().unwrap_or("") {
        "unauthenticated" => 2,
        "not_found_app" | "not_found_env" => 3,
        "not_found" => 4,
        "forbidden" | "write_requires_flag" => 5,
        "unavailable" | "rate_limited" => 6,
        "invalid_manifest" => 7,
        "deploy_failed" => 8,
        "stale_base" => 9,
        "confirmation_required" => 10,
        _ => 1,
    };
    if json_output {
        eprintln!("{}", json!({"error":body}));
    } else {
        eprintln!("{error:#}");
        if let Some(s) = body["next"].as_str() {
            eprintln!("{s}");
        }
    }
    exit
}
pub async fn execute(args: AppArgs, global: &crate::cli::GlobalFlags) -> Result<()> {
    let ctx = Context::new(global, args.app, args.env, args.json, args.yes)?;
    match args.command {
        AppCommand::Project(cmd) => project::execute(cmd, &ctx).await,
        AppCommand::Manage(cmd) => manage::execute(cmd, &ctx).await,
        AppCommand::Request(request) => workload::request(&ctx, request).await,
        AppCommand::Open(open) => workload::open(&ctx, open).await,
        AppCommand::Local(cmd) => local::execute(cmd, &ctx).await,
    }
}

impl AppArgs {
    pub fn local_only(&self) -> bool {
        match &self.command {
            AppCommand::Project(project::ProjectCommand::Deploy(opts)) => opts.local_only(),
            AppCommand::Local(local::LocalCommand::Psql(opts)) => opts.migration.is_some(),
            AppCommand::Manage(cmd) => cmd.local_only(),
            _ => false,
        }
    }
}
