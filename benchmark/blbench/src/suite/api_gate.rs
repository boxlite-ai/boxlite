//! `link-api-gate`: control-plane API daily gate. Two fixed-rate tiers —
//! `smoke` (low rate, short) then `average` (sustained) — drive read-only
//! endpoints only (`list_boxes_page` and `get_box`), paced by the open-model
//! fixed-arrival-rate scheduler; `get_box` targets a box id taken from a
//! prior listing and skips while the org has no boxes. One event per request
//! carries the standard ledger fields; generic counts only — no thresholds,
//! no verdicts (design 3.6, judgment belongs to AI). A runtime fuse bounds
//! the damage: when `fuse_consecutive_failures` consecutive ops within a
//! tier fail, the tier aborts with a loud `fuse` event and the run continues
//! with the next tier.

use crate::api::{TransportFailure, error_kind_http};
use crate::ctx::SharedCtx;
use crate::events::{PhaseRow, now_rfc3339};
use crate::sched::run_arrival;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit};

const SUITE: &str = "link-api-gate";
const DEFAULT_SMOKE_RATE: f64 = 5.0;
const DEFAULT_SMOKE_DURATION_SECS: u64 = 60;
const DEFAULT_AVERAGE_RATE: f64 = 20.0;
const DEFAULT_AVERAGE_DURATION_SECS: u64 = 300;
const DEFAULT_MAX_INFLIGHT: u64 = 100;
const DEFAULT_FUSE_CONSECUTIVE_FAILURES: u64 = 50;
const DEFAULT_LIST_PAGE_SIZE: u32 = 100;

const KNOWN_PARAMS: &[&str] = &[
    "smoke_rate",
    "smoke_duration_secs",
    "average_rate",
    "average_duration_secs",
    "max_inflight",
    "fuse_consecutive_failures",
    "list_page_size",
];

#[derive(Debug, Clone)]
struct Params {
    smoke_rate: f64,
    smoke_duration_secs: u64,
    average_rate: f64,
    average_duration_secs: u64,
    max_inflight: u64,
    fuse_consecutive_failures: usize,
    list_page_size: u32,
}

fn get_f64(map: &BTreeMap<String, Json>, key: &str) -> Option<f64> {
    map.get(key).and_then(Json::as_f64)
}
fn get_u64(map: &BTreeMap<String, Json>, key: &str) -> Option<u64> {
    map.get(key).and_then(Json::as_u64)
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
                "{SUITE} does not recognize parameter `{k}` (valid: {})",
                KNOWN_PARAMS.join(", ")
            );
        }
    }
    let smoke_rate = get_f64(map, "smoke_rate").unwrap_or(DEFAULT_SMOKE_RATE);
    let smoke_duration_secs =
        get_u64(map, "smoke_duration_secs").unwrap_or(DEFAULT_SMOKE_DURATION_SECS);
    let average_rate = get_f64(map, "average_rate").unwrap_or(DEFAULT_AVERAGE_RATE);
    let average_duration_secs =
        get_u64(map, "average_duration_secs").unwrap_or(DEFAULT_AVERAGE_DURATION_SECS);
    let max_inflight = get_u64(map, "max_inflight").unwrap_or(DEFAULT_MAX_INFLIGHT);
    let fuse_consecutive_failures = get_u64(map, "fuse_consecutive_failures")
        .unwrap_or(DEFAULT_FUSE_CONSECUTIVE_FAILURES) as usize;
    let list_page_size =
        get_u64(map, "list_page_size").unwrap_or(DEFAULT_LIST_PAGE_SIZE as u64) as u32;
    if smoke_rate <= 0.0 || average_rate <= 0.0 {
        bail!("smoke_rate / average_rate must be positive numbers");
    }
    if smoke_duration_secs == 0 || average_duration_secs == 0 {
        bail!("smoke_duration_secs / average_duration_secs must be > 0");
    }
    if max_inflight == 0 {
        bail!("max_inflight must be > 0");
    }
    if fuse_consecutive_failures == 0 {
        bail!("fuse_consecutive_failures must be > 0");
    }
    if list_page_size == 0 {
        bail!("list_page_size must be > 0");
    }
    Ok(Params {
        smoke_rate,
        smoke_duration_secs,
        average_rate,
        average_duration_secs,
        max_inflight,
        fuse_consecutive_failures,
        list_page_size,
    })
}

