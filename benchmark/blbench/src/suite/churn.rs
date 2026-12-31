//! `b500-suite2-churn` (ported from b2000 S2 / ENG-2652): rolling create+
//! delete replacement over the resident fleet. `rate` replacement plans are
//! issued per `interval_secs` tick — steady rate at 1 s, session-wave bursts
//! above it. Plans blocked by the in-flight cap or the confirmed-stock floor
//! pause and replay on later ticks (never dropped); late ticks catch up to
//! keep the average rate. Per design 3.6 the suite records counts only.

use super::common::{Member, fleet_health, load_fleet, record};
use crate::ctx::SharedCtx;
use crate::events::{PhaseRow, now_rfc3339};
use anyhow::{Context as _, Result, bail};
use futures::StreamExt;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SUITE: &str = "b500-suite2-churn";

const KNOWN_PARAMS: &[&str] = &[
    "rate",
    "interval_secs",
    "duration_secs",
    "max_inflight",
    "floor_ratio",
    "delete_concurrency",
    "ready_timeout_secs",
    "poll_interval_ms",
];

#[derive(Debug, Clone)]
struct Params {
    rate: u64,
    interval_secs: f64,
    duration_secs: u64, // tick count
    max_inflight: u64,
    floor_ratio: f64,
    delete_concurrency: u64,
    ready_timeout_secs: u64,
    poll_interval_ms: u64,
}

fn get_u64(map: &BTreeMap<String, Json>, key: &str) -> Option<u64> {
    map.get(key).and_then(Json::as_u64)
}
fn get_f64(map: &BTreeMap<String, Json>, key: &str) -> Option<f64> {
    map.get(key).and_then(Json::as_f64)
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
    let rate = get_u64(map, "rate").unwrap_or(25);
    let interval_secs = get_f64(map, "interval_secs").unwrap_or(5.0);
    let duration_secs = get_u64(map, "duration_secs").unwrap_or(30);
    let max_inflight = get_u64(map, "max_inflight").unwrap_or(75);
    let floor_ratio = get_f64(map, "floor_ratio").unwrap_or(0.95);
    let delete_concurrency = get_u64(map, "delete_concurrency").unwrap_or(100);
    if rate == 0 || interval_secs <= 0.0 || duration_secs == 0 || max_inflight == 0 {
        bail!("rate / interval_secs / duration_secs / max_inflight must all be > 0");
    }
    if !(0.0..=1.0).contains(&floor_ratio) {
        bail!("floor_ratio must be within 0.0..=1.0, got {floor_ratio}");
    }
    if delete_concurrency == 0 {
        bail!("delete_concurrency must be > 0");
    }
    Ok(Params {
        rate,
        interval_secs,
        duration_secs,
        max_inflight,
        floor_ratio,
        delete_concurrency,
        ready_timeout_secs: get_u64(map, "ready_timeout_secs").unwrap_or(150),
        poll_interval_ms: get_u64(map, "poll_interval_ms").unwrap_or(1000),
    })
}

/// Shared counters (the tick loop reads them for the pause decisions; the
/// delete/create workers update them as replacements confirm).
struct Counters {
    #[allow(dead_code)]
    del_fail: AtomicU64,
    /// Confirmed ready stock: fleet size − confirmed deletes + confirmed
    /// creates. Failed creates leave the slot empty until a retry policy
    /// exists (recorded, never silently topped up).
    stock: AtomicI64,
    min_stock: AtomicI64,
    max_inflight_strict: AtomicU64,
}

impl Counters {
    fn new(fleet_size: usize) -> Counters {
        Counters {
            del_fail: AtomicU64::new(0),
            stock: AtomicI64::new(fleet_size as i64),
            min_stock: AtomicI64::new(fleet_size as i64),
            max_inflight_strict: AtomicU64::new(0),
        }
    }

    fn note_stock(&self) {
        let s = self.stock.load(Ordering::SeqCst);
        self.min_stock.fetch_min(s, Ordering::SeqCst);
    }
}

