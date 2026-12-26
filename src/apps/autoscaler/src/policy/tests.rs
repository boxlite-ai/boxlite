use super::*;
use crate::gcp::Candidate;
use cp_contracts::samples::{State, native_host as host, queued, quota, unit};

fn budget() -> Budget {
    Budget {
        sampled_ms: 0,
        candidates: vec![Candidate {
            machine: "m1".into(),
            zone: "us-east5-a".into(),
            physical: host(0, State::Ready).0.physical,
            cost: 100,
            charges: [("ip".into(), 1)].into(),
            capabilities: vec!["isolation".into()],
        }],
        remaining: [("ip".into(), 100)].into(),
    }
}

fn input<'a>(now_ms: u64, samples: &'a [Sample], budget: &'a Budget) -> Input<'a> {
    Input {
        now_ms,
        samples,
        budget,
        waiting: &[],
        grants: &[],
        region: "us-east5",
        pending: &[],
        limits: Limits {
            max: 100,
            existing: samples.len() as u32,
            ..Default::default()
        },
    }
}

fn queue() -> Vec<Waiting> {
    (0..10)
        .map(|i| Waiting {
            operation: queued(i, 0),
            pod: "api".into(),
            deadline_ms: 1000,
        })
        .collect()
}

#[tokio::test]
async fn physical_usage_and_only_uncovered_demand_trigger_an_early_review() {
    let budget = budget();
    let mut samples = [host(0, State::Ready)];
    let mut engine = Engine::default();
    assert_eq!(
        engine
            .decide(input(0, &samples, &budget))
            .await
            .unwrap()
            .add,
        [0]
    );
    samples[0].1.usage = product(unit(), 4).unwrap();
    samples[0].1.host_overhead = unit();
    samples[0].1.reserved = unit();
    samples[0].1.pending_start = Resources {
        disk_bytes: 0,
        ..unit()
    };
    samples[0].1.pending_write_bytes = unit().disk_bytes;
    samples[0].2.held_estimate = unit();
    let mut rows = queue();
    rows.push(rows[0].clone());
    let grants = [quota()];
    let mut i = input(10, &samples, &budget);
    i.waiting = &rows;
    i.grants = &grants;
    let d = engine.decide(i).await.unwrap();
    assert_eq!(d.eligible, 5);
    assert_eq!(d.used, product(unit(), 6).unwrap());
    assert_eq!(d.queued, product(unit(), 5).unwrap());
    assert_eq!(d.add, [1]);
    assert_eq!(d.unplaced, 0);
    let mut i = input(11, &samples, &budget);
    i.waiting = &rows[..9];
    i.grants = &grants;
    assert!(engine.decide(i).await.is_err());
}

#[tokio::test]
async fn disk_only_pressure_and_watermark_boundary() {
    let b = budget();
    let mut samples = [host(0, State::Ready)];
    samples[0].1.usage.cpu_milli = 5600;
    assert_eq!(
        Engine::default()
            .decide(input(0, &samples, &b))
            .await
            .unwrap()
            .add,
        [0]
    );
    samples[0].1.usage.cpu_milli += 1;
    assert_eq!(
        Engine::default()
            .decide(input(0, &samples, &b))
            .await
            .unwrap()
            .add,
        [1]
    );
    samples[0].1.usage = Resources {
        disk_bytes: 7000,
        ..Default::default()
    };
    let mut i = input(0, &samples, &b);
    i.limits.grow_disk = true;
    let d = Engine::default().decide(i).await.unwrap();
    assert_eq!(d.grow_bytes, 1808);
    assert_eq!(d.add, [0]);
}

#[tokio::test]
async fn single_box_requires_strict_physical_fit_and_capabilities() {
    let mut b = budget();
    let mut rows = queue();
    let grant = [quota()];
    for row in &mut rows {
        row.operation.requested.cpu_milli = 8000;
    }
    let decide = async |b: &Budget| {
        let mut i = input(0, &[], b);
        i.waiting = &rows;
        i.grants = &grant;
        Engine::default().decide(i).await.unwrap()
    };
    let no_fit = decide(&b).await;
    assert_eq!(no_fit.add, [0]);
    assert_eq!(no_fit.unplaced, 5);
    b.candidates[0].physical.cpu_milli += 1;
    b.candidates[0].capabilities.clear();
    assert_eq!(decide(&b).await.add, [0]);
    b.candidates[0].capabilities.push("isolation".into());
    assert_eq!(decide(&b).await.add, [8]);
}

