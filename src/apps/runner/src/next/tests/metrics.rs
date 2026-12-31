use super::tracing_export::recorder;
use super::*;
#[path = "../../../../crates/common/tests/support/dispatch.rs"]
mod capture;
use cp_common::telemetry::{Service, Telemetry};

async fn measured(dir: &TempDir, peer: &Arc<Peer>, telemetry: &Telemetry) -> Runner {
    let mut settings = cfg(dir);
    settings.resend = Duration::ZERO;
    let rt = Runtime(peer.clone());
    let runner = Runner::register_with_telemetry(
        settings,
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer.clone(),
        Some(telemetry),
    )
    .await
    .unwrap();
    runner.recover().await.unwrap();
    runner
}

#[tokio::test]
async fn committed_items_survive_redelivery_and_restart_without_recounting() {
    let (t, capture) = capture::Capture::start(Service::Runner).await;
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = measured(&dir, &peer, &t).await;
    let session = runner.session();
    let mut expired = create("private-expired");
    expired.deadline_ms = 1;
    let a = create("private-a");
    submit(
        &runner,
        &session,
        vec![
            a.clone(),
            create("private-b"),
            expired,
            target("missing", Kind::Stop, 2, 1),
        ],
    )
    .await;
    wait_for(|| runner.0.workers.is_empty()).await;
    let page = poll(&runner, &session, 0).await;
    assert_eq!(page.receipts.len(), 4);
    assert_eq!(page.results.len(), 2);
    assert_eq!(poll(&runner, &session, 0).await.results.len(), 2);
    runner.shutdown().await;
    drop(session);
    drop(runner);
    let runner = measured(&dir, &peer, &t).await;
    let session = runner.session();
    submit(&runner, &session, vec![a]).await;
    let reply = poll(&runner, &session, 1000).await;
    assert!(
        reply.receipts[0]
            .original
            .as_ref()
            .unwrap()
            .result
            .is_some()
    );
    peer.fail_start.store(true, Ordering::SeqCst);
    assert_eq!(
        run(&runner, create("private-fail")).await.outcome(),
        ExecutionOutcome::Failed
    );
    runner.shutdown().await;
    let points = capture.finish().await;
    for (outcome, count) in [("accepted", 3), ("duplicate", 1), ("rejected", 1)] {
        assert_eq!(
            points.count("create.admission.result", &[("outcome", outcome)]),
            count
        );
    }
    assert_eq!(points.count("create.admission.duration", &[]), 3);
    assert_eq!(points.count("create.boot.started", &[]), 3);
    assert_eq!(
        points.count("create.boot.duration", &[("outcome", "ok")]),
        2
    );
    assert_eq!(
        points.count("create.boot.duration", &[("outcome", "error")]),
        1
    );
    assert_eq!(
        points.count("create.result.saved", &[("outcome", "succeeded")]),
        2
    );
    assert_eq!(
        points.count("create.result.saved", &[("outcome", "failed")]),
        1
    );
    assert_eq!(
        points.count("create.report.handed", &[("report", "receipt")]),
        5
    );
    assert_eq!(
        points.count("create.report.handed", &[("report", "result")]),
        6
    );
    assert_eq!(points.count("create.submit.batch_size", &[]), 3);
    assert_eq!(
        points.point("create.submit.batch_size", &[])["sum"].as_f64(),
        Some(5.)
    );
}

#[tokio::test]
async fn commit_observer_survives_waiter_cancellation_and_skips_rollback() {
    let dir = TempDir::new().unwrap();
    let db = store::Store::open(&cfg(&dir), true).await.unwrap();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let (observed, committed) = tokio::sync::oneshot::channel();
    {
        let mut waiter = Box::pin(db.run_observed(
            false,
            move |tx| {
                entered.send(()).unwrap();
                gate.recv().unwrap();
                tx.control(ControlState {
                    control_version: 1,
                    ..Default::default()
                })
            },
            move |_| observed.send(()).unwrap(),
        ));
        assert!(futures::poll!(&mut waiter).is_pending());
        waiting.await.unwrap();
    }
    // Both jobs enter the next group while the writer is still blocked.
    let (publish, rolled_back) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(db.run_observed(
        false,
        |tx| {
            tx.control(ControlState {
                control_version: 2,
                ..Default::default()
            })
        },
        move |_| publish.send(()).unwrap(),
    ));
    let mut last = Box::pin(db.run(false, |_| Err::<(), _>(rusqlite::Error::InvalidQuery)));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut last).is_pending());
    resume.send(()).unwrap();
    committed.await.unwrap();
    assert!(first.await.is_err());
    assert!(last.await.is_err());
    assert!(rolled_back.await.is_err());
    assert_eq!(db.stats().control.control_version, 1);
}
