//! `link-create-ramp`: open-model fixed-arrival-rate box creation with a
//! gradient ramp (design 4.3; known coverage gap of the link domain, first to
//! implement).
//!
//! Flow: optional cleanup → per-phase load (one phase per rate; every box goes
//! through create → start → poll-until-`running`, with ready latency measured
//! from create issue to the running observation) → settle at phase end →
//! count reconciliation (platform list vs ownership ledger) → optional
//! teardown.
//!
//! No verdicts live in this suite (judgment is deferred to AI, design 3.6):
//! reconciliation deltas and ready-latency distributions are only ever
//! recorded faithfully.

use crate::api::{Outcome, TransportFailure, error_kind_http};
use crate::ctx::SharedCtx;
use crate::events::{Event, OwnershipRow, PhaseRow, now_epoch_ms, now_rfc3339};
use crate::sched::run_arrival;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const SUITE: &str = "link-create-ramp";
const DEFAULT_STEP_SECS: u64 = 300;
const DEFAULT_DURATION_SECS: u64 = 300;
const DEFAULT_CONCURRENCY_CAP: u64 = 100;
const DEFAULT_TARGET_BOXES: u64 = 200;
const DEFAULT_READY_TIMEOUT_SECS: u64 = 120;
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
const DEFAULT_LIST_PAGE_SIZE: u32 = 100;
const DELETE_CONCURRENCY: usize = 16;
const MAX_CONSECUTIVE_POLL_TRANSPORT_ERRORS: usize = 3;

const KNOWN_PARAMS: &[&str] = &[
    "arrival_rate",
    "ramp",
    "step_secs",
    "duration_secs",
    "concurrency_cap",
    "target_boxes",
    "verify",
    "clean_start",
    "ready_timeout_secs",
    "poll_interval_ms",
    "cleanup",
    "list_page_size",
];

#[derive(Debug, Clone)]
struct Params {
    arrival_rate: Option<f64>,
    ramp: Vec<f64>,
    step_secs: u64,
    duration_secs: u64,
    concurrency_cap: u64,
    target_boxes: u64,
    clean_start: bool,
    ready_timeout_secs: u64,
    poll_interval_ms: u64,
    cleanup: String, // keep | delete
    list_page_size: u32,
}

fn get_f64(map: &BTreeMap<String, Json>, key: &str) -> Option<f64> {
    map.get(key).and_then(Json::as_f64)
}
fn get_u64(map: &BTreeMap<String, Json>, key: &str) -> Option<u64> {
    map.get(key).and_then(Json::as_u64)
}
fn get_str<'a>(map: &'a BTreeMap<String, Json>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Json::as_str)
}

/// Startup-time param validation (param errors count as config errors, exit
/// code 2).
pub fn validate_params(map: &BTreeMap<String, Json>) -> Result<()> {
    parse_params(map).map(|_| ())
}

