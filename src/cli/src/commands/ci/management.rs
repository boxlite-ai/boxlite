//! Read hosted CI management data with the same organization context as CI connect.
use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde::Deserialize;
use tabled::Tabled;

use crate::commands::app::{Api, send};
use crate::formatter::create_table;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Args, Debug)]
pub(super) struct JobArgs {
    /// GitHub Actions job ID.
    #[arg(value_parser = clap::value_parser!(u64).range(1..=MAX_SAFE_INTEGER))]
    job_id: u64,
    /// Repository name, in OWNER/REPO form.
    #[arg(long)]
    repo: String,
}

#[derive(Subcommand, Debug)]
pub(super) enum ConnectionCommand {
    /// List saved GitHub connections.
    List,
    /// Disconnect a GitHub account from this BoxLite organization.
    Remove {
        /// Exact GitHub account or organization name.
        account: String,
    },
}

#[derive(Args, Debug)]
pub(super) struct LimitArgs {
    /// Maximum concurrent CI jobs. Zero pauses new admissions.
    #[arg(value_name = "SLOTS", value_parser = clap::value_parser!(u64).range(0..=MAX_SAFE_INTEGER))]
    slots: Option<u64>,
    /// Inherit the account allowance.
    #[arg(long, conflicts_with = "slots")]
    reset: bool,
}

#[derive(Deserialize, Tabled)]
#[serde(rename_all = "camelCase")]
struct Job {
    #[tabled(rename = "REPOSITORY")]
    repository: String,
    #[tabled(rename = "JOB ID")]
    job_id: u64,
    #[tabled(rename = "RUN ID")]
    run_id: u64,
    #[tabled(rename = "STATUS")]
    status: String,
    #[tabled(rename = "LABELS", display_with = "display_labels")]
    labels: Vec<String>,
    #[tabled(rename = "BOX ID", display_with = "display_box")]
    box_id: Option<String>,
}
fn display_labels(labels: &[String]) -> String {
    labels.join(", ")
}
fn display_box(id: &Option<String>) -> &str {
    id.as_deref().unwrap_or("—")
}

pub(super) async fn job(args: JobArgs, api: &Api) -> anyhow::Result<()> {
    let request = api
        .request(Method::GET, &["ci", "jobs", &args.job_id.to_string()])?
        .query(&[("repo", args.repo)]);
    let job: Job = send(request)
        .await?
        .json()
        .await
        .context("Invalid CI job")?;
    println!("{}", create_table([job]));
    Ok(())
}

#[derive(Deserialize)]
struct CapacityResponse {
    capacity: Capacity,
}

#[derive(Deserialize)]
struct Capacity {
    available: bool,
    used: u64,
    effective_limit: Option<u64>,
}

#[derive(Tabled)]
struct StatusRow {
    #[tabled(rename = "AVAILABLE")]
    available: bool,
    #[tabled(rename = "SLOTS USED")]
    used: u64,
    #[tabled(rename = "SLOTS LIMIT")]
    limit: String,
}

pub(super) fn optional_number(value: &Option<u64>) -> String {
    value.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
}

fn slots_limit(available: bool, limit: Option<u64>) -> String {
    match (available, limit) {
        (false, _) => "—".into(),
        (true, None) => "Unlimited".into(),
        (true, Some(n)) => n.to_string(),
    }
}

pub(super) async fn status(api: &Api) -> anyhow::Result<()> {
    let request = api
        .request(Method::GET, &["ci", "runners"])?
        .query(&[("limit", 1)]);
    let CapacityResponse { capacity } = send(request)
        .await?
        .json()
        .await
        .context("Invalid CI capacity")?;
    println!(
        "{}",
        create_table([StatusRow {
            available: capacity.available,
            used: capacity.used,
            limit: slots_limit(capacity.available, capacity.effective_limit),
        }])
    );
    Ok(())
}

#[derive(Deserialize, Tabled)]
struct Connection {
    #[tabled(skip)]
    binding_id: String,
    #[tabled(rename = "GITHUB ACCOUNT")]
    github_account: String,
    #[tabled(rename = "ACCOUNT TYPE")]
    account_type: String,
    #[tabled(rename = "LISTENER STATUS")]
    listener_status: String,
    #[tabled(rename = "ALLOW PRIVATE REPOSITORIES")]
    allow_private_repositories: bool,
}

#[derive(Deserialize)]
struct Connections {
    connections: Vec<Connection>,
}

pub(super) async fn connection(command: ConnectionCommand, api: &Api) -> anyhow::Result<()> {
    let request = api.request(Method::GET, &["ci", "settings"])?;
    let settings: Connections = send(request)
        .await?
        .json()
        .await
        .context("Invalid CI connections")?;
    let account = match command {
        ConnectionCommand::List => {
            println!("{}", create_table(settings.connections));
            return Ok(());
        }
        ConnectionCommand::Remove { account } => account,
    };
    let mut matches = settings
        .connections
        .iter()
        .filter(|c| c.github_account.eq_ignore_ascii_case(&account));
    let connection = matches
        .next()
        .context("No CI connection matches this account")?;
    if matches.next().is_some() {
        bail!("Multiple CI connections match this account");
    }
    uuid::Uuid::parse_str(&connection.binding_id).context("Invalid CI connection ID")?;
    send(api.request(
        Method::DELETE,
        &["ci", "connections", &connection.binding_id],
    )?)
    .await?;
    println!("Disconnected.");
    Ok(())
}

#[derive(Deserialize)]
struct Limits {
    available: bool,
    max_concurrent_jobs: Option<u64>,
    effective_limit: Option<u64>,
}

#[derive(Tabled)]
struct LimitRow {
    #[tabled(rename = "CONFIGURED LIMIT")]
    configured: String,
    #[tabled(rename = "SLOTS LIMIT")]
    effective: String,
}

pub(super) async fn limit(args: LimitArgs, api: &Api) -> anyhow::Result<()> {
    let path = &["ci", "settings"];
    let request = if args.reset || args.slots.is_some() {
        api.request(Method::PATCH, path)?
            .json(&serde_json::json!({"max_concurrent_jobs": args.slots}))
    } else {
        api.request(Method::GET, path)?
    };
    let limits: Limits = send(request)
        .await?
        .json()
        .await
        .context("Invalid CI limits")?;
    println!(
        "{}",
        create_table([LimitRow {
            configured: optional_number(&limits.max_concurrent_jobs),
            effective: slots_limit(limits.available, limits.effective_limit),
        }])
    );
    Ok(())
}