#[tokio::test]
async fn floor_takeover_late_delivery_and_hard_limits_are_independent() {
    let b = budget();
    let pending = [Pending {
        count: 10,
        on_time: 2,
        physical: b.candidates[0].physical,
        capabilities: vec![],
    }];
    let mut l = Limits {
        min: 5,
        max: 30,
        existing: 4,
        unseen: 10,
        floor: 50,
        ..Default::default()
    };
    let decide = async |l| {
        let mut i = input(0, &[], &b);
        i.pending = &pending;
        i.limits = l;
        Engine::default().decide(i).await.unwrap()
    };
    let d = decide(l).await;
    assert_eq!(d.floor_shortfall, 28);
    assert_eq!(d.add, [16]);
    assert_eq!(d.missing, 4);
    l.takeover = Some(12);
    assert_eq!(decide(l).await.add, [2]);
    l.paused = true;
    assert_eq!(decide(l).await.add, [0]);
}

#[tokio::test]
async fn shared_limits_and_cost_win_over_zone_order() {
    let mut b = budget();
    b.remaining = [("ip".into(), 15), ("a".into(), 10), ("b".into(), 10)].into();
    let mut alternate = b.candidates[0].clone();
    b.candidates[0].charges.insert("a".into(), 1);
    alternate.charges.insert("b".into(), 1);
    alternate.machine = "m2".into();
    alternate.zone = "us-east5-b".into();
    alternate.cost = 10;
    b.candidates.push(alternate);
    for (min, counts) in [(7, [0, 7]), (20, [5, 10])] {
        let mut i = input(0, &[], &b);
        i.limits.min = min;
        let d = Engine::default().decide(i).await.unwrap();
        assert_eq!(d.add, counts);
    }
    b.remaining.insert("b".into(), 0);
    let mut i = input(0, &[], &b);
    i.limits.min = 4;
    assert_eq!(Engine::default().decide(i).await.unwrap().add, [4, 0]);
}

fn hosts(now: u64) -> Vec<Sample> {
    (0..20)
        .map(|i| {
            let (mut r, mut s, mut l) = host(now, State::Ready);
            let id = format!("{}", i + 1);
            r.vm_instance_id = id.clone();
            r.runner_id = id.clone();
            s.runner_id = id.clone();
            l.runner_id = id;
            if i >= 4 {
                s.allocated = unit();
                l.allocated = unit();
            }
            (r, s, l)
        })
        .collect()
}

#[tokio::test]
async fn full_window_cooldown_rolling_rate_and_restart() {
    let b = budget();
    let mut engine = Engine::default();
    for tick in 0..=372 {
        let now = tick * 5000;
        let samples = hosts(now);
        let mut i = input(now, &samples, &b);
        i.limits.min = 15;
        i.limits.recovering = u32::from(tick > 360);
        let d = engine.decide(i).await.unwrap();
        let expected = match tick {
            360 => 2,
            372 => 1,
            _ => 0,
        };
        assert_eq!(d.drain.len(), expected, "tick {tick}");
        assert_eq!(d.window_ready, tick >= 360);
    }
    engine.interrupted();
    assert!(
        !engine
            .decide(input(1_900_000, &hosts(1_900_000), &b))
            .await
            .unwrap()
            .window_ready
    );
}

#[tokio::test]
async fn pause_missing_tick_and_exactly_forty_percent_spare_reset_the_window() {
    let b = budget();
    for failure in ["pause", "miss", "threshold", "cooldown", "peak"] {
        let mut engine = Engine::default();
        for tick in 0..=360 {
            if tick == 20 && failure == "miss" {
                continue;
            }
            let now = tick * 5000;
            let mut samples = hosts(now);
            if tick == 20 && failure == "threshold" {
                for (_, s, _) in &mut samples {
                    s.usage.cpu_milli = 4800;
                }
            }
            let mut i = input(now, &samples, &b);
            i.limits.pause_in = tick == 20 && failure == "pause";
            i.limits.last_ready_ms = if tick >= 20 && failure == "cooldown" {
                100_000
            } else {
                0
            };
            if tick == 20 && failure == "peak" {
                i.limits.floor = 20
            }
            let d = engine.decide(i).await.unwrap();
            assert!(d.drain.is_empty(), "{failure} {tick}");
        }
    }
}