fn parse_params(map: &BTreeMap<String, Json>) -> Result<Params> {
    for k in map.keys() {
        if !KNOWN_PARAMS.contains(&k.as_str()) {
            bail!(
                "{SUITE} does not recognize parameter `{k}` (valid params: {})",
                KNOWN_PARAMS.join(", ")
            );
        }
    }
    let ramp = match map.get("ramp") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(a)) => {
            let mut v = Vec::with_capacity(a.len());
            for x in a {
                let r = x
                    .as_f64()
                    .with_context(|| "every ramp element must be a numeric rate")?;
                if r <= 0.0 {
                    bail!("ramp rates must be positive, got {r}");
                }
                v.push(r);
            }
            v
        }
        Some(other) => bail!("ramp must be an array of numbers (e.g. [10, 20, 40]), got {other}"),
    };
    let arrival_rate = get_f64(map, "arrival_rate");
    if ramp.is_empty() {
        match arrival_rate {
            Some(r) if r > 0.0 => {}
            _ => bail!("when ramp is empty, arrival_rate is required (a positive number)"),
        }
    }
    let step_secs = get_u64(map, "step_secs").unwrap_or(DEFAULT_STEP_SECS);
    let duration_secs = get_u64(map, "duration_secs").unwrap_or(DEFAULT_DURATION_SECS);
    if !ramp.is_empty() && step_secs == 0 {
        bail!("step_secs must be > 0");
    }
    if ramp.is_empty() && duration_secs == 0 {
        bail!("duration_secs must be > 0");
    }
    let concurrency_cap = get_u64(map, "concurrency_cap").unwrap_or(DEFAULT_CONCURRENCY_CAP);
    if concurrency_cap == 0 {
        bail!("concurrency_cap must be > 0");
    }
    let target_boxes = get_u64(map, "target_boxes").unwrap_or(DEFAULT_TARGET_BOXES);
    if target_boxes == 0 {
        bail!("target_boxes must be > 0");
    }
    match get_str(map, "verify").unwrap_or("count+ready") {
        "count+ready" => {}
        other => bail!("verify currently supports only \"count+ready\", got {other:?}"),
    }
    let cleanup = get_str(map, "cleanup").unwrap_or("keep").to_string();
    if !matches!(cleanup.as_str(), "keep" | "delete") {
        bail!("cleanup must be keep | delete, got {cleanup}");
    }
    let ready_timeout_secs =
        get_u64(map, "ready_timeout_secs").unwrap_or(DEFAULT_READY_TIMEOUT_SECS);
    if ready_timeout_secs == 0 {
        bail!("ready_timeout_secs must be > 0");
    }
    Ok(Params {
        arrival_rate,
        ramp,
        step_secs,
        duration_secs,
        concurrency_cap,
        target_boxes,
        clean_start: map
            .get("clean_start")
            .and_then(Json::as_bool)
            .unwrap_or(false),
        ready_timeout_secs,
        poll_interval_ms: get_u64(map, "poll_interval_ms").unwrap_or(DEFAULT_POLL_INTERVAL_MS),
        cleanup,
        list_page_size: get_u64(map, "list_page_size").unwrap_or(DEFAULT_LIST_PAGE_SIZE as u64)
            as u32,
    })
}

#[allow(clippy::too_many_arguments)]
fn mk_event(
    ctx: &SharedCtx,
    phase: Option<usize>,
    op: &str,
    box_name: Option<&str>,
    ok: bool,
    out: Option<&Outcome>,
    transport: Option<&TransportFailure>,
    latency_ms: Option<u64>,
    detail: Option<Json>,
) -> Event {
    let (ok2, status, trace, http_latency) = match out {
        Some(o) => (o.ok, Some(o.status), o.trace_id.clone(), Some(o.latency_ms)),
        // No HTTP outcome (suite-level / local events): the explicit `ok` flag
        // alone decides; do not coerce it to false.
        None => (true, None, None, None),
    };
    let (error_kind, error) = match (out, transport) {
        (Some(o), _) if !o.ok => (
            Some(error_kind_http(o.status).to_string()),
            o.body
                .get("message")
                .and_then(Json::as_str)
                .map(String::from),
        ),
        (None, Some(t)) => (Some(t.kind.to_string()), Some(t.message.clone())),
        _ => (None, None),
    };
    Event {
        ts: now_rfc3339(),
        ts_ms: now_epoch_ms(),
        run: ctx.run_id.clone(),
        suite: SUITE.into(),
        phase,
        op: op.into(),
        box_name: box_name.map(String::from),
        ok: ok && ok2,
        error_kind,
        error,
        http_status: status,
        latency_ms: latency_ms.or(http_latency),
        trace_id: trace,
        detail,
    }
}

