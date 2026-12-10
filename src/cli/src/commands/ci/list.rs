//! List Boxes from the hosted CI inventory in the ordinary Box list format.
use std::collections::HashSet;
use std::io::Write;

use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use clap::Args;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tabled::Tabled;

use crate::commands::app::{Api, send};
use crate::formatter::{self, OutputFormat};

#[derive(Args, Debug)]
pub(super) struct ListArgs {
    /// Show all CI Boxes (default just shows running).
    #[arg(short, long)]
    all: bool,
    /// Only show IDs.
    #[arg(short, long, conflicts_with = "format")]
    quiet: bool,
    /// Output format.
    #[arg(long, value_enum, default_value = "table")]
    format: OutputFormat,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunnerPage {
    items: Vec<Runner>,
    page: u64,
    total_pages: u64,
}

#[derive(Deserialize, Serialize, Tabled)]
#[serde(rename_all = "camelCase")]
struct Runner {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "IMAGE", display_with = "display_image")]
    image: Option<String>,
    #[tabled(rename = "STATUS")]
    state: String,
    #[tabled(rename = "CREATED", display_with = "display_created")]
    created_at: Option<DateTime<Utc>>,
    #[tabled(rename = "NAMES")]
    name: String,
    #[tabled(rename = "GITHUB RUN", display_with = "display_run")]
    github_run: Option<GitHubRun>,
    #[tabled(rename = "JOB ID", display_with = "super::management::optional_number")]
    job_id: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct GitHubRun {
    repository: String,
    id: u64,
}

fn display_image(image: &Option<String>) -> &str {
    image.as_deref().unwrap_or("—")
}
fn display_run(run: &Option<GitHubRun>) -> String {
    run.as_ref()
        .map(|run| format!("{}:{}", run.repository, run.id))
        .unwrap_or_else(|| "—".into())
}
fn display_created(created: &Option<DateTime<Utc>>) -> String {
    created
        .as_ref()
        .map(formatter::format_time)
        .unwrap_or_else(|| "—".into())
}

pub(super) async fn execute(args: ListArgs, api: &Api) -> anyhow::Result<()> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut page = 1;
    let mut last_page = u64::MAX;
    loop {
        let request = api
            .request(Method::GET, &["ci", "runners"])?
            .query(&[("page", page), ("limit", 200)]);
        let inventory: RunnerPage = send(request)
            .await?
            .json()
            .await
            .context("Invalid CI runner inventory")?;
        ensure!(inventory.page == page, "Unexpected CI inventory page");
        last_page = last_page.min(inventory.total_pages);
        for row in inventory.items {
            if (args.all || row.state == "started") && seen.insert(row.id.clone()) {
                rows.push(row);
            }
        }
        if page >= last_page {
            break;
        }
        page += 1;
    }
    let mut out = std::io::stdout().lock();
    if args.quiet {
        for row in rows {
            writeln!(out, "{}", row.id)?;
        }
        return Ok(());
    }
    formatter::print_output(&mut out, &rows, args.format, |out, rows| {
        writeln!(out, "{}", formatter::create_table(rows))?;
        Ok(())
    })
}