/// Box ids from a list response body (`boxes[].box_id`); empty on any shape
/// mismatch. A listing whose body cannot be parsed still counts as a
/// successful request — the extraction only feeds the get-op id cache.
fn extract_box_ids(body: &Json) -> Vec<String> {
    body.get("boxes")
        .and_then(Json::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("box_id").and_then(Json::as_str).map(String::from))
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Per-tier shared state: request counters, the box-id cache the get ops
/// draw from (refreshed by successful listings), and the runtime fuse.
struct TierState {
    /// Requests actually issued (skipped get ops do not count).
    issued: AtomicU64,
    ok: AtomicU64,
    failed: AtomicU64,
    skipped_gets: AtomicU64,
    /// In-flight jobs (the phase settles only after this drains).
    pending: AtomicUsize,
    consecutive_failures: AtomicUsize,
    ids: Mutex<Vec<String>>,
    fused: AtomicBool,
    notify: Notify,
}

impl TierState {
    fn new() -> TierState {
        TierState {
            issued: AtomicU64::new(0),
            ok: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            skipped_gets: AtomicU64::new(0),
            pending: AtomicUsize::new(0),
            consecutive_failures: AtomicUsize::new(0),
            ids: Mutex::new(Vec::new()),
            fused: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
}

/// One failed request: bump the tier's consecutive-failure counter and trip
/// the fuse when the limit is crossed. The tripping job records the loud
/// `fuse` event (tier name + counts so far) once and wakes the tier runner.
fn note_failure(ctx: &SharedCtx, params: &Params, state: &TierState, phase: usize, tier: &str) {
    let n = state.consecutive_failures.fetch_add(1, Ordering::SeqCst) + 1;
    if n < params.fuse_consecutive_failures {
        return;
    }
    if state.fused.swap(true, Ordering::SeqCst) {
        return; // already tripped by a concurrent job
    }
    super::common::record(
        ctx,
        SUITE,
        Some(phase),
        "fuse",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "tier": tier,
            "consecutive_failures": n,
            "limit": params.fuse_consecutive_failures,
            "issued": state.issued.load(Ordering::SeqCst),
            "ok": state.ok.load(Ordering::SeqCst),
            "failed": state.failed.load(Ordering::SeqCst),
        })),
    );
    state.notify.notify_one();
}

fn record_outcome(
    ctx: &SharedCtx,
    phase: usize,
    op: &str,
    box_name: Option<&str>,
    out: &crate::api::Outcome,
) {
    let (ok, error, _status) = super::common::outcome_parts(out);
    super::common::record(
        ctx,
        SUITE,
        Some(phase),
        op,
        box_name,
        ok,
        error,
        (!ok).then(|| error_kind_http(out.status).to_string()),
        (!ok).then_some(out.status),
        Some(out.latency_ms),
        None,
    );
}

fn record_transport(
    ctx: &SharedCtx,
    phase: usize,
    op: &str,
    box_name: Option<&str>,
    t: &TransportFailure,
) {
    super::common::record(
        ctx,
        SUITE,
        Some(phase),
        op,
        box_name,
        false,
        Some(format!("{t}")),
        Some(t.kind.to_string()),
        None,
        None,
        None,
    );
}

