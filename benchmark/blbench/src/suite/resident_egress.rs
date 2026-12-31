//! `b500-suite1-resident-egress` (ported from b2000 S1 / ENG-2654): build the
//! resident fleet at target density, settle, fire one shared manual round,
//! wait out the window, collect, and record coverage / completeness /
//! per-box egress success counts. The fleet is kept afterwards (churn and
//! reimage reuse it). Per design 3.6 this suite records generic counts and
//! hands judgment to AI: zero-sample / zero-success / missing / incomplete
//! boxes are counted and named, never verdict-ed here.

use super::common::{WorkloadSpec, create_workload_box, record, save_fleet};
use crate::ctx::SharedCtx;
use crate::events::PhaseRow;
use crate::probe::{self, Member};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::time::Duration;

const SUITE: &str = "b500-suite1-resident-egress";

const KNOWN_PARAMS: &[&str] = &[
    "target_boxes",
    "create_concurrency",
    "settle_secs",
    "window_secs",
    "collect_concurrency",
    "exec_timeout_secs",
    "workload_duration_secs",
    "poll_interval_ms",
    "probe_url",
];

#[derive(Debug, Clone)]
struct Params {
    target_boxes: u64,
    create_concurrency: u64,
    settle_secs: u64,
    window_secs: u64, // 0 = derive from workload duration
    collect_concurrency: u64,
    #[allow(dead_code)]
    exec_timeout_secs: u64,
    workload_duration_secs: u32,
    #[allow(dead_code)]
    poll_interval_ms: u64,
    probe_url: String,
}

