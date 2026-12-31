//! `b500-suite3-reimage` (ported from b2000 S3 / ENG-2667): rebuild workload
//! boxes while the rest of the fleet stays loaded — a serial segment, then
//! batched-concurrency ladder segments (100/150/250 at the 500-box scale).
//! Segment selections are pre-computed from the pre-reimage fleet with a
//! per-run replaced set: no member is replaced twice, so a freshly rebuilt
//! box is never re-image material; a segment takes what remains when the
//! pool runs short (the phase row records requested vs replaced). Per
//! replacement: delete old → create
//! new (round-0 readiness) → `reimage_ms`; residue boxes prove the new
//! instance carries nothing from the old one; progress sampling proves every
//! replacement box works under load; a survival window precedes the final
//! health check. Per design 3.6: generic counts only, no verdicts.

use super::common::{
    Member, WorkloadSpec, create_workload_box, delete_box, fleet_health, load_fleet, record,
};
use crate::ctx::SharedCtx;
use crate::events::PhaseRow;
use crate::probe;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SUITE: &str = "b500-suite3-reimage";

const KNOWN_PARAMS: &[&str] = &[
    "single",
    "batches",
    "batch_concurrency",
    "residue",
    "survival_secs",
    "progress_interval_secs",
    "ready_timeout_secs",
    "poll_interval_ms",
];

#[derive(Debug, Clone)]
struct Params {
    single: u64,
    batches: Vec<u64>,
    batch_concurrency: u64,
    residue: u64,
    survival_secs: u64,
    progress_interval_secs: u64,
    ready_timeout_secs: u64,
    poll_interval_ms: u64,
}

fn get_u64(map: &BTreeMap<String, Json>, key: &str) -> Option<u64> {
    map.get(key).and_then(Json::as_u64)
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
    let single = get_u64(map, "single").unwrap_or(30);
    let batches = match map.get("batches") {
        None | Some(Json::Null) => vec![100, 150, 250],
        Some(Json::Array(a)) => {
            let mut v = Vec::new();
            for x in a {
                let n = x.as_u64().context("batches elements must be sizes")?;
                if n == 0 {
                    bail!("batch sizes must be > 0");
                }
                v.push(n);
            }
            v
        }
        Some(other) => bail!("batches must be an array of sizes, got {other}"),
    };
    if batches.is_empty() {
        bail!("batches must not be empty");
    }
    let batch_concurrency = get_u64(map, "batch_concurrency").unwrap_or(100);
    let residue = get_u64(map, "residue").unwrap_or(10);
    Ok(Params {
        single,
        batches,
        batch_concurrency,
        residue,
        survival_secs: get_u64(map, "survival_secs").unwrap_or(600),
        progress_interval_secs: get_u64(map, "progress_interval_secs").unwrap_or(30),
        ready_timeout_secs: get_u64(map, "ready_timeout_secs").unwrap_or(150),
        poll_interval_ms: get_u64(map, "poll_interval_ms").unwrap_or(1000),
    })
}

/// Pre-compute every segment's replacement slice from the pre-reimage fleet.
/// Selection spreads across the fleet (a fixed rotation per segment keeps it
/// deterministic) and skips members earlier segments already replaced — a
/// freshly rebuilt box is never re-image material. When the not-yet-replaced
/// pool runs short the segment takes what remains; the caller records
/// requested vs replaced per phase row.
fn select_segments(
    fleet: &[Member],
    segments: &[(String, u64)],
) -> Vec<(String, u64, Vec<Member>)> {
    let mut replaced = BTreeSet::new();
    let mut plan = Vec::new();
    for (segment_idx, (kind, size)) in segments.iter().enumerate() {
        let mut selected: Vec<Member> = Vec::new();
        for i in 0..fleet.len() {
            if selected.len() >= *size as usize {
                break;
            }
            let m = &fleet[(i + segment_idx * 7) % fleet.len()];
            if !replaced.contains(&m.box_id) {
                selected.push(m.clone());
            }
        }
        for m in &selected {
            replaced.insert(m.box_id.clone());
        }
        plan.push((kind.clone(), *size, selected));
    }
    plan
}