/// One gated request: even seq drives `gate_list` (whose body refreshes the
/// id cache), odd seq drives `gate_get` against a listed box id. Get ops are
/// skipped while the org has no boxes. Requests already in flight when the
/// fuse tripped still complete; a job that starts after the trip is a no-op.
async fn gate_op(
    ctx: &SharedCtx,
    params: &Params,
    state: &TierState,
    phase: usize,
    tier: &'static str,
    seq: u64,
) {
    if state.fused.load(Ordering::SeqCst) {
        return; // tier is aborting: no further requests
    }
    if seq.is_multiple_of(2) {
        state.issued.fetch_add(1, Ordering::SeqCst);
        match ctx.api.list_boxes_page(params.list_page_size, "").await {
            Ok(out) => {
                if out.ok {
                    let ids = extract_box_ids(&out.body);
                    if !ids.is_empty() {
                        *state.ids.lock().expect("ids mutex poisoned") = ids;
                    }
                    state.ok.fetch_add(1, Ordering::SeqCst);
                    state.consecutive_failures.store(0, Ordering::SeqCst);
                } else {
                    state.failed.fetch_add(1, Ordering::SeqCst);
                }
                record_outcome(ctx, phase, "gate_list", None, &out);
                if !out.ok {
                    note_failure(ctx, params, state, phase, tier);
                }
            }
            Err(t) => {
                state.failed.fetch_add(1, Ordering::SeqCst);
                record_transport(ctx, phase, "gate_list", None, &t);
                note_failure(ctx, params, state, phase, tier);
            }
        }
    } else {
        let id = {
            let ids = state.ids.lock().expect("ids mutex poisoned").clone();
            (!ids.is_empty()).then(|| ids[(seq as usize) % ids.len()].clone())
        };
        let Some(id) = id else {
            state.skipped_gets.fetch_add(1, Ordering::SeqCst);
            return;
        };
        state.issued.fetch_add(1, Ordering::SeqCst);
        match ctx.api.get_box(&id).await {
            Ok(out) => {
                if out.ok {
                    state.ok.fetch_add(1, Ordering::SeqCst);
                    state.consecutive_failures.store(0, Ordering::SeqCst);
                } else {
                    state.failed.fetch_add(1, Ordering::SeqCst);
                }
                record_outcome(ctx, phase, "gate_get", Some(&id), &out);
                if !out.ok {
                    note_failure(ctx, params, state, phase, tier);
                }
            }
            Err(t) => {
                state.failed.fetch_add(1, Ordering::SeqCst);
                record_transport(ctx, phase, "gate_get", Some(&id), &t);
                note_failure(ctx, params, state, phase, tier);
            }
        }
    }
}