fn get_u64(map: &BTreeMap<String, Json>, key: &str) -> Option<u64> {
    map.get(key).and_then(Json::as_u64)
}
fn get_str<'a>(map: &'a BTreeMap<String, Json>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Json::as_str)
}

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
    let target_boxes = get_u64(map, "target_boxes").unwrap_or(500);
    let create_concurrency = get_u64(map, "create_concurrency").unwrap_or(50);
    let collect_concurrency = get_u64(map, "collect_concurrency").unwrap_or(100);
    if target_boxes == 0 || create_concurrency == 0 || collect_concurrency == 0 {
        bail!("target_boxes / create_concurrency / collect_concurrency must all be > 0");
    }
    let workload_duration_secs = get_u64(map, "workload_duration_secs").unwrap_or(60);
    if !(10..=7200).contains(&workload_duration_secs) {
        bail!("workload_duration_secs must be within 10..=7200, got {workload_duration_secs}");
    }
    let probe_url = get_str(map, "probe_url")
        .unwrap_or("http://connectivitycheck.gstatic.com/generate_204")
        .to_string();
    Ok(Params {
        target_boxes,
        create_concurrency,
        settle_secs: get_u64(map, "settle_secs").unwrap_or(30),
        window_secs: get_u64(map, "window_secs").unwrap_or(0),
        collect_concurrency,
        exec_timeout_secs: get_u64(map, "exec_timeout_secs").unwrap_or(150),
        workload_duration_secs: workload_duration_secs as u32,
        poll_interval_ms: get_u64(map, "poll_interval_ms").unwrap_or(1000),
        probe_url,
    })
}

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;
    let name_prefix = format!("blb-{}-", ctx.run_id);
    let round0_id = crate::events::now_epoch_ms() as u64;

    let workload = WorkloadSpec::build(
        &ctx,
        SUITE,
        json!({
            "WORKLOAD_DURATION": params.workload_duration_secs.to_string(),
            "WORKLOAD_PROBE_URL": params.probe_url,
        }),
    )?;

    // Build the resident fleet: bounded-concurrency creations, each box's
    // readiness being the round-0 FIFO trigger (exec works + supervisor
    // alive + first round launched, in one step).
    let fleet_started_at = crate::events::now_rfc3339();
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(
        params.create_concurrency as usize,
    ));
    let mut jobs = tokio::task::JoinSet::new();
    for seq in 0..params.target_boxes {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let workload = workload.clone();
        let name = format!("blb-{}-s1-{}", ctx.run_id, seq);
        jobs.spawn(async move {
            let _permit = permit;
            create_workload_box(&ctx, SUITE, Some(0), &name, &workload, round0_id, 150, 1000).await
        });
    }
    let mut fleet: Vec<Member> = Vec::new();
    let mut ready = 0usize;
    while let Some(res) = jobs.join_next().await {
        if let Ok(Ok(m)) = res {
            fleet.push(m);
            ready += 1;
        }
    }
    let created = fleet.len();
    record(
        &ctx,
        SUITE,
        None,
        "fleet_up",
        None,
        created == params.target_boxes as usize,
        None,
        None,
        None,
        None,
        Some(json!({
            "target": params.target_boxes, "created": created, "ready": ready,
            "name_prefix": name_prefix,
        })),
    );
    if fleet.is_empty() {
        bail!("fleet build produced no usable boxes");
    }
    save_fleet(&ctx, &workload, &fleet)?;

    if params.settle_secs > 0 {
        tokio::time::sleep(Duration::from_secs(params.settle_secs)).await;
    }

    // One shared manual round. (Round 0 started at scattered create times and
    // must never be summed into one steady window — b2000 contract.)
    let test_id = crate::events::now_epoch_ms() as u64;
    let dir = ctx.rundir.root.join("workload");
    let trigger = probe::trigger(
        &ctx,
        SUITE,
        Some(1),
        &fleet,
        &[test_id],
        params.collect_concurrency as usize,
    )
    .await?;
    record(
        &ctx,
        SUITE,
        None,
        "round_trigger",
        None,
        trigger.n_failed == 0 && trigger.n_skipped_unconfirmed == 0,
        None,
        None,
        None,
        None,
        Some(json!({"test_id": test_id, "n_boxes": trigger.n_boxes,
            "n_failed": trigger.n_failed, "n_skipped_unconfirmed": trigger.n_skipped_unconfirmed})),
    );

    // Observation window: two full rounds plus the trigger-spread margin when
    // derived — the manual round can queue behind the create-time round 0.
    let window_secs = if params.window_secs == 0 {
        u64::from(params.workload_duration_secs) * 2 + 60
    } else {
        params.window_secs
    };
    let _window_start = crate::events::now_epoch_ms() as u64;
    tokio::time::sleep(Duration::from_secs(window_secs)).await;

    let _stats = probe::collect(
        &ctx,
        SUITE,
        Some(2),
        &fleet,
        &[test_id],
        &dir,
        params.collect_concurrency as usize,
    )
    .await?;

    // Judge-free coverage counts (design 3.6): per-box round stats recorded,
    // zero-sample / zero-success / missing / incomplete boxes named.
    let mut rows = Vec::new();
    let (mut attempts, mut successes) = (0usize, 0usize);
    let (mut with_file, mut missing, mut incomplete, mut zero_sample, mut zero_success) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for m in &fleet {
        let Some(round) = probe::read_round(&dir, &m.name, test_id)? else {
            missing += 1;
            continue;
        };
        with_file += 1;
        attempts += round.attempts;
        successes += round.successes;
        if !round.complete {
            incomplete += 1;
        } else if round.attempts == 0 {
            zero_sample += 1;
        } else if round.successes == 0 {
            zero_success += 1;
        }
        rows.push(
            json!({"name": m.name, "box_id": m.box_id, "attempts": round.attempts,
            "successes": round.successes, "complete": round.complete,
            "rate": (round.attempts > 0).then_some(round.successes as f64 / round.attempts as f64)}),
        );
    }
    let payload = json!({"test_id": test_id, "boxes": rows});
    std::fs::write(
        ctx.rundir.root.join("s1_boxes.json"),
        serde_json::to_string_pretty(&payload)?,
    )?;
    let rate = (attempts > 0).then_some(successes as f64 / attempts as f64);
    record(
        &ctx,
        SUITE,
        None,
        "round_summary",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "test_id": test_id,
            "boxes_with_file": with_file, "missing": missing, "incomplete": incomplete,
            "zero_sample": zero_sample, "zero_success": zero_success,
            "attempts": attempts, "successes": successes, "success_rate": rate,
            "probe_target": params.probe_url,
            "window_secs": window_secs,
        })),
    );

    ctx.rundir
        .phase_row(&PhaseRow {
            run: ctx.run_id.clone(),
            suite: SUITE.into(),
            phase: 0,
            params: json!({"target_boxes": params.target_boxes,
                "create_concurrency": params.create_concurrency,
                "workload_duration_secs": params.workload_duration_secs,
                "window_secs": window_secs, "probe_url": params.probe_url}),
            started_at: fleet_started_at,
            ended_at: crate::events::now_rfc3339(),
            issued: created as u64,
            note: None,
        })
        .context("failed to write phases.jsonl")?;

    println!(
        "[{SUITE}] done: fleet {created}/{} (ready {ready}), round {test_id}: {with_file} files, \
{missing} missing, {incomplete} incomplete, {zero_sample} zero-sample, {zero_success} zero-success; \
attempts {attempts}, successes {successes}, rate {}",
        params.target_boxes,
        rate.unwrap_or(f64::NAN),
    );
    Ok(())
}