fn record(ctx: &SharedCtx, e: &Event) {
    if let Err(err) = ctx.rundir.event(e) {
        // A ledger write failure must be visible; silently losing rows is
        // never acceptable.
        eprintln!("[{SUITE}] failed to write events.jsonl: {err:#}");
    }
}

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;
    let name_prefix = format!("blb-{}-", ctx.run_id);

    if params.clean_start {
        cleanup_org(&ctx, &params).await?;
    }

    let phases: Vec<(f64, u64)> = if params.ramp.is_empty() {
        vec![(
            params.arrival_rate.expect("guaranteed by param validation"),
            params.duration_secs,
        )]
    } else {
        params.ramp.iter().map(|r| (*r, params.step_secs)).collect()
    };

    let ledger: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(AtomicU64::new(0));
    let mut total_issued = 0u64;

    for (phase_idx, (rate, secs)) in phases.iter().enumerate() {
        let remaining = params
            .target_boxes
            .saturating_sub(created.load(Ordering::SeqCst));
        if remaining == 0 {
            break; // target box count reached; later phases issue nothing
        }
        let phase_start = now_rfc3339();
        let pending = Arc::new(AtomicUsize::new(0));

        let issued = run_arrival(
            *rate,
            Duration::from_secs(*secs),
            params.concurrency_cap as usize,
            remaining,
            {
                let ctx = ctx.clone();
                let ledger = ledger.clone();
                let created = created.clone();
                let pending = pending.clone();
                let params = params.clone();
                Box::new(move |seq, permit| {
                    pending.fetch_add(1, Ordering::SeqCst);
                    let pending_in_job = pending.clone();
                    let job = issue_one_box(
                        ctx.clone(),
                        phase_idx,
                        seq,
                        permit,
                        ledger.clone(),
                        created.clone(),
                        params.clone(),
                    );
                    Box::pin(async move {
                        job.await;
                        pending_in_job.fetch_sub(1, Ordering::SeqCst);
                    })
                })
            },
        )
        .await;
        total_issued += issued;

        // Settle at phase end: every box of this phase finished
        // create→start→ready (or timed out) before the phase closes.
        while pending.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let ledger_now = ledger.lock().expect("ledger mutex poisoned").len();
        record(
            &ctx,
            &mk_event(
                &ctx,
                None,
                "phase_settle",
                None,
                true,
                None,
                None,
                None,
                Some(json!({
                    "phase": phase_idx, "rate": rate, "secs": secs,
                    "issued": issued, "created_total": ledger_now,
                })),
            ),
        );
        ctx.rundir
            .phase_row(&PhaseRow {
                run: ctx.run_id.clone(),
                suite: SUITE.into(),
                phase: phase_idx,
                params: json!({
                    "rate": rate, "secs": secs,
                    "concurrency_cap": params.concurrency_cap,
                    "target_boxes": params.target_boxes,
                }),
                started_at: phase_start,
                ended_at: now_rfc3339(),
                issued,
                note: None,
            })
            .context("failed to write phases.jsonl")?;
    }

    // Count reconciliation: platform list (by name prefix) vs ownership ledger.
    let ledger_count = ledger.lock().expect("ledger mutex poisoned").len() as u64;
    reconcile(&ctx, &name_prefix, ledger_count, params.list_page_size).await?;

    if params.cleanup == "delete" {
        let ids = ledger.lock().expect("ledger mutex poisoned").clone();
        delete_owned(&ctx, &ids, &name_prefix, params.list_page_size).await?;
    }

    println!(
        "[{SUITE}] done: issued {total_issued} creation plans, ledger holds {} boxes",
        ledger.lock().expect("ledger mutex poisoned").len()
    );
    Ok(())
}

