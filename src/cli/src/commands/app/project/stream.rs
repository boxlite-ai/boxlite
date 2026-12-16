//! Watch deployment events, resume from the last received event, and record the serving spec.

use super::super::{Failure, Link, detailed_failure, send};
use super::{Context, response};
use anyhow::Result;
use reqwest::Response;
use serde_json::{Value, json};
use std::{fs, io, path::Path, time::Duration};

#[derive(Default)]
struct Event {
    name: String,
    id: Option<String>,
    data: Vec<String>,
}
impl Event {
    fn line(
        &mut self,
        line: &[u8],
        handler: &mut impl FnMut(&str, Option<&str>, &str) -> Result<bool>,
    ) -> Result<bool> {
        let line = std::str::from_utf8(line)?.trim_end_matches('\r');
        if line.is_empty() {
            if self.name.is_empty() && self.data.is_empty() {
                return Ok(true);
            }
            let next = handler(
                if self.name.is_empty() {
                    "message"
                } else {
                    &self.name
                },
                self.id.as_deref(),
                &self.data.join("\n"),
            )?;
            self.name.clear();
            self.data.clear();
            return Ok(next);
        }
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match key {
            "event" => self.name = value.to_owned(),
            "data" => self.data.push(value.to_owned()),
            "id" if !value.contains('\0') => self.id = Some(value.to_owned()),
            _ => {}
        }
        Ok(true)
    }
}
pub(in super::super) async fn events(
    mut response: Response,
    mut handler: impl FnMut(&str, Option<&str>, &str) -> Result<bool>,
) -> Result<()> {
    let mut event = Event::default();
    let mut line = Vec::new();
    while let Some(bytes) = response.chunk().await? {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if let Some(data) = part.strip_suffix(b"\n") {
                line.extend_from_slice(data);
                if !event.line(&line, &mut handler)? {
                    return Ok(());
                }
                line.clear();
            } else {
                line.extend_from_slice(part);
            }
        }
    }
    if !line.is_empty() {
        event.line(&line, &mut handler)?;
    }
    event.line(b"", &mut handler)?;
    Ok(())
}

