use super::*;
use crate::next::tests::recovery::prewrite;

#[tokio::test]
async fn capacity_replay_after_lost_ack() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let r = &host.runner;
    // Polling results starts the attach cooldown, whose expiry could send
    // a background report between the scripted failures below.
    let submitter = host.connect();
    for n in 1..=5 {
        submitter.queue(create(&n.to_string())).await;
        wait_for(|| r.progress().pending_results == n).await;
    }
    drop(submitter);
    let api = host.connect();
    peer.drop_reports.store(true, SeqCst);
    assert!(r.0.report().await.is_err());
    assert!(peer.reports.lock().unwrap().is_empty());
    peer.drop_reports.store(false, SeqCst);
    peer.ack.store(2, SeqCst);
    peer.drop_replies.store(true, SeqCst);
    assert!(r.0.report().await.is_err());
    let lost = peer.reports.lock().unwrap()[0].clone();
    assert_eq!(lost.from_seq, 1);
    assert_eq!(lost.events.len(), 5);
    assert_eq!(r.progress().acked_seq, 0);
    peer.drop_replies.store(false, SeqCst);
    assert!(r.0.report().await.unwrap());
    assert_eq!(peer.reports.lock().unwrap()[1], lost);
    for seq in [2, 1, 6] {
        api.ack(seq).await;
        assert_eq!(r.progress().acked_seq, 2);
    }
    assert!(!r.0.report().await.unwrap());
    let suffix = peer.reports.lock().unwrap().last().unwrap().clone();
    assert_eq!(suffix.from_seq, 3);
    assert_eq!(suffix.events, lost.events[2..]);
    host.shutdown().await;

    peer.reports.lock().unwrap().clear();
    peer.ack.store(5, SeqCst);
    let host = Host::start(&dir, &peer).await;
    wait_for(|| host.runner.progress().acked_seq == 5).await;
    let replay = peer.reports.lock().unwrap()[0].clone();
    assert_ne!(replay.runner_process_id, suffix.runner_process_id);
    assert_eq!(replay.from_seq, 3);
    assert_eq!(replay.events, suffix.events);
    assert_eq!(host.connect().unconfirmed().await.len(), 5);
    assert_eq!(peer.starts.load(SeqCst), 5);
    host.shutdown().await;
}

async fn inventory_page(api: &ApiMock, cursor: String) -> ListInstancesResponse {
    let A::ListInstances(page) = api
        .rpc(Q::ListInstances(ListInstancesRequest {
            runner_process_id: api.process(),
            limit: 1,
            cursor,
        }))
        .await
    else {
        panic!("missing inventory")
    };
    assert_eq!(page.runner_process_id, api.process());
    assert_eq!(page.stream_epoch, api.registration.stream_epoch);
    page
}