#[tokio::test]
async fn sampling_jitter_keeps_the_window_but_a_missed_tick_breaks_it() {
    let b = budget();
    for gap in [4_998, 7_499, 7_500, 10_000] {
        let mut engine = Engine::default();
        for tick in 0..=360 {
            // The first pair straddles two wall-clock bucket boundaries.
            let now = 4_999
                + tick * 5_000
                + if tick % 2 == 1 { 2 } else { 0 }
                + if tick >= 20 { gap - 4_998 } else { 0 };
            let d = engine.decide(input(now, &hosts(now), &b)).await.unwrap();
            assert_eq!(d.window_ready, tick == 360 && gap < 7_500);
            assert_eq!(d.recovery_window_ready, d.window_ready);
        }
    }
}

#[tokio::test]
async fn stopped_target_is_only_subtracted_once_and_recovery_still_needs_history() {
    let b = budget();
    let mut engine = Engine::default();
    for tick in 0..=722 {
        let now = tick * 5_000;
        let mut samples = hosts(now);
        // The first target is idle. The other 19 are exactly 60% busy.
        for (_, snap, _) in &mut samples[1..] {
            snap.usage.cpu_milli = 4_800;
        }
        if tick > 360 {
            let (reg, snap, _) = &mut samples[0];
            reg.draining = true;
            reg.control_rev += 1;
            snap.applied_control_rev = Some(reg.control_rev);
            snap.accepting_create = false;
            snap.accepting_start = false;
        }
        if tick == 362 {
            engine = Engine::default();
        }
        let mut i = input(now, &samples, &b);
        i.limits.min = 19;
        i.limits.recovering = u32::from(tick > 360);
        let d = engine.decide(i).await.unwrap();
        assert_eq!(d.window_ready, tick == 360);
        assert_eq!(d.recovery_window_ready, matches!(tick, 360 | 361 | 722));
        assert!(d.can_finish && !d.rebound);
        if tick == 360 {
            assert_eq!(d.drain, ["1"]);
        } else {
            assert!(d.drain.is_empty());
        }
    }
}

#[tokio::test]
async fn small_ultra_pool_only_reclaims_after_complete_window_and_idle_period() {
    let b = budget();
    for timing in [ScaleIn::STANDARD, ScaleIn::ULTRA_TEST] {
        for case in [
            "idle",
            "cooldown",
            "hold",
            "recovering",
            "reclaimed",
            "pause",
            "floor",
            "gap",
        ] {
            let mut engine = Engine::configured(0.3, timing).unwrap();
            for tick in 0..=39 {
                if case == "gap" && tick == 15 {
                    continue;
                }
                let now = tick * 5_000;
                let mut pair = hosts(now);
                pair.truncate(2);
                // The second VM remains busy. Only the first can be drained.
                pair[1].1.allocated = unit();
                pair[1].2.allocated = unit();
                if case == "hold" && tick < 21 {
                    pair[0].1.allocated = unit();
                    pair[0].2.allocated = unit();
                }
                let mut i = input(now, &pair, &b);
                i.limits.min = if case == "floor" { 2 } else { 1 };
                i.limits.reclaimed = u32::from(case == "reclaimed");
                i.limits.recovering = u32::from(case == "recovering");
                i.limits.pause_in = case == "pause";
                if case == "cooldown" && tick >= 3 {
                    i.limits.last_ready_ms = 15_000;
                }
                let d = engine.decide(i).await.unwrap();
                let expected = timing.window_ms == 180_000
                    && matches!((case, tick), ("idle", 36 | 39) | ("cooldown" | "hold", 39));
                assert_eq!(d.drain.len(), usize::from(expected), "{case} tick={tick}");
                if expected {
                    assert_eq!(d.drain, ["1"]);
                }
            }
        }
    }
}