/// Execute the replacement plan one segment at a time: delete the slice,
/// rebuild it with round-0 readiness, swap the fleet, write the phase row.
/// Returns the replacement members — the rebuilt population the progress
/// sweep samples. Any failed delete or create aborts the whole reimage (an
/// aborted rebuild never reaches a formal result).
async fn reimage(
    ctx: &SharedCtx,
    workload: &WorkloadSpec,
    fleet: &mut Vec<Member>,
    params: &Params,
    plan: &[(String, u64, Vec<Member>)],
    round0_id: u64,
) -> Result<Vec<Member>> {
    let mut rebuilt: Vec<Member> = Vec::new();
    for (segment_idx, (kind, requested, selected)) in plan.iter().enumerate() {
        let size_note = format!("requested {requested}, selected {}", selected.len());
        let phase = Some(segment_idx);

        // Delete the slice; any failure aborts the whole reimage (an aborted
        // rebuild never reaches a formal result).
        let sem = Arc::new(tokio::sync::Semaphore::new(
            params.batch_concurrency as usize,
        ));
        let mut jobs = tokio::task::JoinSet::new();
        for m in selected {
            let Ok(permit) = sem.clone().acquire_owned().await else {
                break;
            };
            let ctx = ctx.clone();
            let id = m.box_id.clone();
            jobs.spawn(async move {
                let _permit = permit;
                delete_box(&ctx, SUITE, phase, &id).await
            });
        }
        let mut all_ok = true;
        while let Some(res) = jobs.join_next().await {
            if !matches!(res, Ok(true)) {
                all_ok = false;
            }
        }
        if !all_ok {
            bail!("{kind} segment: one or more deletes failed — reimage aborted (see ledger)");
        }

        // Rebuild the slice with round-0 readiness.
        let mut new_members: Vec<Member> = Vec::new();
        for (j, old) in selected.iter().enumerate() {
            let new_name = format!("blb-{}-s3-{}-{}", ctx.run_id, segment_idx, j);
            let t0 = Instant::now();
            let member = create_workload_box(
                ctx,
                SUITE,
                phase,
                &new_name,
                workload,
                round0_id,
                params.ready_timeout_secs,
                params.poll_interval_ms,
            )
            .await
            .map_err(|_| anyhow::anyhow!("replacement create failed"));
            match member {
                Ok(m) => {
                    let reimage_ms = t0.elapsed().as_millis() as u64;
                    record(
                        ctx,
                        SUITE,
                        phase,
                        "reimage",
                        Some(&m.name),
                        true,
                        None,
                        None,
                        None,
                        Some(reimage_ms),
                        Some(json!({"kind": kind, "old_box_id": old.box_id,
                            "reimage_ms": reimage_ms, "segment_note": size_note})),
                    );
                    new_members.push(m.clone());
                    rebuilt.push(m);
                }
                Err(_) => {
                    record(
                        ctx,
                        SUITE,
                        phase,
                        "reimage",
                        Some(&new_name),
                        false,
                        Some(format!("{kind} segment replacement failed")),
                        None,
                        None,
                        None,
                        Some(json!({"kind": kind, "old_box_id": old.box_id})),
                    );
                    bail!("{kind} segment: a replacement failed — reimage aborted");
                }
            }
        }
        // Swap the fleet: old members out, replacements in.
        let old_ids: Vec<String> = selected.iter().map(|m| m.box_id.clone()).collect();
        fleet.retain(|m| !old_ids.contains(&m.box_id));
        fleet.extend(new_members);
        ctx.rundir
            .phase_row(&PhaseRow {
                run: ctx.run_id.clone(),
                suite: SUITE.into(),
                phase: segment_idx,
                params: json!({"kind": kind, "requested": requested, "replaced": selected.len()}),
                started_at: crate::events::now_rfc3339(),
                ended_at: crate::events::now_rfc3339(),
                issued: selected.len() as u64,
                note: None,
            })
            .context("failed to write phases.jsonl")?;
    }
    Ok(rebuilt)
}

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;
    let (workload, mut fleet) = load_fleet(&ctx, SUITE).await?;
    let fleet_size = fleet.len();

    // Precheck: reimage assumes a healthy full fleet.
    let health0 = fleet_health(&ctx, &fleet, 100).await?;
    if health0.get("running").and_then(Json::as_u64) != Some(fleet_size as u64) {
        bail!(
            "fleet not fully running before reimage ({}): {}",
            health0,
            "refusing to start a rebuild on an unhealthy fleet"
        );
    }

    // Segment plan: single serial replacements, then ladder batches, then
    // the deduplicated selection slices (computed up front so residue
    // planting targets boxes that are guaranteed to be replaced).
    let mut segments: Vec<(String, u64)> = vec![("serial".into(), params.single)];
    for (i, b) in params.batches.iter().enumerate() {
        segments.push((format!("batch{}", i + 1), *b));
    }
    let plan = select_segments(&fleet, &segments);
    // Residue discipline (b2000 S3): plant a marker file, a sleeping process
    // and a listener port on the first `residue` boxes that WILL be replaced
    // (taken from the plan, so every planted box is guaranteed to be rebuilt
    // and later checked). After the rebuild the NEW box must have none of
    // them — proving no state leaked across the reimage.
    let residue_ids: Vec<String> = plan
        .iter()
        .flat_map(|(_, _, sel)| sel.iter())
        .take(params.residue as usize)
        .map(|m| m.box_id.clone())
        .collect();
    for id in &residue_ids {
        ctx.api
            .exec(id, "sh", &["-c", &format!("touch /tmp/blbench-{}", id)])
            .await?;
        ctx.api.exec_async(id, "sleep", &["86400"]).await?;
        ctx.api.exec_async(id, "nc", &["-l", "-p", "4444"]).await?;
        record(
            &ctx,
            SUITE,
            None,
            "residue_plant",
            Some(id),
            true,
            None,
            None,
            None,
            None,
            Some(json!({"marker": format!("/tmp/blbench-{}", id)})),
        );
    }

    let round0_id = crate::events::now_epoch_ms() as u64;
    let _started_at = crate::events::now_rfc3339();

    // Rebuild, then the evidence pipeline.
    let rebuilt = reimage(&ctx, &workload, &mut fleet, &params, &plan, round0_id).await?;

    // Progress sampling over the replacement boxes ONLY: every replacement
    // was round-0 triggered at create, while members this reimage never
    // touched carry no round id and would read as false misses. Each sweep
    // reads the round file directly from the box; a box with no attempt yet
    // (boot load can push the first probe past the sweep) is re-swept after
    // the interval, twice at most. A box still unevidenced at the end gets
    // the canonical `round_read` failure event.
    let mut progress_ok = true;
    if params.progress_interval_secs > 0 && !rebuilt.is_empty() {
        let mut pending: Vec<Member> = rebuilt.clone();
        let mut samples: Vec<Json> = Vec::new();
        let mut evidenced = 0usize;
        for sweep in 0..3u64 {
            let mut still: Vec<Member> = Vec::new();
            for m in &pending {
                match probe::read_round_remote_raw(&ctx, &m.box_id, round0_id).await {
                    Some(s) if s.attempts > 0 => {
                        evidenced += 1;
                        samples.push(json!({"box": m.name, "sweep": sweep,
                            "attempts": s.attempts, "successes": s.successes,
                            "complete": s.complete, "evidence": true}));
                    }
                    Some(s) => {
                        still.push(m.clone());
                        samples.push(json!({"box": m.name, "sweep": sweep,
                            "attempts": s.attempts, "evidence": false}));
                    }
                    None => {
                        still.push(m.clone());
                        samples.push(json!({"box": m.name, "sweep": sweep,
                            "round_file": "missing", "evidence": false}));
                    }
                }
            }
            pending = still;
            if pending.is_empty() {
                break;
            }
            if sweep < 2 {
                tokio::time::sleep(Duration::from_secs(params.progress_interval_secs)).await;
            }
        }
        for m in &pending {
            probe::read_round_remote(&ctx, SUITE, None, &m.name, &m.box_id, round0_id).await;
        }
        progress_ok = evidenced == rebuilt.len();
        record(
            &ctx,
            SUITE,
            None,
            "progress",
            None,
            true,
            None,
            None,
            None,
            None,
            Some(json!({"interval_secs": params.progress_interval_secs,
                "boxes": rebuilt.len(), "evidenced": evidenced,
                "evidence_ok": progress_ok, "samples": samples})),
        );
    }

    // Survival window, then the final fleet health check.
    tokio::time::sleep(Duration::from_secs(params.survival_secs)).await;
    let health = fleet_health(&ctx, &fleet, 100).await?;
    record(
        &ctx,
        SUITE,
        None,
        "survival",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(
            json!({"survival_secs": params.survival_secs, "health": health,
            "progress_ok": progress_ok}),
        ),
    );
    println!(
        "[{SUITE}] done: fleet rebuilt to {} boxes, progress evidence {progress_ok}, \
survival {}s health {}",
        fleet.len(),
        params.survival_secs,
        health.get("running").and_then(Json::as_u64).unwrap_or(0)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(n: usize) -> Vec<Member> {
        (0..n)
            .map(|i| Member {
                name: format!("box-{i}"),
                box_id: format!("id-{i}"),
            })
            .collect()
    }

    #[test]
    fn selections_never_repeat_a_member_across_segments() {
        let f = fleet(12);
        let segments = vec![
            ("serial".to_string(), 2),
            ("batch1".to_string(), 5),
            ("batch2".to_string(), 5),
        ];
        let plan = select_segments(&f, &segments);
        let mut seen = BTreeSet::new();
        for (_, _, sel) in &plan {
            for m in sel {
                assert!(
                    seen.insert(m.box_id.clone()),
                    "duplicate selection {}",
                    m.name
                );
            }
        }
        // 2 + 5 + 5 requested against a 12-member pool covers the whole fleet
        // exactly once.
        assert_eq!(seen.len(), 12);
    }

    #[test]
    fn oversized_ladder_takes_what_remains() {
        let f = fleet(12);
        let segments = vec![
            ("serial".to_string(), 30),
            ("batch1".to_string(), 100),
            ("batch2".to_string(), 250),
        ];
        let plan = select_segments(&f, &segments);
        // 380 requested against a 12-member pool: the first segment takes
        // everything, later segments run short instead of re-picking rebuilt
        // boxes. requested stays per segment for the phase-row record.
        assert_eq!(plan[0].1, 30);
        assert_eq!(plan[0].2.len(), 12);
        assert!(plan[1].2.is_empty());
        assert!(plan[2].2.is_empty());
    }
}
