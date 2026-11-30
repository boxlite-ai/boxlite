//! Filter stored logs and follow the environment's live log feed.

use anyhow::{Context as _, Result};
use clap::{Args, ValueEnum};
use regex::{Regex, RegexBuilder};
use reqwest::Method;
use serde_json::Value;

use super::{Context, dashboard_request, env_request, request_json, send};
use crate::commands::app::failure;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Args)]
pub struct Logs {
    /// Include Dashboard request history.
    #[arg(long, conflicts_with_all = ["source", "level", "until", "grep", "follow", "box_logs"])]
    dashboard: bool,
    /// Read the supervisor's own log buffer.
    #[arg(long = "box", conflicts_with_all = ["level", "since", "until", "grep", "deployment", "follow"])]
    box_logs: bool,
    /// Service name or log source.
    #[arg(long)]
    source: Option<String>,
    /// Minimum log severity.
    #[arg(long, value_enum)]
    level: Option<Level>,
    /// Start time (duration such as 10m, or ISO timestamp).
    #[arg(long)]
    since: Option<String>,
    /// End time (duration or ISO timestamp).
    #[arg(long, conflicts_with = "follow")]
    until: Option<String>,
    /// Case-insensitive regular expression for the log message.
    #[arg(long, value_name = "REGEX")]
    grep: Option<String>,
    /// Only lines belonging to this deployment.
    #[arg(long)]
    deployment: Option<u64>,
    /// Maximum number of log lines.
    #[arg(long)]
    limit: Option<usize>,
    /// Stream lines as they arrive (NDJSON with --json).
    #[arg(long)]
    follow: bool,
}

impl Logs {
    fn matches(&self, line: &Value, pattern: Option<&Regex>) -> bool {
        let level = line["level"].as_str();
        let severity = match self.level {
            Some(Level::Error) => level == Some("error"),
            Some(Level::Warn) => matches!(level, Some("warning" | "warn" | "error")),
            _ => true,
        };
        severity
            && self
                .deployment
                .is_none_or(|n| line["deployment"].as_u64() == Some(n))
            && pattern.is_none_or(|re| re.is_match(line["line"].as_str().unwrap_or_default()))
    }
}

fn print_line(line: &Value) {
    println!(
        "{}  {:7} {}{}",
        line["ts"].as_str().unwrap_or(""),
        line["source"].as_str().unwrap_or(""),
        if line["level"] == "error" { "! " } else { "" },
        line["line"].as_str().unwrap_or("")
    );
}

pub async fn run(ctx: &Context<'_>, args: Logs) -> Result<()> {
    let regex = args
        .grep
        .as_deref()
        .map(|s| RegexBuilder::new(s).case_insensitive(true).build())
        .transpose()
        .map_err(|e| {
            failure(
                "usage",
                format!("invalid --grep expression: {e}"),
                "use a valid regular expression",
            )
        })?;
    let search = !args.follow
        && (args.level.is_some()
            || args.until.is_some()
            || args.deployment.is_some()
            || regex.is_some());
    let mut request = if args.dashboard {
        dashboard_request(ctx, Method::GET, "logs").await?
    } else if search {
        ctx.api().await?.request(
            Method::GET,
            &["apps", ctx.app()?, "envs", &ctx.env, "logs", "search"],
        )?
    } else {
        env_request(ctx, Method::GET, "logs").await?
    };
    let limit = args.limit.unwrap_or(200);
    let fetch = if search && regex.is_some() {
        Some(5000)
    } else if search {
        Some(limit)
    } else {
        args.limit
    };
    if let Some(n) = fetch {
        request = request.query(&[("limit", n)]);
    }
    for (name, value) in [
        ("source", &args.source),
        ("since", &args.since),
        ("until", &args.until),
    ] {
        if let Some(s) = value {
            request = request.query(&[(name, s)]);
        }
    }
    if !args.follow {
        if let Some(d) = args.deployment {
            request = request.query(&[("deployment", d)]);
        }
        if let Some(level) = args.level {
            let value = match level {
                Level::Error => "error",
                Level::Warn => "warn",
                Level::Info => "info",
            };
            request = request.query(&[("level", value)]);
        }
    }
    if args.box_logs || args.dashboard {
        if args.box_logs {
            request = request.query(&[("box", "1")]);
        }
        return ctx.print(&request_json(request).await?);
    }
    if args.follow {
        let response = send(
            request
                .query(&[("follow", "1")])
                .header("accept", "text/event-stream"),
        )
        .await?;
        return follow(ctx, response, &args, regex.as_ref()).await;
    }
    let records = request_json(request).await?;
    let records = records
        .as_array()
        .or_else(|| records["lines"].as_array())
        .or_else(|| records["logs"].as_array())
        .context("expected an array of log lines")?;
    let mut lines: Vec<_> = records
        .iter()
        .filter(|line| args.matches(line, regex.as_ref()))
        .cloned()
        .collect();
    lines.drain(..lines.len().saturating_sub(limit));
    if ctx.json {
        return ctx.print(&Value::Array(lines));
    }
    if lines.is_empty() {
        println!("no matching log lines");
    }
    for line in &lines {
        print_line(line);
    }
    Ok(())
}

async fn follow(
    ctx: &Context<'_>,
    response: reqwest::Response,
    args: &Logs,
    regex: Option<&Regex>,
) -> Result<()> {
    let stream = crate::commands::app::project::events(response, |name, _id, data| {
        if name == "log" {
            let line: Value = serde_json::from_str(data).context("invalid log event")?;
            if args.matches(&line, regex) {
                if ctx.json {
                    println!("{}", serde_json::to_string(&line)?);
                } else {
                    print_line(&line);
                }
            }
        }
        Ok(true)
    });
    tokio::select! {
        result = stream => result,
        result = tokio::signal::ctrl_c() => Ok(result?),
    }
}
