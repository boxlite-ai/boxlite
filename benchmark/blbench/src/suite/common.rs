//! Shared helpers for the b500 density suites: resident-fleet persistence,
//! verification against the platform, and workload-box creation (create →
//! start → running → round-0 trigger, the b2000 ExecTask::Workload contract).

use crate::api::{Outcome, error_kind_http};
use crate::ctx::SharedCtx;
use crate::events::{Event, OwnershipRow, now_epoch_ms, now_rfc3339};
pub use crate::probe::Member;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::time::{Duration, Instant};

/// The workload create spec persisted in fleet.json: identical image/env/cmd
/// for every replacement so churn and reimage rebuild like-for-like.
#[derive(Debug, Clone)]
pub struct WorkloadSpec {
    pub image: String,
    pub cpus: f64,
    pub memory_mib: u32,
    pub disk_gb: u32,
    pub env: Json,
    pub cmd: Json,
}

impl WorkloadSpec {
    pub fn build(ctx: &SharedCtx, _suite: &str, round0_env: Json) -> Result<WorkloadSpec> {
        let cmd = crate::probe::workload_cmd().context("workload cmd build failed")?;
        Ok(WorkloadSpec {
            image: ctx.cfg.run.box_spec.image.clone(),
            cpus: ctx.cfg.run.box_spec.cpus,
            memory_mib: ctx.cfg.run.box_spec.memory_mib,
            disk_gb: ctx.cfg.run.box_spec.disk_gb,
            env: round0_env,
            cmd,
        })
    }

    fn to_create_body(&self, name: &str) -> Json {
        json!({
            "name": name,
            "image": self.image,
            "cpus": self.cpus,
            "memory_mib": self.memory_mib,
            "disk_size_gb": self.disk_gb,
            "cmd": self.cmd,
            "env": self.env,
            "detach": true,
        })
    }

    pub fn to_fleet_json(&self) -> Json {
        json!({"image": self.image, "cpus": self.cpus, "memory_mib": self.memory_mib,
               "disk_gb": self.disk_gb, "env": self.env, "cmd": self.cmd})
    }

    pub fn from_fleet_json(v: &Json) -> Result<WorkloadSpec> {
        let get = |k: &str| -> Result<Json> {
            v.get(k)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("fleet.json missing workload.{k}"))
        };
        Ok(WorkloadSpec {
            image: get("image")?
                .as_str()
                .context("image not a string")?
                .to_string(),
            cpus: get("cpus")?.as_f64().context("cpus not a number")?,
            memory_mib: get("memory_mib")?.as_u64().context("memory_mib not u64")? as u32,
            disk_gb: get("disk_gb")?.as_u64().context("disk_gb not u64")? as u32,
            env: get("env")?,
            cmd: get("cmd")?,
        })
    }
}

/// Persist the fleet manifest after suite1 builds the resident fleet.
pub fn save_fleet(ctx: &SharedCtx, workload: &WorkloadSpec, boxes: &[Member]) -> Result<()> {
    ctx.rundir.write_fleet(&json!({
        "run": ctx.run_id,
        "workload": workload.to_fleet_json(),
        "boxes": boxes.iter().map(|b| json!({"name": b.name, "box_id": b.box_id})).collect::<Vec<_>>(),
    }))
}

/// Load the resident fleet written by an earlier suite in this run dir and
/// verify each member still exists on the platform; missing members are
/// dropped loudly (the fleet shrinks instead of silently lying).
pub async fn load_fleet(ctx: &SharedCtx, suite: &str) -> Result<(WorkloadSpec, Vec<Member>)> {
    let Some(fleet) = ctx.rundir.read_fleet()? else {
        bail!(
            "no fleet.json in this run dir — the resident fleet is built by b500-suite1-resident-egress; run it first (or --with-deps)"
        );
    };
    let workload = WorkloadSpec::from_fleet_json(
        fleet
            .get("workload")
            .context("fleet.json missing workload")?,
    )?;
    let entries = fleet
        .get("boxes")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let mut members = Vec::new();
    for e in entries {
        let name = e
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        let id = e
            .get("box_id")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        if !name.is_empty() && !id.is_empty() {
            members.push(Member { name, box_id: id });
        }
    }
    // Verify against the platform: drop members the platform no longer knows.
    let all = ctx
        .api
        .list_all_boxes(100)
        .await
        .context("fleet verification failed (list boxes)")?;
    let known: std::collections::BTreeSet<String> = all
        .iter()
        .filter_map(|b| b.get("box_id").and_then(Json::as_str).map(String::from))
        .collect();
    let before = members.len();
    members.retain(|m| known.contains(&m.box_id));
    let dropped = before - members.len();
    if dropped > 0 {
        record(
            ctx,
            suite,
            None,
            "fleet_verify",
            None,
            false,
            Some(format!(
                "{dropped} fleet member(s) missing from the platform inventory"
            )),
            None,
            None,
            None,
            Some(json!({"fleet_size": before, "missing": dropped, "kept": members.len()})),
        );
    }
    if members.is_empty() {
        bail!("resident fleet is empty after verification");
    }
    Ok((workload, members))
}