#[tokio::test]
async fn ledger_rebuild_preserves_unconfirmed_events() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::register(cfg(&dir), &peer).await;
    let r = &host.runner;
    let api = host.connect();
    assert!(!host.heartbeat(2).await.accepting_create);
    assert_eq!(
        api.submit_one(&create("early")).await.reason(),
        Reject::NotAdmitting
    );
    peer.missing_load.store(true, SeqCst);
    r.0.refresh_load().await;
    r.recover().await.unwrap();
    assert_eq!(
        api.submit_one(&create("no-load")).await.reason(),
        Reject::NotAdmitting
    );
    peer.missing_load.store(false, SeqCst);
    assert!(host.heartbeat(3).await.accepting_create);

    // Produce the first 100 events in one transaction using real admission
    // and rollback writes. No synthetic sequence numbers in the journal.
    let cfg = r.0.cfg.clone();
    r.0.db
        .run(false, move |tx| {
            for n in 0..50 {
                let store::Decision::Accepted(w, _) = tx.accept(
                    create(&format!("base-{n}")),
                    &cfg,
                    cfg.registration.physical.unwrap(),
                    true,
                    |name| format!("vm-{name}"),
                )?
                else {
                    panic!()
                };
                tx.complete(&w, &Finish::Failed("INVALID_INPUT"), "proc", "host")?;
            }
            Ok(())
        })
        .await
        .unwrap();
    api.ack(100).await;
    assert_eq!(r.progress().acked_seq, 100);
    for name in ["a", "b", "c"] {
        run(r, create(name)).await;
    }
    peer.remaining_disk.store(true, SeqCst);
    run(r, target("c", Kind::Destroy, 2, 1)).await;
    peer.block.store(true, SeqCst);
    let pending = create("pending");
    assert_eq!(api.submit_one(&pending).await.event_seq, 105);
    wait_for(|| peer.starts.load(SeqCst) == 4).await;
    let sample = host.heartbeat(4).await;
    assert_eq!(
        (sample.acked_seq, sample.event_seq, sample.sampled_through),
        (100, 105, 105)
    );
    // Two running, one accepted without an instance row, one residual disk.
    assert_eq!(sample.allocated.cpu_milli, 6000);
    assert_eq!(sample.allocated.memory_mib, 12288);
    assert_eq!(sample.allocated.disk_bytes, 32000);
    assert_eq!(sample.pending_start.cpu_milli, 2000);
    let first = inventory_page(&api, String::new()).await;
    assert_eq!(first.entries[0].box_id, "a");
    run(r, target("b", Kind::Stop, 2, 1)).await;
    let second = inventory_page(&api, first.next_cursor).await;
    assert_eq!(second.entries[0].box_id, "b");
    assert_eq!(second.entries[0].state(), InstanceState::Stopped);
    assert_eq!(second.entries[0].allocated.unwrap().cpu_milli, 0);
    assert_eq!(second.entries[0].spec_cpu_milli, Some(2000));
    let last = inventory_page(&api, second.next_cursor).await;
    assert_eq!(last.entries[0].box_id, "c");
    assert!(last.entries[0].cleanup_pending && last.next_cursor.is_empty());
    assert_eq!(last.entries[0].allocated.unwrap().disk_bytes, 8000);
    assert_eq!(r.progress().event_seq, 106);

    let epoch = REGISTERED_LEDGER + 1;
    let update = |ledger_epoch, acked_seq| {
        Q::PollRunner(PollRunnerRequest {
            runner_process_id: api.process(),
            ledger_epoch: epoch,
            position: Some(CapacityPosition {
                ledger_epoch,
                stream_epoch: sample.stream_epoch,
                acked_seq,
            }),
            ..Default::default()
        })
    };
    assert!(matches!(api.rpc(update(epoch, 99)).await, A::PollRunner(_)));
    api.ack(106).await;
    assert_eq!(
        (r.progress().ledger_epoch, r.progress().acked_seq),
        (epoch, 100)
    );
    let prefix = r.0.attach(true, 0).await.unwrap();
    assert_eq!(prefix.len(), 6);
    for (i, event) in prefix.iter().enumerate() {
        assert_eq!(
            (event.ledger_epoch, event.event_seq),
            (epoch, 101 + i as u64)
        );
    }
    assert_eq!(prefix[5].kind(), CapacityEventKind::Release);
    assert_eq!(prefix[5].box_id, "b");
    let before = r.progress().allocated;
    assert!(matches!(
        api.rpc(update(epoch, 105)).await,
        A::PollRunner(_)
    ));
    assert_eq!(r.0.attach(true, 0).await.unwrap(), prefix[5..]);
    assert_eq!(r.progress().allocated, before);
    peer.release.notify_one();
    wait_for(|| r.progress().inflight == 0).await;
    balanced(r);
    host.shutdown().await;
}

#[tokio::test]
async fn all_apis_offline_then_recover() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    settings.events.items = 3;
    settings.results.items = 3;
    settings.report_interval = Duration::from_secs(300);
    let host = Host::register(settings.clone(), &peer).await;
    let r = &host.runner;
    r.recover().await.unwrap();
    peer.block.store(true, SeqCst);
    let api = host.connect();
    for name in ["one", "two", "three"] {
        assert_eq!(
            api.submit_one(&create(name)).await.outcome(),
            AdmissionOutcome::Accepted
        );
    }
    wait_for(|| peer.starts.load(SeqCst) == 3).await;
    drop(api);
    host.dispatch.shutdown().await.unwrap();
    host.reports.shutdown().await.unwrap();
    peer.release.notify_waiters();
    wait_for(|| r.progress().pending_results == 3).await;
    assert!(r.0.report().await.is_err());
    assert_eq!(r.progress().acked_seq, 0);
    peer.fail_beat.store(true, SeqCst);
    assert!(r.0.publish(10, false).await.is_err());
    assert_eq!(r.progress().pending_results, 3);
    r.0.publish(11, false).await.unwrap();
    let snapshot = RunnerSnapshot::read(&contract::snapshot(&peer)).unwrap();
    assert_eq!(snapshot.event_seq, 3);
    assert!(!snapshot.accepting_create);
    let process = r.process_id().to_string();
    assert_eq!(snapshot.runner_process_id, process);
    let allocated = r.progress().allocated;
    with_frozen_time(async {
        // Advance the heartbeat scheduler. Sample timestamps use wall time.
        let count = peer.beats.lock().unwrap().len();
        tokio::time::advance(Duration::from_millis(15_001)).await;
        wait_for(|| peer.beats.lock().unwrap().len() > count).await;
        let beat = RunnerSnapshot::read(&contract::snapshot(&peer)).unwrap();
        assert_eq!(beat.heartbeat_at_ms, beat.snapshot_at_ms);
        assert_eq!(beat.heartbeat_valid_until_ms, beat.snapshot_at_ms + 60_000);
        for ms in [44_999, 60_000, 180_000] {
            tokio::time::advance(Duration::from_millis(ms)).await;
            tokio::task::yield_now().await;
            let stats = r.progress();
            assert_eq!((stats.acked_seq, stats.pending_results), (0, 3));
            assert_eq!(stats.allocated, allocated);
        }
    })
    .await;
    assert!(r.shutdown().await);
    drop(host.runner);

    let host = Host::register(settings, &peer).await;
    let r = &host.runner;
    let first = RunnerSnapshot::read(&contract::snapshot(&peer)).unwrap();
    assert_eq!(first.runner_process_id, r.process_id());
    assert_eq!(first.heartbeat_seq, 1);
    assert_eq!(first.stream_epoch, snapshot.stream_epoch);
    r.recover().await.unwrap();
    let api = host.connect();
    assert_ne!(api.process(), process);
    assert_eq!(
        (api.registration.acked_seq, api.registration.event_seq),
        (0, 3)
    );
    wait_for(|| !peer.reports.lock().unwrap().is_empty()).await;
    let report = peer.reports.lock().unwrap()[0].clone();
    assert_eq!(report.runner_process_id, api.process());
    assert_eq!(report.events.len(), 3);
    let results = api.unconfirmed().await;
    assert_eq!(results.len(), 3);
    for (i, event) in report.events.iter().enumerate() {
        assert_eq!(event.event_seq, i as u64 + 1);
        assert_eq!(event.runner_process_id, process);
        let result = results
            .iter()
            .find(|res| res.operation_id == event.operation_id)
            .unwrap();
        assert_eq!(result.runner_process_id, process);
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        assert!(peer.store_result(result));
        api.confirm_result(result).await;
    }
    assert_eq!(peer.commit.lock().unwrap().len(), 3);
    assert_eq!(
        api.submit_one(&create("full")).await.reason(),
        Reject::NotAdmitting
    );
    api.ack(3).await;
    assert!(api.unconfirmed().await.is_empty());
    assert!(r.0.accepting());
    assert_eq!(peer.starts.load(SeqCst), 3);
    assert_eq!(inventory(r).await.len(), 3);
    balanced(r);
    host.shutdown().await;
}