/// One gate tier at a fixed arrival rate. The scheduler issues until the
/// window ends; the fuse watcher aborts issuing early when the fuse trips
/// (the scheduler future is dropped mid-pacing and in-flight requests are
/// left to finish). Returns after every in-flight request settled.
async fn run_tier(
    ctx: &SharedCtx,
    params: &Params,
    phase: usize,
    tier: &'static str,
    rate: f64,
    secs: u64,
) -> Result<Arc<TierState>> {
    let state = Arc::new(TierState::new());
    let started_at = now_rfc3339();
    let issue: crate::sched::IssueFn = {
        let ctx = ctx.clone();
        let state = state.clone();
        let params = params.clone();
        Box::new(move |seq: u64, permit: OwnedSemaphorePermit| {
            // Counted before spawn (create-ramp settle discipline): the
            // settle loop must never observe zero while a task is pending.
            state.pending.fetch_add(1, Ordering::SeqCst);
            let ctx = ctx.clone();
            let state = state.clone();
            let params = params.clone();
            let pending_in_job = state.clone();
            Box::pin(async move {
                let _permit = permit;
                gate_op(&ctx, &params, &state, phase, tier, seq).await;
                pending_in_job.pending.fetch_sub(1, Ordering::SeqCst);
            })
        })
    };
    let fuse_watch = {
        let state = state.clone();
        async move {
            loop {
                if state.fused.load(Ordering::SeqCst) {
                    break;
                }
                state.notify.notified().await;
            }
        }
    };
    tokio::select! {
        _ = run_arrival(rate, Duration::from_secs(secs), params.max_inflight as usize, u64::MAX, issue) => {}
        _ = fuse_watch => {}
    }
    // Settle at tier end: every issued request finished (or timed out) before
    // the phase closes — same discipline as create_ramp's phase settle.
    while state.pending.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let issued = state.issued.load(Ordering::SeqCst);
    let fused = state.fused.load(Ordering::SeqCst);
    super::common::record(
        ctx,
        SUITE,
        Some(phase),
        "tier_summary",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "tier": tier, "rate": rate, "secs": secs,
            "issued": issued,
            "ok": state.ok.load(Ordering::SeqCst),
            "failed": state.failed.load(Ordering::SeqCst),
            "skipped_gets": state.skipped_gets.load(Ordering::SeqCst),
            "fused": fused,
        })),
    );
    ctx.rundir
        .phase_row(&PhaseRow {
            run: ctx.run_id.clone(),
            suite: SUITE.into(),
            phase,
            params: json!({
                "tier": tier, "rate": rate, "secs": secs,
                "max_inflight": params.max_inflight,
                "fuse_consecutive_failures": params.fuse_consecutive_failures,
                "list_page_size": params.list_page_size,
            }),
            started_at,
            ended_at: now_rfc3339(),
            issued,
            note: fused.then(|| format!("{tier} tier aborted by the runtime fuse")),
        })
        .context("failed to write phases.jsonl")?;
    Ok(state)
}

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;

    let tiers = [
        (
            0usize,
            "smoke",
            params.smoke_rate,
            params.smoke_duration_secs,
        ),
        (
            1usize,
            "average",
            params.average_rate,
            params.average_duration_secs,
        ),
    ];
    for (phase, tier, rate, secs) in tiers {
        run_tier(&ctx, &params, phase, tier, rate, secs).await?;
    }

    println!("[{SUITE}] done: two tiers issued, report holds the per-op rates and latencies");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_param_is_rejected() {
        let mut map = BTreeMap::new();
        map.insert("rates".to_string(), json!(5));
        let err = validate_params(&map).unwrap_err().to_string();
        assert!(err.contains("does not recognize"), "actual error: {err}");
    }

    #[test]
    fn zero_and_negative_values_are_rejected() {
        let cases: Vec<(&str, Json)> = vec![
            ("smoke_rate", json!(0.0)),
            ("smoke_rate", json!(-1.0)),
            ("smoke_duration_secs", json!(0)),
            ("average_rate", json!(0.0)),
            ("average_rate", json!(-1.0)),
            ("average_duration_secs", json!(0)),
            ("max_inflight", json!(0)),
            ("fuse_consecutive_failures", json!(0)),
            ("list_page_size", json!(0)),
        ];
        for (key, val) in cases {
            let mut map = BTreeMap::new();
            map.insert(key.to_string(), val.clone());
            assert!(
                validate_params(&map).is_err(),
                "{key}={val} must be rejected"
            );
        }
    }

    #[test]
    fn defaults_apply_when_params_are_empty() {
        let p = parse_params(&BTreeMap::new()).unwrap();
        assert_eq!(p.smoke_rate, DEFAULT_SMOKE_RATE);
        assert_eq!(p.smoke_duration_secs, DEFAULT_SMOKE_DURATION_SECS);
        assert_eq!(p.average_rate, DEFAULT_AVERAGE_RATE);
        assert_eq!(p.average_duration_secs, DEFAULT_AVERAGE_DURATION_SECS);
        assert_eq!(p.max_inflight, DEFAULT_MAX_INFLIGHT);
        assert_eq!(
            p.fuse_consecutive_failures,
            DEFAULT_FUSE_CONSECUTIVE_FAILURES as usize
        );
        assert_eq!(p.list_page_size, DEFAULT_LIST_PAGE_SIZE);
    }

    #[test]
    fn box_ids_are_extracted_from_list_bodies() {
        let body = json!({
            "boxes": [
                {"box_id": "a", "name": "x"},
                {"name": "no id"},
                {"box_id": ""},
                {"box_id": "b"}
            ],
            "next_page_token": ""
        });
        assert_eq!(
            extract_box_ids(&body),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(extract_box_ids(&json!({})).is_empty());
    }
}
