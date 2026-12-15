//! Combine project checks with the environment's findings and live health probe.

use super::{Api, Context, project, send};
use anyhow::Result;
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Default)]
struct Report {
    checks: Vec<Value>,
    problems: Vec<Value>,
}
impl Report {
    fn check(&mut self, id: &str, status: &str, detail: impl AsRef<str>) {
        self.checks
            .push(json!({"id":id,"status":status,"detail":detail.as_ref()}));
    }
    fn finding(&mut self, problem: Value) {
        let id = problem["id"].as_str().unwrap_or("environment");
        let title = problem["title"].as_str().unwrap_or("environment finding");
        self.check(id, "problem", title);
        self.problems.push(problem);
    }
    fn problem(&mut self, id: &str, severity: &str, title: impl AsRef<str>, fix: &str) {
        self.finding(json!({"id":id,"severity":severity,"title":title.as_ref(),"fix":fix}));
    }
    fn print(mut self, ctx: &Context<'_>) -> Result<()> {
        self.problems.sort_by_key(|p| match p["severity"].as_str() {
            Some("error") => 0,
            Some("warn") => 1,
            _ => 2,
        });
        let ok = !self.problems.iter().any(|p| p["severity"] == "error");
        if ctx.json {
            return ctx.print(&json!({"ok":ok,"app":ctx.app().ok(),"env":ctx.env,
            "cli":{"version":env!("CARGO_PKG_VERSION")},"problems":self.problems,"checks":self.checks}));
        }
        for p in &self.problems {
            println!(
                "{}: {}",
                p["severity"].as_str().unwrap_or("info"),
                p["title"].as_str().unwrap_or("")
            );
            if let Some(fix) = p["fix"].as_str() {
                println!("  {fix}");
            }
        }
        for check in self.checks.iter().filter(|c| c["status"] != "problem") {
            println!(
                "{}: {} ({})",
                check["id"].as_str().unwrap_or(""),
                check["detail"].as_str().unwrap_or(""),
                check["status"].as_str().unwrap_or("")
            );
        }
        Ok(())
    }
}
fn local(ctx: &Context<'_>, r: &mut Report) -> Vec<Value> {
    if let Some(link) = &ctx.link {
        r.check("link", "ok", format!("{}/{}", link.app, link.env));
    } else {
        r.check("link", "skipped", "directory has no App link");
    }
    if !Path::new("boxlite.toml").exists() {
        r.check("manifest", "skipped", "no boxlite.toml in this directory");
        return Vec::new();
    }
    match project::diagnostic_project(ctx) {
        Ok((warnings, migrations)) => {
            r.check(
                "manifest",
                "ok",
                "boxlite.toml and the included project files passed validation",
            );
            for warning in warnings {
                let id = warning["rule"].as_str().unwrap_or("manifest");
                let message = warning["message"].as_str().unwrap_or("project warning");
                if id == "secret_file" && message.ends_with("(excluded)") {
                    continue;
                }
                let fix = match id {
                    "no_lockfile" => "commit the dependency lockfile before deploying",
                    "secret_file" | "upload_large" => "check which files .boxliteignore excludes",
                    _ => "inspect the project with boxlite app deploy --check",
                };
                r.problem(id, "warn", message, fix);
            }
            migrations
        }
        Err(e) => {
            let mut problem = json!({"id":"manifest","severity":"error","title":e.to_string(),"fix":"run boxlite app deploy --check and correct the reported files"});
            if let Some(error) = e.downcast_ref::<super::Failure>() {
                problem["evidence"] = error.0["errors"].clone();
            }
            r.finding(problem);
            Vec::new()
        }
    }
}
async fn json_response(request: RequestBuilder) -> Result<Value> {
    Ok(send(request).await?.json().await?)
}
async fn online(
    ctx: &Context<'_>,
    api: &Api,
    name: &str,
    r: &mut Report,
    migrations: &[Value],
) -> Result<()> {
    let environment = json_response(api.get_environment_context(name, &ctx.env)?).await?;
    r.check("environment", "ok", format!("read {name}/{}", ctx.env));
    let ready = environment["database"]["status"] == "ready" && !migrations.is_empty();
    let mut compared = false;
    if ready {
        let request = api.get_applied_migrations(name, &ctx.env)?;
        match json_response(request).await {
            Ok(applied) if applied.is_array() => {
                let applied = applied.as_array().unwrap();
                let mut pending = Vec::new();
                let mut changed = false;
                for sql in migrations {
                    let file = sql["file"].as_str().unwrap_or("");
                    match applied.iter().find(|m| m["file"] == file) {
                        None => pending.push(file),
                        Some(m) if m["sha256"] != sql["sha256"] => {
                            changed = true;
                            r.problem(
                                "migration_changed",
                                "error",
                                format!("{file} differs from the applied migration"),
                                "restore the applied file and add a new migration",
                            );
                        }
                        _ => {}
                    }
                }
                if !pending.is_empty() {
                    r.problem(
                        "pending_migrations",
                        "warn",
                        format!("pending migrations: {}", pending.join(", ")),
                        "run boxlite app deploy --config-only to apply pending migrations",
                    );
                } else if !changed {
                    r.check("migrations", "ok", "all local migrations are applied");
                }
                compared = true;
            }
            Ok(_) => r.check("migrations", "skipped", "unexpected applied migration list"),
            Err(e) => r.check(
                "migrations",
                "skipped",
                format!("could not read applied migrations: {e}"),
            ),
        }
    }
    for finding in environment["next_actions"].as_array().into_iter().flatten() {
        if compared
            && matches!(
                finding["id"].as_str(),
                Some("migration_changed" | "pending_migrations")
            )
        {
            continue;
        }
        r.finding(finding.clone());
    }
    if environment["live"].is_null() {
        r.check("reachable", "skipped", "no live deployment");
    } else {
        let request = api.probe_environment(name, &ctx.env)?;
        match json_response(request).await {
            Ok(p) if p["reason"] == "not_deployed" => {
                r.check("reachable", "skipped", "no published URL")
            }
            Ok(p) if p["ok"] == true => r.check(
                "reachable",
                "ok",
                format!(
                    "{} returned {}",
                    p["path"].as_str().unwrap_or("/"),
                    p["status"]
                ),
            ),
            Ok(p) if p["starting"] == true => r.problem(
                "reachable",
                "info",
                "the App is waking up",
                "retry boxlite app status --diagnostics shortly",
            ),
            Ok(p) => r.problem(
                "reachable",
                "error",
                format!(
                    "the health probe failed: {}",
                    p["reason"].as_str().unwrap_or("no successful response")
                ),
                "inspect boxlite app logs and the service health path",
            ),
            Err(e) => {
                if let Some(refusal) = e.downcast_ref::<super::Failure>()
                    && refusal.0["code"] == "insufficient_balance"
                {
                    r.finding(json!({
                        "id": "reachable", "severity": "error", "title": e.to_string(),
                        "code": refusal.0["code"], "message": refusal.0["message"], "fix": refusal.0["next"],
                    }));
                } else {
                    r.check(
                        "reachable",
                        "skipped",
                        format!("could not run the platform probe: {e}"),
                    );
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn run(ctx: &Context<'_>) -> Result<()> {
    let mut r = Report::default();
    let migrations = local(ctx, &mut r);
    match ctx.api().await {
        Ok(api) => {
            if let Ok(app) = ctx.app() {
                if let Err(e) = online(ctx, api, app, &mut r, &migrations).await {
                    r.problem(
                        "environment",
                        "error",
                        e.to_string(),
                        "verify the App name, environment and platform login",
                    );
                }
            } else {
                r.check(
                    "environment",
                    "skipped",
                    "select an App or link this directory",
                );
            }
        }
        Err(e) => r.problem(
            "connection",
            "error",
            e.to_string(),
            "select a platform context with boxlite auth login",
        ),
    }
    r.print(ctx)
}