/// One box's full lifecycle: create → start → poll until ready.
async fn issue_one_box(
    ctx: SharedCtx,
    phase: usize,
    seq: u64,
    permit: tokio::sync::OwnedSemaphorePermit,
    ledger: Arc<Mutex<Vec<String>>>,
    created: Arc<AtomicU64>,
    params: Params,
) {
    let _permit = permit; // held until the task ends: the in-flight cap covers the whole ready chain
    let name = format!("blb-{}-p{}-{}", ctx.run_id, phase, seq);
    let t0 = Instant::now();
    let body = json!({
        "name": name,
        "image": ctx.cfg.run.box_spec.image,
        "cpus": ctx.cfg.run.box_spec.cpus,
        "memory_mib": ctx.cfg.run.box_spec.memory_mib,
        "disk_size_gb": ctx.cfg.run.box_spec.disk_gb,
        "detach": true,
    });

    let box_id = match ctx.api.create_box(&body).await {
        Ok(out) => {
            let admitted_408 = (!out.ok && out.status == 408)
                .then(|| out.body.get("boxId").cloned())
                .flatten();
            let detail = admitted_408.map(|v| {
                // 408 = hosted creation may continue in the background; record
                // the admitted boxId for reconciliation. This tool does not retry.
                json!({"note": "408 admitted, not retried", "admitted_box_id": v})
            });
            let ok = out.ok;
            record(
                &ctx,
                &mk_event(
                    &ctx,
                    Some(phase),
                    "create",
                    Some(&name),
                    ok,
                    Some(&out),
                    None,
                    None,
                    detail,
                ),
            );
            if !ok {
                return;
            }
            let id = out
                .body
                .get("box_id")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                record(
                    &ctx,
                    &mk_event(
                        &ctx,
                        Some(phase),
                        "create",
                        Some(&name),
                        false,
                        None,
                        None,
                        None,
                        Some(json!({"note": "201 returned but the response has no box_id"})),
                    ),
                );
                return;
            }
            id
        }
        Err(t) => {
            record(
                &ctx,
                &mk_event(
                    &ctx,
                    Some(phase),
                    "create",
                    Some(&name),
                    false,
                    None,
                    Some(&t),
                    None,
                    None,
                ),
            );
            return;
        }
    };

    ledger
        .lock()
        .expect("ledger mutex poisoned")
        .push(box_id.clone());
    if let Err(e) = ctx.rundir.ownership_row(&OwnershipRow {
        ts: now_rfc3339(),
        suite: SUITE.into(),
        op: "acquire".into(),
        box_id: Some(box_id.clone()),
        name: Some(name.clone()),
    }) {
        eprintln!("[{SUITE}] failed to write ownership.jsonl: {e:#}");
    }
    created.fetch_add(1, Ordering::SeqCst);

    match ctx.api.start_box(&box_id).await {
        Ok(o) => record(
            &ctx,
            &mk_event(
                &ctx,
                Some(phase),
                "start",
                Some(&name),
                o.ok,
                Some(&o),
                None,
                None,
                None,
            ),
        ),
        Err(t) => record(
            &ctx,
            &mk_event(
                &ctx,
                Some(phase),
                "start",
                Some(&name),
                false,
                None,
                Some(&t),
                None,
                None,
            ),
        ),
    }

    // Readiness polling: the endpoint is observing `running`; `failed` counts
    // as a failure; the deadline records verify_timeout.
    let deadline = t0 + Duration::from_secs(params.ready_timeout_secs);
    let mut consecutive_transport_errors = 0usize;
    let mut last_status = "configured".to_string();
    loop {
        tokio::time::sleep(Duration::from_millis(params.poll_interval_ms)).await;
        if Instant::now() >= deadline {
            record(
                &ctx,
                &mk_event(
                    &ctx,
                    Some(phase),
                    "ready",
                    Some(&name),
                    false,
                    None,
                    None,
                    Some(t0.elapsed().as_millis() as u64),
                    Some(json!({"error": "verify_timeout", "last_status": last_status})),
                ),
            );
            return;
        }
        match ctx.api.get_box(&box_id).await {
            Ok(o) if o.ok => {
                let status = o
                    .body
                    .get("status")
                    .and_then(Json::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                match status.as_str() {
                    "running" => {
                        record(
                            &ctx,
                            &mk_event(
                                &ctx,
                                Some(phase),
                                "ready",
                                Some(&name),
                                true,
                                None,
                                None,
                                Some(t0.elapsed().as_millis() as u64),
                                None,
                            ),
                        );
                        return;
                    }
                    "failed" => {
                        record(
                            &ctx,
                            &mk_event(
                                &ctx,
                                Some(phase),
                                "ready",
                                Some(&name),
                                false,
                                None,
                                None,
                                Some(t0.elapsed().as_millis() as u64),
                                Some(json!({"error": "box_failed", "status": status})),
                            ),
                        );
                        return;
                    }
                    _ => {
                        last_status = status;
                        consecutive_transport_errors = 0;
                    }
                }
            }
            Ok(o) => {
                record(
                    &ctx,
                    &mk_event(
                        &ctx,
                        Some(phase),
                        "ready",
                        Some(&name),
                        false,
                        Some(&o),
                        None,
                        None,
                        Some(json!({"error": "unexpected_status_on_get"})),
                    ),
                );
                return;
            }
            Err(t) => {
                consecutive_transport_errors += 1;
                if consecutive_transport_errors >= MAX_CONSECUTIVE_POLL_TRANSPORT_ERRORS {
                    record(
                        &ctx,
                        &mk_event(
                            &ctx,
                            Some(phase),
                            "ready",
                            Some(&name),
                            false,
                            None,
                            Some(&t),
                            Some(t0.elapsed().as_millis() as u64),
                            Some(json!({"error": "poll_transport_errors"})),
                        ),
                    );
                    return;
                }
            }
        }
    }
}