pub async fn run(ctx: SharedCtx) -> Result<()> {
    let entry = ctx.suite(SUITE)?;
    let params = parse_params(&entry.params)?;
    let (workload, fleet) = load_fleet(&ctx, SUITE).await?;
    let fleet_size = fleet.len();
    let floor = ((fleet_size as f64) * params.floor_ratio) as usize;
    let ticks_planned = (params.duration_secs as f64 / params.interval_secs).ceil() as u64;
    let planned_total = ticks_planned.saturating_mul(params.rate);
    let started_at = crate::events::now_rfc3339();
    let start = Instant::now();

    let counters = Arc::new(Counters::new(fleet_size));
    // Live fleet: original members, swapped in place as replacements confirm.
    let fleet_live = Arc::new(Mutex::new(fleet.clone()));
    let (mut deleting, mut creating) = (
        futures::stream::FuturesUnordered::new(),
        futures::stream::FuturesUnordered::new(),
    );
    let delete_sem = Arc::new(tokio::sync::Semaphore::new(
        params.delete_concurrency as usize,
    ));
    let (mut issued, mut paused_inflight, mut paused_floor, mut missed_no_candidate) =
        (0u64, 0u64, 0u64, 0u64);
    let (mut del_fail, mut create_ok, mut create_fail) = (0u64, 0u64, 0u64);
    let mut stock = fleet_size as i64;
    let mut min_stock = stock;
    let candidates: Vec<Member> = fleet.clone();
    let mut next_candidate = 0usize;
    let mut replaced_seq = 0u64;
    let mut remaining = planned_total;
    let mut next_tick = start;
    let mut tick = 0u64;
    let mut done = false;

    while !done || !deleting.is_empty() || !creating.is_empty() {
        tokio::select! {
            _ = tokio::time::sleep_until(tokio::time::Instant::from(next_tick)), if !done => {
                tick += 1;
                let due = params.rate.min(remaining);
                remaining -= due;
                for _ in 0..due {
                    let inflight_strict = deleting.len() as u64;
                    if inflight_strict >= params.max_inflight {
                        // Paused, not dropped: a later tick re-issues once
                        // in-flight drains.
                        paused_inflight += 1;
                        remaining += 1;
                    } else if (stock as usize) < floor {
                        // Paused, not dropped: wait for in-flight creates to
                        // confirm so the stock floor recovers.
                        paused_floor += 1;
                        remaining += 1;
                    } else if next_candidate >= candidates.len() {
                        missed_no_candidate += 1;
                    } else {
                        let m = candidates[next_candidate].clone();
                        next_candidate += 1;
                        issued += 1;
                        let ctx = ctx.clone();
                        let permit = delete_sem.clone();
                        deleting.push(async move {
                            let _permit = permit.acquire_owned().await.expect("delete semaphore");
                            let ok = super::common::delete_box(&ctx, SUITE, Some(0), &m.box_id).await;
                            (m, ok)
                        });
                    }
                }
                counters.max_inflight_strict
                .fetch_max(deleting.len() as u64, Ordering::SeqCst);
                counters.note_stock();
                record(&ctx, SUITE, Some(0), "churn_tick", None, true, None, None, None, None, Some(json!({
                    "tick": tick, "planned": due, "issued_total": planned_total - remaining,
                    "paused_inflight": paused_inflight, "paused_floor": paused_floor,
                    "missed_no_candidate": missed_no_candidate, "remaining": remaining,
                    "completed": create_ok, "failed_delete": del_fail, "failed_create": create_fail,
                    "inflight_strict": deleting.len() as u64,
                    "stock": stock, "min_stock": min_stock,
                })));
                next_tick += Duration::from_secs_f64(params.interval_secs);
                // The full plan drains even if the window elapsed while plans
                // were paused — the planned count is the contract.
                if remaining == 0 {
                    done = true;
                }
            }
            Some((m, del_ok_flag)) = deleting.next(), if !deleting.is_empty() => {
                if del_ok_flag {
                    stock -= 1;
                    min_stock = min_stock.min(stock);
                    replaced_seq += 1;
                    let seq = replaced_seq;
                    let ctx = ctx.clone();
                    let workload = workload.clone();
                    let old_name = m.name.clone();
                    let old_box_id = m.box_id.clone();
                    creating.push(async move {
                        let new_name = format!("blb-{}-s2-{}", ctx.run_id, seq);
                        let round0 = crate::events::now_epoch_ms() as u64;
                        let member = super::common::create_workload_box(
                            &ctx, SUITE, Some(0), &new_name, &workload, round0,
                            params.ready_timeout_secs, params.poll_interval_ms,
                        ).await;
                        (old_name, old_box_id, member)
                    });
                } else {
                    del_fail += 1;
                    record(&ctx, SUITE, Some(0), "churn_replace", Some(&m.name), false,
                        Some("delete failed".to_string()), None, None, None,
                        Some(json!({"old_box_id": m.box_id, "outcome": "delete_failed"})));
                }
            }
            Some((old_name, old_box_id, member)) = creating.next(), if !creating.is_empty() => {
                match member {
                    Ok(m) => {
                        create_ok += 1;
                        stock += 1;
                        min_stock = min_stock.min(stock);
                        {
                            let mut f = fleet_live.lock().expect("fleet mutex poisoned");
                            f.retain(|x| x.box_id != old_box_id);
                            f.push(m.clone());
                        }
                        record(&ctx, SUITE, Some(0), "churn_replace", Some(&old_name), true,
                            None, None, None, None,
                            Some(json!({"old_box_id": old_box_id, "outcome": "ok",
                                "new_box": m.name, "new_box_id": m.box_id})));
                    }
                    Err(()) => {
                        create_fail += 1;
                        record(&ctx, SUITE, Some(0), "churn_replace", Some(&old_name), false,
                            Some("create failed".to_string()), None, None, None,
                            Some(json!({"old_box_id": old_box_id, "outcome": "create_failed"})));
                    }
                }
                counters.max_inflight_strict
                .fetch_max(deleting.len() as u64, Ordering::SeqCst);
                counters.note_stock();
            }
        }
    }

    let wall_secs = start.elapsed().as_secs_f64();
    let final_fleet = fleet_live.lock().expect("fleet mutex poisoned").clone();

    let health = fleet_health(&ctx, &final_fleet, 100).await?;
    let ended_at = now_rfc3339();
    ctx.rundir
        .phase_row(&PhaseRow {
            run: ctx.run_id.clone(),
            suite: SUITE.into(),
            phase: 0,
            params: json!({"rate": params.rate, "interval_secs": params.interval_secs,
                "ticks": params.duration_secs, "max_inflight": params.max_inflight,
                "floor_ratio": params.floor_ratio, "fleet_size": fleet_size}),
            started_at,
            ended_at,
            issued,
            note: None,
        })
        .context("failed to write phases.jsonl")?;
    println!(
        "[{SUITE}] done: planned {planned_total}, issued {issued}, completed {create_ok}, \
failed (delete {del_fail} / create {create_fail}), wall {wall_secs:.1}s, fleet end {}",
        final_fleet.len()
    );
    ctx.rundir
        .write_fleet(&json!({
            "run": ctx.run_id,
            "workload": workload.to_fleet_json(),
            "boxes": final_fleet.iter().map(|b| json!({"name": b.name, "box_id": b.box_id})).collect::<Vec<_>>(),
        }))
        .context("failed to update fleet.json after churn")?;
    record(
        &ctx,
        SUITE,
        None,
        "churn_summary",
        None,
        true,
        None,
        None,
        None,
        None,
        Some(json!({
            "planned": planned_total, "issued": issued,
            "paused_inflight": paused_inflight, "paused_floor": paused_floor,
            "missed_no_candidate": missed_no_candidate,
            "completed": create_ok, "failed_delete": del_fail, "failed_create": create_fail,
            "wall_secs": wall_secs,
            "achieved_per_s": (wall_secs > 0.0).then_some(create_ok as f64 / wall_secs),
            "min_stock": counters.min_stock.load(Ordering::SeqCst),
            "max_inflight_strict": counters.max_inflight_strict.load(Ordering::SeqCst),
            "fleet_size_end": final_fleet.len(), "health": health,
            "fleet_json_updated": true,
        })),
    );
    Ok(())
}
