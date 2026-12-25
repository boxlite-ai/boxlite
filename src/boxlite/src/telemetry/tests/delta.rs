use super::*;
use crate::telemetry::{
    Sdk,
    usage::counts::{Backend, Context, Slots},
};

#[test]
fn a_frozen_backend_delta_survives_another_client_and_version() {
    let root = tempfile::tempdir().unwrap();
    let state = State::acquire(&root.path().join("state")).unwrap();
    let day = chrono::Utc::now().date_naive();
    let python = Context::new(Sdk::Python, Backend::Cloud).unwrap();
    let mut cli = Context::new(Sdk::Cli, Backend::Cloud).unwrap();
    cli.cli_version = Some("9.9".into());
    cli.runtime_version = "9.9".into();
    cli.ci = "unknown".into();
    state
        .increment(
            "url",
            day,
            &python,
            &Slots::resolve(&["box.create"]).unwrap(),
        )
        .unwrap();
    let frozen = state.pending("url", day).unwrap();
    state
        .increment(
            "url",
            day,
            &cli,
            &Slots::resolve(&["box.create", "box.start"]).unwrap(),
        )
        .unwrap();
    let retry = state.pending("url", day).unwrap();
    assert_eq!(retry.series.len(), 1);
    assert_eq!(retry.series[0].batch_id, frozen.series[0].batch_id);
    assert_eq!(retry.series[0].counts, frozen.series[0].counts);
    state.confirm("url", &retry, day).unwrap();
    let next = state.pending("url", day).unwrap();
    assert_eq!(next.series.len(), 1);
    assert_ne!(retry.series[0].batch_id, next.series[0].batch_id);
    assert_eq!(next.series[0].counts["box.create"], 1);
    assert_eq!(next.series[0].counts["box.start"], 1);
}

#[test]
fn ack_saved_before_cleanup_and_late_writes_are_recovered() {
    let root = tempfile::tempdir().unwrap();
    let state = State::acquire(&root.path().join("state")).unwrap();
    let ctx = Context::new(Sdk::Rust, Backend::Cloud).unwrap();
    let day = chrono::Utc::now().date_naive();
    let dir = state.day_dir("url", day);
    let page = state
        .increment(
            "url",
            day,
            &ctx,
            &Slots::resolve(&["box.create", "execution.start"]).unwrap(),
        )
        .unwrap();
    let sent = state.pending("url", day).unwrap();
    let sent = &sent.series[0];
    let path = dir.join(ctx.backend.filename());
    // Simulate interruption between durable ack and unlink of the frozen batch.
    state::save(&path.with_extension("ack"), &sent.end).unwrap();
    assert!(
        page.cached_increment(&Slots::resolve(&["box.create"]).unwrap())
            .unwrap()
    );
    let next = state.pending("url", day).unwrap();
    assert_ne!(next.series[0].batch_id, sent.batch_id);
    assert_eq!(
        next.series[0].counts,
        BTreeMap::from([("box.create".into(), 1)])
    );
    state.confirm("url", &next, day).unwrap();
    assert!(!path.with_extension("pending").exists());
    assert!(state.pending("url", day).unwrap().series.is_empty());

    // A reset within one series must never wrap around to a huge delta.
    let mut reset = state.snapshot(day, &dir, ctx.backend).unwrap();
    reset.counts.remove("execution.start");
    assert!(Batch::prepare(&path, reset).is_err());
    drop(page);
    fs::remove_file(&path).unwrap();
    state
        .increment("url", day, &ctx, &Slots::resolve(&["box.create"]).unwrap())
        .unwrap();
    let recreated = state.pending("url", day).unwrap();
    assert_ne!(recreated.series[0].end.series_id, sent.end.series_id);
    assert_eq!(recreated.series[0].counts["box.create"], 1);
}

#[test]
fn frozen_history_replays_then_drains_the_unconfirmed_tail() {
    let root = tempfile::tempdir().unwrap();
    let state = State::acquire(&root.path().join("state")).unwrap();
    let ctx = Context::new(Sdk::Go, Backend::SelfHosted).unwrap();
    let today = chrono::Utc::now().date_naive();
    let old = today - chrono::Duration::days(5);
    let page = state
        .increment(
            "url",
            old,
            &ctx,
            &Slots::resolve(&["execution.start"]).unwrap(),
        )
        .unwrap();
    let failed = state.pending("url", old).unwrap();
    assert!(
        page.cached_increment(&Slots::resolve(&["execution.start"]).unwrap())
            .unwrap()
    );
    let retry = state.pending("url", old).unwrap();
    assert_eq!(retry.series[0].batch_id, failed.series[0].batch_id);
    let tail = state.confirm("url", &retry, today).unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].counts["execution.start"], 1);
    assert_ne!(tail[0].batch_id, retry.series[0].batch_id);
    let pending = Pending {
        series: tail,
        journals: vec![],
    };
    assert!(state.confirm("url", &pending, today).unwrap().is_empty());
    assert!(!state.day_dir("url", old).exists());
}
