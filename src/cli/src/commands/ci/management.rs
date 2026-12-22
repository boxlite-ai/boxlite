//! Read hosted CI management data with the same organization context as CI connect.
use std::collections::HashSet;
use std::io::Write;

use anyhow::{Context, ensure};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tabled::Tabled;

use crate::commands::app::{Api, send};
use crate::formatter::{OutputFormat, create_table, print_output};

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

#[derive(Subcommand, Debug)]
pub(super) enum RepoCommand {
    /// List GitHub App repositories by connected account.
    #[command(visible_alias = "ls")]
    List {
        /// Only query this GitHub account or organization.
        #[arg(long)]
        account: Option<String>,
        /// Print one OWNER/REPO per line.
        #[arg(short, long, conflicts_with = "format")]
        quiet: bool,
        /// Output format.
        #[arg(long, value_enum, default_value = "table")]
        format: OutputFormat,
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

impl Connections {
    async fn load(api: &Api) -> anyhow::Result<Self> {
        send(api.request(Method::GET, &["ci", "settings"])?)
            .await?
            .json()
            .await
            .context("Invalid CI connections")
    }

    fn named(&self, account: &str) -> anyhow::Result<&Connection> {
        let mut matches = self
            .connections
            .iter()
            .filter(|c| c.github_account.eq_ignore_ascii_case(account));
        let connection = matches
            .next()
            .context("No CI connection matches this account")?;
        ensure!(
            matches.next().is_none(),
            "Multiple CI connections match this account"
        );
        Ok(connection)
    }
}

impl Connection {
    fn id(&self) -> anyhow::Result<&str> {
        uuid::Uuid::parse_str(&self.binding_id).context("Invalid CI connection ID")?;
        Ok(&self.binding_id)
    }
}

pub(super) async fn connection(command: ConnectionCommand, api: &Api) -> anyhow::Result<()> {
    let settings = Connections::load(api).await?;
    let account = match command {
        ConnectionCommand::List => {
            println!("{}", create_table(settings.connections));
            return Ok(());
        }
        ConnectionCommand::Remove { account } => account,
    };
    let id = settings.named(&account)?.id()?;
    // A replay could cancel a new authorization started after the first disconnect committed.
    api.delete_once(&["ci", "connections", id]).await?;
    println!("Disconnected.");
    Ok(())
}

#[derive(Deserialize)]
struct RepositoryPage {
    page: u64,
    next_page: Option<u64>,
    repositories: Vec<Repository>,
}

#[derive(Deserialize)]
struct Repository {
    id: u64,
    name: String,
}

#[derive(Serialize, Tabled)]
struct RepoRow<'a> {
    #[tabled(rename = "GITHUB ACCOUNT")]
    github_account: &'a str,
    #[tabled(rename = "ACCOUNT TYPE")]
    account_type: &'a str,
    #[tabled(rename = "REPOSITORIES", display_with = "display_repositories")]
    repositories: Vec<String>,
}

fn display_repositories(names: &[String]) -> String {
    if names.is_empty() {
        "—".into()
    } else {
        names.join("\n")
    }
}

async fn repositories(api: &Api, connection: &Connection) -> anyhow::Result<Vec<String>> {
    let path = ["ci", "connections", connection.id()?, "repositories"];
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut page = 1;
    loop {
        let request = api
            .request(Method::GET, &path)?
            .query(&[("page", page), ("limit", 100)]);
        let result: RepositoryPage = send(request)
            .await?
            .json()
            .await
            .context("Invalid CI repository page")?;
        ensure!(result.page == page, "Unexpected CI repository page");
        for repo in result.repositories {
            if seen.insert(repo.id) {
                names.push(repo.name);
            }
        }
        let Some(next) = result.next_page else { break };
        ensure!(next == page + 1, "Unexpected next CI repository page");
        page = next;
    }
    Ok(names)
}

pub(super) async fn repo(command: RepoCommand, api: &Api) -> anyhow::Result<()> {
    let RepoCommand::List {
        account,
        quiet,
        format,
    } = command;
    let settings = Connections::load(api).await?;
    let selected = match account {
        Some(account) => std::slice::from_ref(settings.named(&account)?),
        None => &settings.connections,
    };
    let mut rows = Vec::new();
    for connection in selected {
        rows.push(RepoRow {
            github_account: &connection.github_account,
            account_type: &connection.account_type,
            repositories: repositories(api, connection).await?,
        });
    }
    let mut out = std::io::stdout().lock();
    if quiet {
        for row in rows {
            for name in row.repositories {
                writeln!(out, "{}/{name}", row.github_account)?;
            }
        }
        return Ok(());
    }
    print_output(&mut out, &rows, format, |out, rows| {
        writeln!(out, "{}", create_table(rows))?;
        Ok(())
    })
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