/// Terminal fleet health: how many fleet members exist and are `running` on
/// the platform right now (generic counts — judgment belongs to AI).
pub async fn fleet_health(ctx: &SharedCtx, members: &[Member], page_size: u32) -> Result<Json> {
    let all = ctx.api.list_all_boxes(page_size).await?;
    let mut running = 0usize;
    let mut present = 0usize;
    for m in members {
        if let Some(b) = all
            .iter()
            .find(|b| b.get("box_id").and_then(Json::as_str) == Some(&m.box_id))
        {
            present += 1;
            if b.get("status").and_then(Json::as_str) == Some("running") {
                running += 1;
            }
        }
    }
    Ok(json!({
        "fleet_size": members.len(),
        "present": present,
        "running": running,
        "missing": members.len() - present,
        "not_running": present - running,
    }))
}

/// Suite-side event recorder (same shape as probe::record; shared by the
/// density suites for their lifecycle events).
#[allow(clippy::too_many_arguments)]
pub fn record(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    op: &str,
    box_name: Option<&str>,
    ok: bool,
    error: Option<String>,
    error_kind: Option<String>,
    http_status: Option<u16>,
    latency_ms: Option<u64>,
    detail: Option<Json>,
) {
    let e = Event {
        ts: now_rfc3339(),
        ts_ms: now_epoch_ms(),
        run: ctx.run_id.clone(),
        suite: suite.to_string(),
        phase,
        op: op.to_string(),
        box_name: box_name.map(String::from),
        ok,
        error_kind,
        error,
        http_status,
        latency_ms,
        trace_id: None,
        detail,
    };
    if let Err(err) = ctx.rundir.event(&e) {
        eprintln!("[{suite}] failed to write events.jsonl: {err:#}");
    }
}

