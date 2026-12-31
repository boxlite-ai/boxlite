//! `link-start-loop`: stop → start loop over a self-contained fixed fleet.
//! Each round concurrently stops the fleet, polls every member to its
//! `stopped` terminal state, concurrently starts it back, polls to
//! `running`, and records one reconciliation event comparing expected vs
//! confirmed states (diffs and stuck members counted loudly). Graceful
//! shutdown and restart from the existing disk — no dispatch, no image pull,
//! and the measured rounds deliberately never create boxes. The suite builds
//! its own fleet first (workload boxes identical to the framework's other
//! suites: create → start → running → round-0 trigger; the framework design
//! originally had it reuse `link-create-ramp`'s fleet, but that suite tears
//! its fleet down at the end, so self-contained is the implemented contract)
//! and deletes it at the end. Member stop/start failures are counts, never
//! aborts (design 3.6); only infrastructure-level transport collapse aborts
//! the suite (consecutive-transport-error discipline, as in create_ramp).

use super::common::{Member, WorkloadSpec, create_workload_box, delete_box, fleet_health, record};
use crate::api::error_kind_http;
use crate::ctx::SharedCtx;
use crate::events::{PhaseRow, now_epoch_ms, now_rfc3339};
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const SUITE: &str = "link-start-loop";
const DEFAULT_FLEET_BOXES: u64 = 10;
const DEFAULT_ROUNDS: u64 = 5;
const DEFAULT_OP_CONCURRENCY: u64 = 10;
const DEFAULT_READY_TIMEOUT_SECS: u64 = 120;
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
/// Consecutive transport errors before one member's poll gives up (the
/// per-member discipline create_ramp uses in its readiness polls).
const MAX_CONSECUTIVE_POLL_TRANSPORT_ERRORS: usize = 3;
/// Consecutive transport failures across one command stage before the suite
/// aborts: this is infrastructure-level collapse, not a member failure.
const MAX_CONSECUTIVE_STAGE_TRANSPORT_FAILURES: usize = 3;
const DELETE_CONCURRENCY: usize = 16;

const KNOWN_PARAMS: &[&str] = &[
    "fleet_boxes",
    "rounds",
    "op_concurrency",
    "ready_timeout_secs",
    "poll_interval_ms",
];

#[derive(Debug, Clone)]
struct Params {
    fleet_boxes: u64,
    rounds: u64,
    op_concurrency: u64,
    ready_timeout_secs: u64,
    poll_interval_ms: u64,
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
    let fleet_boxes = get_u64(map, "fleet_boxes").unwrap_or(DEFAULT_FLEET_BOXES);
    let rounds = get_u64(map, "rounds").unwrap_or(DEFAULT_ROUNDS);
    let op_concurrency = get_u64(map, "op_concurrency").unwrap_or(DEFAULT_OP_CONCURRENCY);
    let ready_timeout_secs =
        get_u64(map, "ready_timeout_secs").unwrap_or(DEFAULT_READY_TIMEOUT_SECS);
    let poll_interval_ms = get_u64(map, "poll_interval_ms").unwrap_or(DEFAULT_POLL_INTERVAL_MS);
    if fleet_boxes == 0 || rounds == 0 || op_concurrency == 0 || ready_timeout_secs == 0 {
        bail!("fleet_boxes / rounds / op_concurrency / ready_timeout_secs must all be > 0");
    }
    if poll_interval_ms == 0 {
        bail!("poll_interval_ms must be > 0");
    }
    Ok(Params {
        fleet_boxes,
        rounds,
        op_concurrency,
        ready_timeout_secs,
        poll_interval_ms,
    })
}

/// The two lifecycle commands the loop drives (the HTTP verbs differ, the
/// event recording is shared).
#[derive(Clone, Copy)]
enum Command {
    Stop,
    Start,
}

impl Command {
    fn op(self) -> &'static str {
        match self {
            Command::Stop => "stop",
            Command::Start => "start",
        }
    }
}

/// Per-command-stage shared counters (concurrent workers update them) plus
/// the stage's transport-collapse flag.
#[derive(Default)]
struct StageStats {
    attempted: AtomicU64,
    ok: AtomicU64,
    failed: AtomicU64,
    /// Members skipped because a collapse was already flagged.
    skipped: AtomicU64,
    consecutive_transport: AtomicUsize,
    collapse: AtomicBool,
}

