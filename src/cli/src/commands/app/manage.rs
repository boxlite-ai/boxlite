//! Hosted App lifecycle and environment configuration.

use std::io::{self, IsTerminal, Write};

use anyhow::{Context as _, Result};
use clap::Subcommand;
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

use super::{Context, detailed_failure, send};

mod logs;
mod vars;

/// Hosted App administration.
#[derive(Debug, Subcommand)]
pub enum ManageCommand {
    /// List Apps in the organization.
    #[command(visible_alias = "ls")]
    List {
        /// List Apps in the recycle bin.
        #[arg(long)]
        deleted: bool,
    },
    /// Show environments, URLs and latest deployments.
    Status {
        /// Open the App through a short-lived, one-time sign-in link.
        #[arg(long)]
        open: bool,
        #[command(flatten)]
        browser: super::workload::Open,
        #[command(flatten)]
        views: super::inspect::Views,
        /// Diagnose the local project and deployed environment.
        #[arg(long, conflicts_with_all=["view","services","details","deployments","open","print_url","email","path"])]
        diagnostics: bool,
    },
    /// Show or follow environment logs.
    Logs(logs::Logs),
    /// Switch back to a previous deployment's release.
    Rollback {
        #[arg(value_name = "DEPLOYMENT", required_unless_present_any = ["snapshot", "to"], value_parser = clap::value_parser!(u64).range(1..))]
        number: Option<u64>,
        /// Restore only the environment's database to a saved snapshot.
        #[arg(long, conflicts_with_all = ["number","to","with_database","message","idempotency_key"])]
        snapshot: Option<String>,
        /// Restore only the database to this RFC 3339 timestamp.
        #[arg(long, conflicts_with_all = ["number","with_database","message","idempotency_key"])]
        to: Option<chrono::DateTime<chrono::FixedOffset>>,
        #[arg(short, long)]
        message: Option<String>,
        /// Reuse a previous rollback request.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Restore the database as well. Requires confirmation.
        #[arg(long)]
        with_database: bool,
    },
    /// Move an App to the recycle bin, or delete one environment with --env.
    Delete {
        name: Option<String>,
        /// Permanently purge an App already in the recycle bin.
        #[arg(long)]
        permanent: bool,
    },
    /// Restore an App from the recycle bin.
    Restore { name: Option<String> },
    /// Manage environment variables and secret references.
    #[command(subcommand)]
    Vars(vars::Vars),
}

impl ManageCommand {
    pub(super) fn local_only(&self) -> bool {
        matches!(
            self,
            Self::Vars(
                vars::Vars::Set {
                    secret: false,
                    online: false,
                    ..
                } | vars::Vars::Unset { online: false, .. }
            )
        )
    }
}