/// Outcome helpers shared by the density suites.
pub fn outcome_parts(out: &Outcome) -> (bool, Option<String>, Option<u16>) {
    if out.ok {
        (true, None, Some(out.status))
    } else {
        (
            false,
            Some(
                out.body
                    .get("message")
                    .and_then(Json::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            Some(out.status),
        )
    }
}

/// Create one workload box: create (408 adopts the admitted box) → start →
/// poll `running` → round-0 trigger (the readiness exec proving exec works
/// and a live supervisor; it also launches the box's first round). Returns
/// the member on success; every step is recorded.
#[allow(clippy::too_many_arguments)]
pub async fn create_workload_box(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    name: &str,
    workload: &WorkloadSpec,
    round0_id: u64,
    ready_timeout_secs: u64,
    poll_interval_ms: u64,
) -> Result<Member, ()> {
    let body = workload.to_create_body(name);
    let t0 = Instant::now();
    let (box_id, status_now) = match ctx.api.create_box(&body).await {
        Ok(out) => {
            let admitted_408 = (!out.ok && out.status == 408)
                .then(|| {
                    out.body
                        .get("boxId")
                        .or_else(|| out.body.get("box_id"))
                        .cloned()
                })
                .flatten();
            let (ok, message, _status) = outcome_parts(&out);
            record(
                ctx,
                suite,
                phase,
                "create",
                Some(name),
                ok,
                message.clone(),
                (!ok).then(|| error_kind_http(out.status).to_string()),
                (!ok).then_some(out.status),
                Some(out.latency_ms),
                admitted_408
                    .map(|v| json!({"note": "408 admitted, adopted", "admitted_box_id": v})),
            );
            if !ok {
                return Err(());
            }
            let id = out
                .body
                .get("box_id")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                record(
                    ctx,
                    suite,
                    phase,
                    "create",
                    Some(name),
                    false,
                    Some("201 returned but the response has no box_id".to_string()),
                    None,
                    None,
                    None,
                    None,
                );
                return Err(());
            }
            let status = out
                .body
                .get("status")
                .and_then(Json::as_str)
                .unwrap_or("configured")
                .to_string();
            (id, status)
        }
        Err(t) => {
            record(
                ctx,
                suite,
                phase,
                "create",
                Some(name),
                false,
                None,
                Some(t.kind.to_string()),
                None,
                None,
                None,
            );
            return Err(());
        }
    };

    ctx.rundir
        .ownership_row(&OwnershipRow {
            ts: now_rfc3339(),
            suite: suite.to_string(),
            op: "acquire".into(),
            box_id: Some(box_id.clone()),
            name: Some(name.to_string()),
        })
        .ok();

    // Boxes created `configured` need an explicit start; ones auto-started by
    // the deployment are already `running` and the call would 409.
    if status_now == "configured" {
        match ctx.api.start_box(&box_id).await {
            Ok(o) => record(
                ctx,
                suite,
                phase,
                "start",
                Some(name),
                o.ok,
                if o.ok {
                    None
                } else {
                    Some(format!("HTTP {}", o.status))
                },
                (!o.ok).then(|| error_kind_http(o.status).to_string()),
                (!o.ok).then_some(o.status),
                Some(o.latency_ms),
                None,
            ),
            Err(t) => record(
                ctx,
                suite,
                phase,
                "start",
                Some(name),
                false,
                Some(format!("{t}")),
                Some(t.kind.to_string()),
                None,
                None,
                None,
            ),
        };
    }

    // Poll until `running` before the readiness exec: the guest must be up or
    // the exec lands on a dial-refused agent.
    let deadline = t0 + Duration::from_secs(ready_timeout_secs);
    loop {
        if Instant::now() >= deadline {
            record(
                ctx,
                suite,
                phase,
                "ready",
                Some(name),
                false,
                Some("verify_timeout waiting for running".to_string()),
                Some("verify_timeout".to_string()),
                None,
                Some(t0.elapsed().as_millis() as u64),
                None,
            );
            return Err(());
        }
        tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
        match ctx.api.get_box(&box_id).await {
            Ok(o) if o.ok => {
                let status = o
                    .body
                    .get("status")
                    .and_then(Json::as_str)
                    .unwrap_or("unknown");
                if status == "running" {
                    break;
                }
                if status == "failed" {
                    record(
                        ctx,
                        suite,
                        phase,
                        "ready",
                        Some(name),
                        false,
                        Some("box entered failed state".to_string()),
                        Some("box_failed".to_string()),
                        None,
                        Some(t0.elapsed().as_millis() as u64),
                        None,
                    );
                    return Err(());
                }
            }
            Ok(o) => {
                record(
                    ctx,
                    suite,
                    phase,
                    "ready",
                    Some(name),
                    false,
                    Some(format!("unexpected HTTP {} on get", o.status)),
                    Some(error_kind_http(o.status).to_string()),
                    None,
                    None,
                    None,
                );
                return Err(());
            }
            Err(t) => {
                record(
                    ctx,
                    suite,
                    phase,
                    "ready",
                    Some(name),
                    false,
                    Some(format!("{t}")),
                    Some(t.kind.to_string()),
                    None,
                    None,
                    None,
                );
                return Err(());
            }
        }
    }

    // Round-0 trigger: readiness exec + first round launch in one step.
    let script = format!("echo {round0_id} > /tmp/workload.trig");
    let out = ctx.api.exec(&box_id, "sh", &["-c", &script]).await;
    let ready_ok =
        matches!(&out, Ok(o) if o.ok && o.body.get("exit_code").and_then(Json::as_i64) == Some(0));
    record(
        ctx,
        suite,
        phase,
        "ready",
        Some(name),
        ready_ok,
        if ready_ok {
            None
        } else {
            Some(format!(
                "round-0 trigger failed: {}",
                match &out {
                    Ok(o) => format!(
                        "HTTP {} exit {}",
                        o.status,
                        o.body
                            .get("exit_code")
                            .and_then(Json::as_i64)
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    Err(t) => format!("{t}"),
                }
            ))
        },
        None,
        None,
        Some(t0.elapsed().as_millis() as u64),
        Some(json!({"round0": round0_id})),
    );
    if !ready_ok {
        return Err(());
    }
    Ok(Member {
        name: name.to_string(),
        box_id,
    })
}

/// Delete one box (force) and record the outcome + release row.
pub async fn delete_box(ctx: &SharedCtx, suite: &str, phase: Option<usize>, box_id: &str) -> bool {
    match ctx.api.delete_box(box_id, true).await {
        Ok(o) => {
            record(
                ctx,
                suite,
                phase,
                "delete",
                Some(box_id),
                o.ok,
                if o.ok {
                    None
                } else {
                    Some(format!("HTTP {}", o.status))
                },
                (!o.ok).then(|| error_kind_http(o.status).to_string()),
                (!o.ok).then_some(o.status),
                Some(o.latency_ms),
                None,
            );
            if o.ok {
                ctx.rundir
                    .ownership_row(&OwnershipRow {
                        ts: now_rfc3339(),
                        suite: suite.to_string(),
                        op: "release".into(),
                        box_id: Some(box_id.to_string()),
                        name: None,
                    })
                    .ok();
            }
            o.ok
        }
        Err(t) => {
            record(
                ctx,
                suite,
                phase,
                "delete",
                Some(box_id),
                false,
                Some(format!("{t}")),
                Some(t.kind.to_string()),
                None,
                None,
                None,
            );
            false
        }
    }
}