impl StageStats {
    fn new() -> Arc<StageStats> {
        Arc::new(StageStats::default())
    }

    fn note_transport_failure(&self) {
        let n = self.consecutive_transport.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= MAX_CONSECUTIVE_STAGE_TRANSPORT_FAILURES {
            self.collapse.store(true, Ordering::SeqCst);
        }
    }
}

/// Per-wait-stage outcome counters.
#[derive(Default)]
struct WaitStats {
    reached: AtomicU64,
    timeout: AtomicU64,
    box_failed: AtomicU64,
    gave_up: AtomicU64,
}

impl WaitStats {
    fn new() -> Arc<WaitStats> {
        Arc::new(WaitStats::default())
    }
}

enum WaitOutcome {
    Reached,
    Timeout,
    BoxFailed,
    GaveUp,
}

/// Poll one member until it reaches `target` (`stopped` / `running`, the
/// openapi terminal states of the stop / start transitions). One terminal
/// event per member (create_ramp's ready-event pattern): reached records the
/// wait latency, every other outcome records its reason. Non-terminal states
/// (`stopping` is transient, `paused` is snapshot-related) keep polling until
/// the deadline; `failed` ends the wait immediately.
async fn poll_terminal(
    ctx: &SharedCtx,
    params: &Params,
    phase: Option<usize>,
    op_name: &str,
    m: &Member,
    target: &str,
    t0: Instant,
) -> WaitOutcome {
    let deadline = t0 + Duration::from_secs(params.ready_timeout_secs);
    let mut consecutive_transport = 0usize;
    let mut last_status = String::from("unknown");
    loop {
        if Instant::now() >= deadline {
            record(
                ctx,
                SUITE,
                phase,
                op_name,
                Some(&m.name),
                false,
                Some(format!(
                    "verify_timeout waiting for {target} (last status {last_status})"
                )),
                Some("verify_timeout".to_string()),
                None,
                Some(t0.elapsed().as_millis() as u64),
                None,
            );
            return WaitOutcome::Timeout;
        }
        tokio::time::sleep(Duration::from_millis(params.poll_interval_ms)).await;
        match ctx.api.get_box(&m.box_id).await {
            Ok(o) if o.ok => {
                let status = o
                    .body
                    .get("status")
                    .and_then(Json::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                last_status = status.clone();
                if status == target {
                    record(
                        ctx,
                        SUITE,
                        phase,
                        op_name,
                        Some(&m.name),
                        true,
                        None,
                        None,
                        None,
                        Some(t0.elapsed().as_millis() as u64),
                        None,
                    );
                    return WaitOutcome::Reached;
                }
                if status == "failed" {
                    record(
                        ctx,
                        SUITE,
                        phase,
                        op_name,
                        Some(&m.name),
                        false,
                        Some("box entered failed state".to_string()),
                        Some("box_failed".to_string()),
                        None,
                        Some(t0.elapsed().as_millis() as u64),
                        None,
                    );
                    return WaitOutcome::BoxFailed;
                }
                consecutive_transport = 0;
            }
            Ok(o) => {
                record(
                    ctx,
                    SUITE,
                    phase,
                    op_name,
                    Some(&m.name),
                    false,
                    Some(format!("unexpected HTTP {} on get", o.status)),
                    Some(error_kind_http(o.status).to_string()),
                    Some(o.status),
                    None,
                    None,
                );
                return WaitOutcome::GaveUp;
            }
            Err(t) => {
                consecutive_transport += 1;
                if consecutive_transport >= MAX_CONSECUTIVE_POLL_TRANSPORT_ERRORS {
                    record(
                        ctx,
                        SUITE,
                        phase,
                        op_name,
                        Some(&m.name),
                        false,
                        Some(format!("{t}")),
                        Some(t.kind.to_string()),
                        None,
                        Some(t0.elapsed().as_millis() as u64),
                        Some(json!({"error": "poll_transport_errors"})),
                    );
                    return WaitOutcome::GaveUp;
                }
            }
        }
    }
}

/// One command stage: issue `cmd` for every fleet member, bounded by
/// `op_concurrency`. Members whose turn comes after a collapse was flagged
/// are skipped (counted, not failed) — a collapsing control plane gets no
/// extra traffic. The returned flag tells the caller whether to abort.
async fn command_stage(
    ctx: &SharedCtx,
    params: &Params,
    phase: usize,
    fleet: &[Member],
    cmd: Command,
) -> Arc<StageStats> {
    let stats = StageStats::new();
    let sem = Arc::new(Semaphore::new(params.op_concurrency as usize));
    let mut js: JoinSet<()> = JoinSet::new();
    for m in fleet {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let m = m.clone();
        let stats = stats.clone();
        js.spawn(async move {
            let _permit = permit;
            if stats.collapse.load(Ordering::SeqCst) {
                stats.skipped.fetch_add(1, Ordering::SeqCst);
                return;
            }
            stats.attempted.fetch_add(1, Ordering::SeqCst);
            let op = cmd.op();
            let call = match cmd {
                Command::Stop => ctx.api.stop_box(&m.box_id).await,
                Command::Start => ctx.api.start_box(&m.box_id).await,
            };
            match call {
                Ok(o) => {
                    // Any HTTP response (2xx or not) proves the control plane
                    // still answers: only transport failures feed collapse.
                    stats.consecutive_transport.store(0, Ordering::SeqCst);
                    let (ok, error, _status) = super::common::outcome_parts(&o);
                    if ok {
                        stats.ok.fetch_add(1, Ordering::SeqCst);
                    } else {
                        stats.failed.fetch_add(1, Ordering::SeqCst);
                    }
                    record(
                        &ctx,
                        SUITE,
                        Some(phase),
                        op,
                        Some(&m.name),
                        ok,
                        error,
                        (!ok).then(|| error_kind_http(o.status).to_string()),
                        (!ok).then_some(o.status),
                        Some(o.latency_ms),
                        None,
                    );
                }
                Err(t) => {
                    stats.failed.fetch_add(1, Ordering::SeqCst);
                    stats.note_transport_failure();
                    record(
                        &ctx,
                        SUITE,
                        Some(phase),
                        op,
                        Some(&m.name),
                        false,
                        Some(format!("{t}")),
                        Some(t.kind.to_string()),
                        None,
                        None,
                        None,
                    );
                }
            }
        });
    }
    while js.join_next().await.is_some() {}
    stats
}

/// One wait stage: poll every member concurrently (bounded by
/// `op_concurrency`) until it reaches `target`.
async fn wait_stage(
    ctx: &SharedCtx,
    params: &Params,
    phase: usize,
    fleet: &[Member],
    op_name: &'static str,
    target: &'static str,
) -> Arc<WaitStats> {
    let stats = WaitStats::new();
    let sem = Arc::new(Semaphore::new(params.op_concurrency as usize));
    let mut js: JoinSet<()> = JoinSet::new();
    for m in fleet {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let m = m.clone();
        let stats = stats.clone();
        let params = params.clone();
        js.spawn(async move {
            let _permit = permit;
            let outcome = poll_terminal(
                &ctx,
                &params,
                Some(phase),
                op_name,
                &m,
                target,
                Instant::now(),
            )
            .await;
            let slot = match outcome {
                WaitOutcome::Reached => &stats.reached,
                WaitOutcome::Timeout => &stats.timeout,
                WaitOutcome::BoxFailed => &stats.box_failed,
                WaitOutcome::GaveUp => &stats.gave_up,
            };
            slot.fetch_add(1, Ordering::SeqCst);
        });
    }
    while js.join_next().await.is_some() {}
    stats
}

/// One stop → start round over the whole fleet: concurrent stop → poll to
/// `stopped` → concurrent start → poll to `running` → reconciliation. Only
/// infrastructure-level transport collapse returns Err.
async fn run_round(ctx: &SharedCtx, params: &Params, round: usize, fleet: &[Member]) -> Result<()> {
    let phase = round; // phases 1..N
    let started = Instant::now();
    let started_at = now_rfc3339();

    let stop_stats = command_stage(ctx, params, phase, fleet, Command::Stop).await;
    if stop_stats.collapse.load(Ordering::SeqCst) {
        return Err(anyhow!(
            "stop stage collapsed (transport failures) in round {round} — suite aborted (see ledger)"
        ));
    }
    let stop_wait = wait_stage(ctx, params, phase, fleet, "stop_wait", "stopped").await;

    let start_stats = command_stage(ctx, params, phase, fleet, Command::Start).await;
    if start_stats.collapse.load(Ordering::SeqCst) {
        return Err(anyhow!(
            "start stage collapsed (transport failures) in round {round} — suite aborted (see ledger)"
        ));
    }
    let start_wait = wait_stage(ctx, params, phase, fleet, "start_wait", "running").await;

    let fleet_n = fleet.len() as u64;
    let confirmed_running = start_wait.reached.load(Ordering::SeqCst);
    let stuck = stop_wait.timeout.load(Ordering::SeqCst)
        + stop_wait.box_failed.load(Ordering::SeqCst)
        + stop_wait.gave_up.load(Ordering::SeqCst)
        + start_wait.timeout.load(Ordering::SeqCst)
        + start_wait.box_failed.load(Ordering::SeqCst)
        + start_wait.gave_up.load(Ordering::SeqCst);

    // Reconciliation: expected state after a round is every member `running`;
    // the delta is data — judgment belongs to AI (design 3.6).
    record(
        ctx,
        SUITE,
        None,
        "round_reconcile",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "round": round,
            "fleet": fleet_n,
            "stop_attempted": stop_stats.attempted.load(Ordering::SeqCst),
            "stop_ok": stop_stats.ok.load(Ordering::SeqCst),
            "stop_failed": stop_stats.failed.load(Ordering::SeqCst),
            "stop_skipped": stop_stats.skipped.load(Ordering::SeqCst),
            "stopped_confirmed": stop_wait.reached.load(Ordering::SeqCst),
            "stop_timeout": stop_wait.timeout.load(Ordering::SeqCst),
            "stop_box_failed": stop_wait.box_failed.load(Ordering::SeqCst),
            "stop_gave_up": stop_wait.gave_up.load(Ordering::SeqCst),
            "start_attempted": start_stats.attempted.load(Ordering::SeqCst),
            "start_ok": start_stats.ok.load(Ordering::SeqCst),
            "start_failed": start_stats.failed.load(Ordering::SeqCst),
            "start_skipped": start_stats.skipped.load(Ordering::SeqCst),
            "running_confirmed": confirmed_running,
            "start_timeout": start_wait.timeout.load(Ordering::SeqCst),
            "start_box_failed": start_wait.box_failed.load(Ordering::SeqCst),
            "start_gave_up": start_wait.gave_up.load(Ordering::SeqCst),
            "diffs": fleet_n.saturating_sub(confirmed_running),
            "stuck": stuck,
            "round_wall_ms": started.elapsed().as_millis() as u64,
        })),
    );
    ctx.rundir
        .phase_row(&PhaseRow {
            run: ctx.run_id.clone(),
            suite: SUITE.into(),
            phase,
            params: json!({
                "round": round,
                "fleet_boxes": fleet_n,
                "op_concurrency": params.op_concurrency,
                "ready_timeout_secs": params.ready_timeout_secs,
                "poll_interval_ms": params.poll_interval_ms,
            }),
            started_at,
            ended_at: now_rfc3339(),
            issued: stop_stats.attempted.load(Ordering::SeqCst),
            note: None,
        })
        .context("failed to write phases.jsonl")?;
    Ok(())
}