#[tokio::test]
async fn capacity_report_backoff_and_progress() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    // Drive the production reporting loop alone. A synchronous mock reply
    // places the retry timer before the test observes each notification.
    let r = Runner::register(
        cfg(&dir),
        async { Ok(Arc::new(Runtime(peer.clone())) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer.clone(),
    )
    .await
    .unwrap();
    prewrite(&r, create("a")).await;
    prewrite(&r, create("b")).await;
    with_frozen_time(async {
        let mut reports = std::pin::pin!(r.0.reports(true));
        peer.drop_replies.store(true, SeqCst);
        next_report(&mut reports, &peer).await;
        for (index, base) in [500u64, 1000, 2000, 4000, 8000, 10000, 500]
            .into_iter()
            .enumerate()
        {
            // First retry sees a valid but stationary ACK. The capped retry
            // advances by one and must immediately send the remaining event.
            peer.drop_replies.store(false, SeqCst);
            if index == 5 {
                peer.ack.store(1, SeqCst);
            }
            let before = peer.reports.lock().unwrap().len();
            tokio::time::advance(Duration::from_millis(base - 1)).await;
            tokio::task::yield_now().await;
            assert!(futures::poll!(&mut reports).is_pending());
            // Fence a possible prefix read on the independent journal thread.
            r.0.db.run(false, |_| Ok(())).await.unwrap();
            assert!(futures::poll!(&mut reports).is_pending());
            assert_eq!(
                peer.reports.lock().unwrap().len(),
                before,
                "early retry at {base}"
            );
            let upper = (base + base / 5 - 1).min(10_000);
            // Tokio's millisecond timer wheel can round up by one tick.
            tokio::time::advance(Duration::from_millis(upper - base + 2)).await;
            next_report(&mut reports, &peer).await;
            if index == 5 {
                // Finish the ACK write before driving the immediate follow-up.
                r.0.db.run(false, |_| Ok(())).await.unwrap();
                next_report(&mut reports, &peer).await;
            }
            let last = peer.reports.lock().unwrap().last().unwrap().clone();
            assert_eq!(last.from_seq, if index < 5 { 1 } else { 2 });
            assert_eq!(last.events.len(), if index < 5 { 2 } else { 1 });
        }
        assert_eq!(r.progress().acked_seq, 1);
    })
    .await;
    assert!(r.shutdown().await);
}

async fn next_report(reports: &mut (impl Future<Output = ()> + Unpin), peer: &Peer) {
    // Even an immediate retry uses sleep_until(now). Give that timer a tick
    // before waiting on the journal, then hold time fixed until the reply.
    assert!(futures::poll!(&mut *reports).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::select! {
        _ = reports => panic!("report loop stopped"),
        _ = peer.reported.notified() => {}
    }
}