fn terminal(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("live" | "failed" | "cancelled" | "superseded" | "rolled_back")
    )
}
async fn wait(ctx: &Context<'_>, number: u64, verbose: bool) -> Result<Value> {
    let mut cursor = None;
    for attempt in 0.. {
        if attempt <= 10 {
            let mut request = ctx
                .api()
                .await?
                .follow_deployment(ctx.app()?, &ctx.env, number)?
                .header("accept", "text/event-stream");
            if let Some(id) = &cursor {
                request = request.header("last-event-id", id);
            }
            let mut done = None;
            let mut end = false;
            let stream = match send(request).await {
                Ok(response) => {
                    events(response, |kind, id, data| {
                        if let Some(id) = id {
                            cursor = Some(id.to_owned());
                        }
                        let Ok(item) = serde_json::from_str::<Value>(data) else {
                            return Ok(true);
                        };
                        match kind {
                            "done" => {
                                done = item.get("deployment").filter(|d| d.is_object()).cloned();
                                end = true;
                                return Ok(false);
                            }
                            "step" if !ctx.json => {
                                println!(
                                    "{}  {}",
                                    item["name"].as_str().unwrap_or(""),
                                    item["status"].as_str().unwrap_or("")
                                );
                            }
                            "log" if !ctx.json && verbose => {
                                println!("{}", item["line"].as_str().unwrap_or(""));
                            }
                            _ => {}
                        }
                        Ok(true)
                    })
                    .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = stream {
                let unavailable = e
                    .downcast_ref::<Failure>()
                    .is_some_and(|e| e.0["code"] == "unavailable");
                if !unavailable && e.downcast_ref::<reqwest::Error>().is_none() {
                    return Err(e);
                }
            }
            if let Some(done) = done {
                return Ok(done);
            }
            let state = response(
                ctx.api()
                    .await?
                    .get_deployment(ctx.app()?, &ctx.env, number)?,
            )
            .await?;
            if end || terminal(&state["status"]) {
                return Ok(state);
            }
        } else {
            let state = response(
                ctx.api()
                    .await?
                    .get_deployment(ctx.app()?, &ctx.env, number)?,
            )
            .await?;
            if terminal(&state["status"]) {
                return Ok(state);
            }
        }
        tokio::time::sleep(Duration::from_secs(if attempt == 0 { 1 } else { 2 })).await;
    }
    unreachable!()
}
fn record_version(ctx: &Context<'_>, version: u64) -> Result<()> {
    let Some(link) = &ctx.link else { return Ok(()) };
    let path = Path::new(".boxlite/link.json");
    let bytes = match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    let mut current: Link = serde_json::from_slice(&bytes)?;
    if current.app != link.app || current.api_url != link.api_url {
        return Ok(());
    }
    if ctx.env == current.env {
        current.base_version = version;
    } else {
        current.base_versions.insert(ctx.env.clone(), version);
    }
    super::checkout::write_link(Path::new("."), &current)
}
pub(in super::super) async fn follow(
    ctx: &Context<'_>,
    number: u64,
    verbose: bool,
) -> Result<Option<Value>> {
    let result = tokio::select! {
        result=wait(ctx,number,verbose)=>result?,
        signal=tokio::signal::ctrl_c()=>{signal?;if !ctx.json{println!("Stopped following deployment #{number}; it continues on the platform.");}return Ok(None)}
    };
    if result["status"] == "failed" {
        let detail = response(
            ctx.api()
                .await?
                .get_deployment(ctx.app()?, &ctx.env, number)?,
        )
        .await
        .unwrap_or_else(|_| result.clone());
        let error = detail
            .get("error")
            .filter(|v| v.is_object())
            .unwrap_or(&result["error"]);
        if let Some(mut refusal) = error
            .as_object()
            .filter(|_| error["code"] == "insufficient_balance")
            .cloned()
        {
            refusal.insert("deployment".into(), json!(number));
            refusal
                .entry("next")
                .or_insert_with(|| json!(boxlite::INSUFFICIENT_BALANCE_NEXT));
            return Err(detailed_failure(Value::Object(refusal)));
        }
        let step = error["step"].as_str().or_else(|| {
            detail["steps"]
                .as_array()?
                .iter()
                .find(|s| s["status"] == "failed")?["name"]
                .as_str()
        });
        let tail = detail["log_tail"]
            .as_array()
            .or_else(|| error["log_tail"].as_array())
            .map(|v| &v[v.len().saturating_sub(50)..])
            .unwrap_or(&[]);
        let message = error["message"].as_str().unwrap_or("deployment failed");
        let details = ctx
            .api()
            .await?
            .get_deployment_view(ctx.app()?, number)?
            .query(&[("env", &ctx.env)]);
        let report = response(details).await.unwrap_or(Value::Null);
        let cause = &report["failure"];
        let fallback = format!("run boxlite app logs --deployment {number}");
        let fix = cause["fix"].as_str().unwrap_or(&fallback);
        let summary = cause["summary"].as_str().unwrap_or(message);
        let mut problem = json!({
            "code":"deploy_failed", "message":format!("deployment #{number} failed: {summary}"),
            "deployment": number, "step": step, "log_tail": tail, "error": message,
            "next": fix, "fix": fix, "cause":cause["cause"].as_str().unwrap_or("unknown"),
            "evidence": cause["evidence"].as_array().map(Vec::as_slice).unwrap_or(tail),
        });
        for field in ["file", "line"] {
            if !cause[field].is_null() {
                problem[field] = cause[field].clone();
            }
        }
        return Err(detailed_failure(problem));
    }
    if result["status"] == "live"
        && let Some(version) = result["spec_version"].as_u64()
    {
        record_version(ctx, version)?;
    }
    Ok(Some(result))
}