pub async fn execute(cmd: ManageCommand, ctx: &Context<'_>) -> Result<()> {
    match cmd {
        ManageCommand::List { deleted } => {
            let api = ctx.api().await?;
            let entries = request_json(if deleted {
                api.request(Method::GET, &["apps", "deleted"])?
            } else {
                api.request(Method::GET, &["apps"])?
            })
            .await?;
            if ctx.json {
                return ctx.print(&entries);
            }
            let apps = entries.as_array().context("expected a list of Apps")?;
            if apps.is_empty() {
                println!(
                    "{}",
                    if deleted {
                        "no deleted Apps"
                    } else {
                        "no Apps"
                    }
                );
            }
            for app in apps {
                let fields: Vec<_> = ["name", "status", "url"]
                    .iter()
                    .filter_map(|field| app[field].as_str())
                    .filter(|s| !s.is_empty())
                    .collect();
                println!("{}", fields.join("  "));
            }
        }
        ManageCommand::Status {
            open,
            browser,
            views,
            diagnostics,
        } => {
            if diagnostics {
                return super::diagnostics::run(ctx).await;
            }
            if views.show(ctx).await? {
                return Ok(());
            }
            if open || browser.requested() {
                return super::workload::open(ctx, browser).await;
            }
            return status(ctx).await;
        }
        ManageCommand::Logs(args) => return logs::run(ctx, args).await,
        ManageCommand::Rollback {
            number,
            message,
            idempotency_key,
            with_database,
            snapshot,
            to,
        } => {
            if let Some(number) = number {
                return rollback(ctx, number, message, idempotency_key, with_database).await;
            }
            let (target, body) = if let Some(id) = snapshot {
                (format!("snapshot {id}"), json!({"snapshot":id}))
            } else {
                let time = to
                    .context("supply a deployment, --snapshot or --to")?
                    .to_rfc3339();
                (time.clone(), json!({"to":time}))
            };
            if confirm(
                ctx,
                &format!(
                    "restore the database of {}/{} to {target}",
                    ctx.app()?,
                    ctx.env
                ),
                "row and schema changes after the restore target are replaced",
                "the platform preserves the current database as a backup branch",
            )? {
                let request = ctx.api().await?.request(
                    Method::POST,
                    &["apps", ctx.app()?, "envs", &ctx.env, "db", "restore"],
                )?;
                ctx.print(&request_json(request.json(&body)).await?)?;
            }
        }
        ManageCommand::Delete { name, permanent } => {
            let app = ctx.target(name.as_deref())?;
            if ctx.explicit_env {
                anyhow::ensure!(
                    !permanent,
                    "--permanent applies only to an App in the recycle bin"
                );
                if ctx.env == "main" {
                    return Err(super::failure(
                        "forbidden",
                        "the main environment cannot be deleted",
                        "select a different environment",
                    ));
                }
                if confirm(
                    ctx,
                    &format!("delete environment {app}/{}", ctx.env),
                    "its boxes, volumes and database branch are deleted",
                    "create a new environment and deploy again",
                )? {
                    let request = ctx
                        .api()
                        .await?
                        .request(Method::DELETE, &["apps", app, "envs", &ctx.env])?;
                    ctx.print(&request_json(request).await?)?;
                }
                return Ok(());
            }
            let (action, destroys, undo) = if permanent {
                (
                    format!("permanently delete App {app}"),
                    "all environments, databases, volumes, secrets and source",
                    "none".to_string(),
                )
            } else {
                (
                    format!("delete App {app}"),
                    "running environments and URLs go offline",
                    format!("boxlite app restore {app} before retention ends"),
                )
            };
            if !confirm(ctx, &action, destroys, &undo)? {
                return Ok(());
            }
            let api = ctx.api().await?;
            let request = if permanent {
                api.request(Method::DELETE, &["apps", "deleted", app])?
            } else {
                api.request(Method::DELETE, &["apps", app])?
            };
            send(request).await?;
            if ctx.json {
                ctx.print(&json!({"app": app, "deleted": true, "permanent": permanent}))?
            } else {
                println!(
                    "{app} {}",
                    if permanent {
                        "permanently deleted"
                    } else {
                        "moved to the recycle bin"
                    }
                )
            }
        }
        ManageCommand::Restore { name } => {
            let app = ctx.target(name.as_deref())?;
            let result = request_json(
                ctx.api()
                    .await?
                    .request(Method::POST, &["apps", "deleted", app, "restore"])?,
            )
            .await?;
            if ctx.json {
                ctx.print(&result)?
            } else {
                println!("restored App {app}")
            }
        }
        ManageCommand::Vars(args) => return vars::run(ctx, args).await,
    }
    Ok(())
}

async fn request_json(builder: RequestBuilder) -> Result<Value> {
    Ok(send(builder).await?.json().await?)
}

async fn env_request(ctx: &Context<'_>, method: Method, tail: &str) -> Result<RequestBuilder> {
    ctx.api()
        .await?
        .request(method, &["apps", ctx.app()?, "envs", &ctx.env, tail])
}