#[tokio::test]
async fn short_mock_window_requires_continuous_samples_and_preserves_the_rate_limit() {
    let b = budget();
    for case in ["idle", "gap", "busy", "reclaimed"] {
        let mut engine = Engine::configured(0.3, ScaleIn::ULTRA_FAST).unwrap();
        for tick in 0..=12 {
            if case == "gap" && tick == 6 {
                continue;
            }
            let now = tick * 5_000;
            let mut pair = hosts(now);
            pair.truncate(2);
            pair[1].1.allocated = unit();
            pair[1].2.allocated = unit();
            if case == "busy" && tick == 9 {
                pair[0].1.allocated = unit();
                pair[0].2.allocated = unit();
            }
            let mut i = input(now, &pair, &b);
            i.limits.min = 1;
            i.limits.reclaimed = u32::from(case == "reclaimed");
            let d = engine.decide(i).await.unwrap();
            if case == "idle" && tick == 12 {
                assert_eq!(d.drain, ["1"]);
            } else {
                assert!(d.drain.is_empty(), "{case} tick={tick}");
            }
        }
    }
}

#[tokio::test]
async fn one_minute_peak_expires_before_the_next_test_drain() {
    let b = budget();
    let mut engine = Engine::configured(0.3, ScaleIn::ULTRA_TEST).unwrap();
    for tick in 0..=39 {
        let now = tick * 5000;
        let mut samples = hosts(now);
        if tick > 27 {
            samples.truncate(3);
        }
        let d = engine.decide(input(now, &samples, &b)).await.unwrap();
        // At 180s a 20-machine peak remains in the last minute.
        // At 195s the last such observation is exactly 60s old.
        assert_eq!(
            d.drain.len(),
            match tick {
                36 => 2,
                39 => 1,
                _ => 0,
            }
        );
    }
}

#[tokio::test]
async fn ultra_queue_fills_four_slots_once_and_reclaims_one_per_minute() {
    let b = budget();
    let mut engine = Engine::configured(0.3, ScaleIn::ULTRA_TEST).unwrap();
    let mut rows = queue();
    for row in &mut rows {
        row.operation.requested.cpu_milli = 4000;
    }
    let grants = [quota()];
    let pair = hosts(0);
    for (existing, unseen, expected) in [(2, 0, 2), (2, 2, 0), (3, 1, 0), (4, 0, 0)] {
        let mut i = input(0, &pair[..existing], &b);
        i.limits.min = 1;
        i.limits.max = 4;
        i.limits.unseen = unseen;
        i.waiting = &rows;
        i.grants = &grants;
        let d = engine.decide(i).await.unwrap();
        assert_eq!(d.eligible, 5);
        assert_eq!(d.add, [expected]);
    }

    // Production still batches. The isolated rehearsal limits the whole
    // decision to one VM even if multiple placements are possible.
    for (existing, unseen, unknown, last_ready, expected) in [
        (2, 0, false, 0, 1),
        (2, 1, false, 0, 0),
        (2, 0, true, 0, 0),
        (3, 0, false, 1, 0),
        (3, 0, false, 0, 1),
        (4, 0, false, 0, 0),
    ] {
        let mut i = input(10, &pair[..existing], &b);
        i.limits.single_step = true;
        i.limits.max = 4;
        i.limits.unknown = unknown;
        i.limits.unseen = unseen;
        i.limits.last_ready_ms = last_ready;
        i.waiting = &rows;
        i.grants = &grants;
        assert_eq!(Engine::default().decide(i).await.unwrap().add, [expected]);
    }

    let mut remaining = 4;
    let mut reclaimed_at: Option<u64> = None;
    for tick in 1..=76 {
        let now = tick * 5_000;
        let fleet = hosts(now);
        let mut i = input(now, &fleet[4 - remaining..4], &b);
        i.limits.min = 1;
        i.limits.max = 4;
        i.limits.last_ready_ms = 5_000;
        i.limits.reclaimed = u32::from(reclaimed_at.is_some_and(|t| now - t < 60_000));
        let d = engine.decide(i).await.unwrap();
        if matches!(tick, 37 | 49 | 61) {
            assert_eq!(d.drain, [(5 - remaining).to_string()]);
            remaining -= 1;
            reclaimed_at = Some(now);
        } else {
            assert!(d.drain.is_empty(), "unexpected drain at {now} ms");
        }
    }
    assert_eq!(remaining, 1);
}

mod replay;