/// Cleanup: list across pages → concurrent delete → verify zero before
/// proceeding (design pitfall discipline: never start on a dirty fleet).
/// This wipes the whole org — only valid for a dedicated benchmark org.
async fn cleanup_org(ctx: &SharedCtx, params: &Params) -> Result<()> {
    let found = ctx.api.list_all_boxes(params.list_page_size).await?;
    record(
        ctx,
        &mk_event(
            ctx,
            None,
            "cleanup_list",
            None,
            true,
            None,
            None,
            None,
            Some(json!({"boxes_found": found.len()})),
        ),
    );
    let ids: Vec<String> = found
        .iter()
        .filter_map(|b| b.get("box_id").and_then(Json::as_str).map(String::from))
        .collect();
    delete_concurrent(ctx, &ids).await;
    let rest = ctx.api.list_all_boxes(params.list_page_size).await?;
    if !rest.is_empty() {
        bail!(
            "{} box(es) still exist after cleanup — refusing to start on a dirty fleet",
            rest.len()
        );
    }
    Ok(())
}

/// Delete the boxes recorded in this run's ownership ledger (concurrency 16),
/// one event per delete plus a release row.
async fn delete_owned(
    ctx: &SharedCtx,
    ids: &[String],
    name_prefix: &str,
    page_size: u32,
) -> Result<()> {
    record(
        ctx,
        &mk_event(
            ctx,
            None,
            "cleanup_owned",
            None,
            true,
            None,
            None,
            None,
            Some(json!({"to_delete": ids.len()})),
        ),
    );
    delete_concurrent(ctx, ids).await;
    let rest = ctx.api.list_all_boxes(page_size).await?;
    let leftover = rest
        .iter()
        .filter(|b| {
            b.get("name")
                .and_then(Json::as_str)
                .is_some_and(|n| n.starts_with(name_prefix))
        })
        .count();
    if leftover > 0 {
        bail!("{leftover} box(es) of this run remain after cleanup");
    }
    Ok(())
}

async fn delete_concurrent(ctx: &SharedCtx, ids: &[String]) {
    let sem = Arc::new(Semaphore::new(DELETE_CONCURRENCY));
    let mut js: JoinSet<()> = JoinSet::new();
    for id in ids {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let id = id.clone();
        js.spawn(async move {
            let _permit = permit;
            match ctx.api.delete_box(&id, true).await {
                Ok(o) => {
                    let e = mk_event(
                        &ctx,
                        None,
                        "delete",
                        Some(&id),
                        o.ok,
                        Some(&o),
                        None,
                        None,
                        None,
                    );
                    record(&ctx, &e);
                    if o.ok {
                        let row = OwnershipRow {
                            ts: now_rfc3339(),
                            suite: SUITE.into(),
                            op: "release".into(),
                            box_id: Some(id),
                            name: None,
                        };
                        if let Err(e) = ctx.rundir.ownership_row(&row) {
                            eprintln!("[{SUITE}] failed to write ownership.jsonl: {e:#}");
                        }
                    }
                }
                Err(t) => record(
                    &ctx,
                    &mk_event(
                        &ctx,
                        None,
                        "delete",
                        Some(&id),
                        false,
                        None,
                        Some(&t),
                        None,
                        None,
                    ),
                ),
            }
        });
    }
    while js.join_next().await.is_some() {}
}

/// Count reconciliation: platform list counted by name prefix vs ownership
/// ledger. The delta is just data — judgment belongs to AI.
async fn reconcile(
    ctx: &SharedCtx,
    name_prefix: &str,
    ledger_count: u64,
    page_size: u32,
) -> Result<()> {
    let all = ctx.api.list_all_boxes(page_size).await?;
    let platform_count = all
        .iter()
        .filter(|b| {
            b.get("name")
                .and_then(Json::as_str)
                .is_some_and(|n| n.starts_with(name_prefix))
        })
        .count() as u64;
    record(
        ctx,
        &mk_event(
            ctx,
            None,
            "reconcile",
            None,
            true,
            None,
            None,
            None,
            Some(json!({
                "platform_count": platform_count,
                "ledger_count": ledger_count,
                "mismatch": platform_count.abs_diff(ledger_count),
                "name_prefix": name_prefix,
            })),
        ),
    );
    Ok(())
}