async fn dashboard_request(
    ctx: &Context<'_>,
    method: Method,
    tail: &str,
) -> Result<RequestBuilder> {
    let request = ctx
        .api()
        .await?
        .request(method, &["apps", ctx.app()?, tail])?;
    Ok(if ctx.env == "main" {
        request
    } else {
        request.query(&[("env", &ctx.env)])
    })
}

async fn status(ctx: &Context<'_>) -> Result<()> {
    let app = ctx.app()?;
    let api = ctx.api().await?;
    // The API reserves GET /apps/deleted for the recycle bin. Resolve this App by its ID.
    let view;
    let id = if app == "deleted" {
        view = request_json(
            api.request(Method::GET, &["apps", app, "view"])?
                .query(&[("env", "main")]),
        )
        .await?;
        view["appId"]
            .as_str()
            .context("App overview is missing its ID")?
    } else {
        app
    };
    let mut info = request_json(api.request(Method::GET, &["apps", id])?).await?;
    let envs = info["envs"]
        .as_array()
        .context("App status is missing its environments")?;
    if !ctx.json {
        println!(
            "App {} · environment {}",
            info["name"].as_str().unwrap_or(app),
            ctx.env
        );
        for env in envs {
            let latest = &env["latest_deployment"];
            let deployment = latest["number"]
                .as_u64()
                .map(|n| format!("#{n} {}", latest["status"].as_str().unwrap_or("")))
                .unwrap_or_else(|| "no deployments".into());
            println!(
                "{}  {}  {}  {deployment}",
                env["name"].as_str().unwrap_or(""),
                env["status"].as_str().unwrap_or(""),
                env["url"].as_str().unwrap_or("")
            );
        }
        if let Some(providers) = info["sign_in_providers"].as_array() {
            let names = providers
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "Sign-in providers: {}",
                if names.is_empty() { "(none)" } else { &names }
            );
        }
        return Ok(());
    }
    let selected = envs
        .iter()
        .find(|env| env["name"].as_str() == Some(&ctx.env))
        .cloned()
        .unwrap_or_default();
    info["env"] = json!(ctx.env);
    for key in ["url", "status", "access"] {
        info[key] = selected[key].clone();
    }
    ctx.print(&info)
}

fn confirm(ctx: &Context<'_>, action: &str, destroys: &str, undo: &str) -> Result<bool> {
    if !ctx.json {
        eprintln!("This will {action}.\n  {destroys}\nUndo: {undo}");
    }
    if ctx.yes {
        return Ok(true);
    }
    if ctx.json || !io::stdin().is_terminal() {
        return Err(detailed_failure(json!({
            "code":"confirmation_required", "message": format!("refusing to {action} without --yes"),
            "next": "rerun the same command with --yes", "action": action, "destroys": [destroys], "undo": undo,
        })));
    }
    eprint!("Proceed? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

async fn rollback(
    ctx: &Context<'_>,
    number: u64,
    message: Option<String>,
    key: Option<String>,
    with_database: bool,
) -> Result<()> {
    if with_database
        && !confirm(
            ctx,
            &format!(
                "roll {}/{} back to #{number} and restore its database",
                ctx.app()?,
                ctx.env
            ),
            "database changes after the first later migration will be lost",
            "the database before rollback is kept as a backup branch",
        )?
    {
        return Ok(());
    }
    let mut body = json!({"kind": "rollback", "to": number});
    if let Some(message) = message {
        body["message"] = message.into();
    }
    if with_database {
        body["with_database"] = true.into();
    }
    let mut request = env_request(ctx, Method::POST, "deployments")
        .await?
        .json(&body);
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    let deployment = request_json(request).await?;
    let queued = deployment["number"]
        .as_u64()
        .context("rollback response is missing its deployment number")?;
    if !ctx.json {
        println!("Rollback #{queued} → release of #{number} started");
    }
    if let Some(deployment) = super::project::follow(ctx, queued, false).await? {
        if ctx.json {
            ctx.print(&deployment)?;
        } else {
            println!("#{queued}  {}", deployment["status"].as_str().unwrap_or(""));
        }
    }
    Ok(())
}
