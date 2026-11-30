//! Optional views for the selected App and environment.
use super::{Context, send};
use anyhow::Result;
use clap::Args;
use reqwest::Method;
use serde_json::Value;

#[derive(Debug, Args)]
pub struct Views {
    /// Include operational state and recommended actions.
    #[arg(long, conflicts_with_all = ["view", "services", "deployments", "open", "print_url", "email", "path"])]
    details: bool,
    /// Show the Dashboard overview.
    #[arg(long, conflicts_with_all = ["services", "deployments", "open", "print_url", "email", "path"])]
    view: bool,
    /// List the environment's services.
    #[arg(long, conflicts_with_all = ["deployments", "open", "print_url", "email", "path"])]
    services: bool,
    /// List the environment's recent deployments.
    #[arg(long, conflicts_with_all = ["open", "print_url", "email", "path"])]
    deployments: bool,
    /// Maximum number of deployments to show.
    #[arg(long, requires = "deployments")]
    limit: Option<u32>,
    /// Format of the operational details.
    #[arg(long, requires = "details", value_parser = ["json", "markdown"])]
    format: Option<String>,
}

impl Views {
    pub(super) async fn show(&self, ctx: &Context<'_>) -> Result<bool> {
        if !(self.details || self.view || self.services || self.deployments) {
            return Ok(false);
        }
        let app = ctx.app()?;
        let api = ctx.api().await?;
        let request = if self.view {
            api.request(Method::GET, &["apps", app, "view"])?
                .query(&[("env", &ctx.env)])
        } else {
            let leaf = if self.details {
                "context"
            } else if self.services {
                "services"
            } else {
                "deployments"
            };
            api.request(Method::GET, &["apps", app, "envs", &ctx.env, leaf])?
                .query(&[("limit", self.limit)])
        };
        let doc: Value = send(request).await?.json().await?;
        if self.format.as_deref() == Some("markdown") && !ctx.json {
            println!("# {app} / {}\n", ctx.env);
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
        } else {
            ctx.print(&doc)?;
        }
        Ok(true)
    }
}