/// Phase 0: build this suite's own fleet — identical workload boxes
/// (round-0 triggered), bounded by `op_concurrency`.
async fn build_fleet(
    ctx: &SharedCtx,
    params: &Params,
    workload: &WorkloadSpec,
    round0_id: u64,
) -> Vec<Member> {
    let sem = Arc::new(Semaphore::new(params.op_concurrency as usize));
    let mut js: JoinSet<Result<Member, ()>> = JoinSet::new();
    for i in 0..params.fleet_boxes {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let workload = workload.clone();
        let params = params.clone();
        let name = format!("blb-{}-lsl-{}", ctx.run_id, i);
        js.spawn(async move {
            let _permit = permit;
            create_workload_box(
                &ctx,
                SUITE,
                Some(0),
                &name,
                &workload,
                round0_id,
                params.ready_timeout_secs,
                params.poll_interval_ms,
            )
            .await
        });
    }
    let mut fleet = Vec::new();
    while let Some(res) = js.join_next().await {
        if let Ok(Ok(m)) = res {
            fleet.push(m);
        }
    }
    fleet
}

/// Delete every box this suite created (release rows written by the shared
/// delete helper), then verify none remain by name prefix.
async fn cleanup_fleet(ctx: &SharedCtx, fleet: &[Member], name_prefix: &str) -> Result<()> {
    record(
        ctx,
        SUITE,
        None,
        "cleanup_owned",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({"to_delete": fleet.len()})),
    );
    let sem = Arc::new(Semaphore::new(DELETE_CONCURRENCY));
    let mut js: JoinSet<()> = JoinSet::new();
    for m in fleet {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let id = m.box_id.clone();
        js.spawn(async move {
            let _permit = permit;
            delete_box(&ctx, SUITE, None, &id).await;
        });
    }
    while js.join_next().await.is_some() {}
    let rest = ctx.api.list_all_boxes(100).await?;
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

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;
    let name_prefix = format!("blb-{}-lsl-", ctx.run_id);
    let round0_id = now_epoch_ms() as u64;
    let workload = WorkloadSpec::build(&ctx, SUITE, json!({}))?;

    // Phase 0: fleet build. A partial build shrinks the fleet and is recorded
    // (counts, not verdicts); an empty fleet cannot cycle at all.
    let build_started_at = now_rfc3339();
    let fleet = build_fleet(&ctx, &params, &workload, round0_id).await;
    let created = fleet.len();
    record(
        &ctx,
        SUITE,
        None,
        "fleet_up",
        None,
        created == params.fleet_boxes as usize,
        None,
        None,
        None,
        None,
        Some(json!({
            "target": params.fleet_boxes, "created": created,
            "name_prefix": name_prefix,
        })),
    );
    if fleet.is_empty() {
        bail!("fleet build produced no usable boxes");
    }
    ctx.rundir
        .phase_row(&PhaseRow {
            run: ctx.run_id.clone(),
            suite: SUITE.into(),
            phase: 0,
            params: json!({
                "stage": "fleet_build",
                "fleet_boxes": params.fleet_boxes,
                "op_concurrency": params.op_concurrency,
                "ready_timeout_secs": params.ready_timeout_secs,
                "poll_interval_ms": params.poll_interval_ms,
            }),
            started_at: build_started_at,
            ended_at: now_rfc3339(),
            issued: created as u64,
            note: None,
        })
        .context("failed to write phases.jsonl")?;

    // Rounds 1..N. Transport collapse aborts the loop; cleanup still runs so
    // the suite never orphans the fleet it built.
    let mut rounds_done = 0u64;
    let mut rounds_error: Option<anyhow::Error> = None;
    for round in 1..=params.rounds {
        match run_round(&ctx, &params, round as usize, &fleet).await {
            Ok(()) => rounds_done += 1,
            Err(e) => {
                rounds_error = Some(e);
                break;
            }
        }
    }

    // Terminal fleet health BEFORE cleanup: the state the rounds ended in.
    // After cleanup every member is deleted and the check would be vacuous.
    let health = fleet_health(&ctx, &fleet, 100).await?;
    record(
        &ctx,
        SUITE,
        None,
        "lsl_summary",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "rounds": params.rounds, "rounds_done": rounds_done,
            "fleet_boxes": created, "health": health,
        })),
    );

    let cleanup_result = cleanup_fleet(&ctx, &fleet, &name_prefix).await;

    if let Some(e) = rounds_error {
        return Err(e);
    }

    println!(
        "[{SUITE}] done: {rounds_done}/{} stop→start rounds over a fleet of {created}, \
fleet end running {}",
        params.rounds,
        health.get("running").and_then(Json::as_u64).unwrap_or(0)
    );
    cleanup_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_param_is_rejected() {
        let mut map = BTreeMap::new();
        map.insert("boxes".to_string(), json!(5));
        let err = validate_params(&map).unwrap_err().to_string();
        assert!(err.contains("does not recognize"), "actual error: {err}");
    }

    #[test]
    fn zero_values_are_rejected() {
        let cases: Vec<(&str, Json)> = vec![
            ("fleet_boxes", json!(0)),
            ("rounds", json!(0)),
            ("op_concurrency", json!(0)),
            ("ready_timeout_secs", json!(0)),
            ("poll_interval_ms", json!(0)),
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
        assert_eq!(p.fleet_boxes, DEFAULT_FLEET_BOXES);
        assert_eq!(p.rounds, DEFAULT_ROUNDS);
        assert_eq!(p.op_concurrency, DEFAULT_OP_CONCURRENCY);
        assert_eq!(p.ready_timeout_secs, DEFAULT_READY_TIMEOUT_SECS);
        assert_eq!(p.poll_interval_ms, DEFAULT_POLL_INTERVAL_MS);
    }

    #[test]
    fn command_ops_are_named_stop_and_start() {
        assert_eq!(Command::Stop.op(), "stop");
        assert_eq!(Command::Start.op(), "start");
    }
}
