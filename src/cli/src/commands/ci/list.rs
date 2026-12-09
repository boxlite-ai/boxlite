//! Read the same organization-scoped runner inventory as the Dashboard.
use std::io::Write;

use anyhow::Context;
use chrono::{DateTime, Utc};
use clap::Args;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tabled::Tabled;

use crate::cli::GlobalFlags;
use crate::commands::app::{Api, send};
use crate::formatter::{self, OutputFormat};

#[derive(Args, Debug)]
pub(super) struct ListArgs {
    /// Page number, starting at 1.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    page: u32,
    /// Runners per page (1–200).
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u16).range(1..=200))]
    limit: u16,
    /// Output format.
    #[arg(long, value_enum, default_value = "table")]
    format: OutputFormat,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunnerPage {
    items: Vec<Runner>,
    page: u64,
    total_pages: u64,
    total: u64,
}

#[derive(Deserialize, Serialize, Tabled)]
#[serde(rename_all = "camelCase")]
struct Runner {
    #[tabled(rename = "NAME")]
    name: String,
    #[tabled(rename = "BOX ID")]
    id: String,
    #[tabled(rename = "GITHUB RUN", display_with = "display_run")]
    github_run: Option<GitHubRun>,
    #[tabled(rename = "STATUS")]
    state: String,
    #[tabled(rename = "CREATED", display_with = "display_created")]
    created_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize)]
struct GitHubRun {
    repository: String,
    id: u64,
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

pub(super) async fn execute(args: ListArgs, global: &GlobalFlags) -> anyhow::Result<()> {
    let api =
        Api::connect_with_base(global, None, async |options| super::context_base(&options)).await?;
    super::validate_ci_url(&api.base)?;
    let request = api
        .request(Method::GET, &["ci", "runners"])?
        .query(&[("page", args.page), ("limit", u32::from(args.limit))]);
    let inventory: RunnerPage = send(request)
        .await?
        .json()
        .await
        .context("Invalid CI runner inventory")?;
    formatter::print_output(
        &mut std::io::stdout().lock(),
        &inventory,
        args.format,
        |out, page| {
            writeln!(out, "{}", formatter::create_table(&page.items))?;
            if page.total_pages > 1 {
                writeln!(
                    out,
                    "Page {} of {} ({} runners)",
                    page.page, page.total_pages, page.total
                )?;
            }
            Ok(())
        },
    )
}
