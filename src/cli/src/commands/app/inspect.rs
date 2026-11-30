//! Read application views and inspect the available commands offline.
use super::{Context, send};
use anyhow::{Context as _, Result, bail};
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf};

#[derive(Debug, Subcommand)]
pub enum InspectCommand {
    /// Read help for an App command offline.
    Docs {
        #[arg(value_name = "COMMAND")]
        words: Vec<String>,
    },
    /// Fetch the current environment's state and recommendations.
    Context {
        #[arg(long,default_value="json",value_parser=["json","markdown"])]
        format: String,
    },
    /// Show the current Dashboard overview.
    View,
    /// List services in the environment.
    Services,
    /// List volumes in the environment.
    Volumes,
    /// List scheduled jobs.
    Schedules,
    /// Show the App activity history.
    Activity {
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Retrieve the latest preview image.
    Preview {
        #[arg(short, long, default_value = "-")]
        output: PathBuf,
        #[arg(long)]
        refresh: bool,
    },
    /// List recent deployments.
    Deployments {
        #[arg(long)]
        limit: Option<u32>,
    },
}

pub async fn execute(cmd: InspectCommand, ctx: &Context<'_>) -> Result<()> {
    if let InspectCommand::Docs { words } = cmd {
        let mut root = crate::cli::command();
        root.build();
        let mut cmd = root.find_subcommand("app").unwrap().clone();
        for word in words
            .iter()
            .skip(usize::from(words.first().is_some_and(|s| s == "reference")))
        {
            cmd = cmd
                .find_subcommand(word)
                .with_context(|| format!("no App command named {word}"))?
                .clone();
        }
        let help = cmd.render_long_help().to_string();
        if ctx.json {
            return ctx.print(&json!({"topic":"reference","markdown":help}));
        }
        println!("{help}");
        return Ok(());
    }
    let name = ctx.app()?;
    let api = ctx.api().await?;
    let path = |leaf| api.request(Method::GET, &["apps", name, "envs", &ctx.env, leaf]);
    let request = match cmd {
        InspectCommand::Docs { .. } => unreachable!(),
        InspectCommand::Activity { limit } => api
            .request(Method::GET, &["apps", name, "activity"])?
            .query(&[("limit", limit)]),
        InspectCommand::View => api
            .request(Method::GET, &["apps", name, "view"])?
            .query(&[("env", &ctx.env)]),
        InspectCommand::Services => path("services")?,
        InspectCommand::Volumes => path("volumes")?,
        InspectCommand::Schedules => path("schedules")?,
        InspectCommand::Deployments { limit } => path("deployments")?.query(&[("limit", limit)]),
        InspectCommand::Context { format } => {
            let doc = send(path("context")?).await?.json::<Value>().await?;
            if format == "markdown" && !ctx.json {
                println!("# {} / {}\n", name, ctx.env);
                if let Some(actions) = doc["next_actions"].as_array() {
                    for action in actions {
                        println!(
                            "- {}: {}",
                            action["title"].as_str().unwrap_or(""),
                            action["fix"].as_str().unwrap_or("")
                        );
                    }
                }
                println!("\n```json\n{}\n```", serde_json::to_string_pretty(&doc)?);
                return Ok(());
            }
            return ctx.print(&doc);
        }
        InspectCommand::Preview { output, refresh } => {
            if refresh && output.to_str() != Some("-") {
                bail!("choose an output after capturing the preview");
            }
            let req = api
                .request(
                    if refresh { Method::POST } else { Method::GET },
                    &["apps", name, "preview"],
                )?
                .query(&[("env", &ctx.env)]);
            if refresh {
                return ctx.print(&send(req).await?.json().await?);
            }
            let mut response = send(req).await?;
            let mut out: Box<dyn Write> = if output.to_str() == Some("-") {
                Box::new(std::io::stdout().lock())
            } else {
                Box::new(std::fs::File::create(&output)?)
            };
            while let Some(bytes) = response.chunk().await? {
                out.write_all(&bytes)?;
            }
            return Ok(());
        }
    };
    ctx.print(&send(request).await?.json().await?)
}
