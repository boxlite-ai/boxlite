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
            // Only real RPC failures follow the exponential schedule. Wake
            // signals must not defeat its lower bound. The capped retry
            // advances by one and must immediately send the remaining event.
            r.0.terminal_ready();
            assert!(futures::poll!(&mut reports).is_pending());
            if index == 5 {
                peer.drop_replies.store(false, SeqCst);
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
                // The immediate follow-up loses the reply and must start
                // from the original delay, even after reaching the cap.
                peer.drop_replies.store(true, SeqCst);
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

async fn journal_with_events(dir: &TempDir, peer: &Arc<Peer>, count: usize) -> Runner {
    let mut c = cfg(dir);
    let physical = c.registration.physical.as_mut().unwrap();
    physical.cpu_milli = 128_000;
    physical.mem_mib = 262_144;
    let r = Runner::register(
        c,
        async { Ok(Arc::new(Runtime(peer.clone())) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer.clone(),
    )
    .await
    .unwrap();
    for i in 1..=count {
        prewrite(&r, create(&format!("box{i}"))).await;
    }
    r
}

// Ensure the reporter cannot have an unobserved SQLite read in flight.
async fn no_report_for(
    reports: &mut (impl Future<Output = ()> + Unpin),
    r: &Runner,
    peer: &Peer,
    ms: u64,
) {
    let before = peer.reports.lock().unwrap().len();
    tokio::time::advance(Duration::from_millis(ms)).await;
    assert!(futures::poll!(&mut *reports).is_pending());
    r.0.db.run(false, |_| Ok(())).await.unwrap();
    assert!(futures::poll!(&mut *reports).is_pending());
    assert_eq!(peer.reports.lock().unwrap().len(), before);
    // Move to the deadline. next_report allows one extra Tokio timer tick.
    tokio::time::advance(Duration::from_millis(1)).await;
}

#[tokio::test]
async fn capacity_report_stationary_ack_and_terminal_wakeup() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = journal_with_events(&dir, &peer, 18).await;
    with_frozen_time(async {
        let mut reports = std::pin::pin!(r.0.reports(false));
        r.0.trigger();
        next_report(&mut reports, &peer).await;
        assert_eq!(peer.reports.lock().unwrap()[0].events.len(), 18);
        for delay in [5, 10, 20, 50] {
            r.0.trigger();
            no_report_for(&mut reports, &r, &peer, delay - 1).await;
            next_report(&mut reports, &peer).await;
        }
        // Even a burst of new results wakes only one retry at 5 ms.
        for _ in 0..100 {
            r.0.terminal_ready();
        }
        assert!(futures::poll!(&mut reports).is_pending());
        no_report_for(&mut reports, &r, &peer, 4).await;
        next_report(&mut reports, &peer).await;
        assert_eq!(peer.reports.lock().unwrap().len(), 6);
        {
            let sent = peer.reports.lock().unwrap();
            for probe in &sent[1..] {
                assert_eq!(probe.from_seq, 1);
                assert_eq!(probe.events, sent[0].events[..1]);
            }
        }
        assert_eq!(r.progress().acked_seq, 0);
        let pos = CapacityPosition {
            ledger_epoch: REGISTERED_LEDGER,
            stream_epoch: r.progress().stream_epoch,
            acked_seq: 1,
        };
        assert!(r.0.update(None, Some(pos)).await.unwrap());
        peer.ack.store(1, SeqCst);
        // No additional admission or execution. The ACK itself must wake the loop.
        next_report(&mut reports, &peer).await;
        assert_eq!(peer.reports.lock().unwrap()[6].from_seq, 2);
        assert_eq!(peer.reports.lock().unwrap()[6].events.len(), 17);
        no_report_for(&mut reports, &r, &peer, 4).await;
        next_report(&mut reports, &peer).await;
        assert_eq!(peer.reports.lock().unwrap().len(), 8);
        assert_eq!(peer.reports.lock().unwrap()[7].events.len(), 1);
        assert!(
            r.0.update(
                None,
                Some(CapacityPosition {
                    acked_seq: 18,
                    ..pos
                })
            )
            .await
            .unwrap()
        );
        no_report_for(&mut reports, &r, &peer, 2000).await;
        assert_eq!(r.progress().acked_seq, 18);
    })
    .await;
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn capacity_probe_advances_then_immediately_replays_the_suffix() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = journal_with_events(&dir, &peer, 18).await;
    with_frozen_time(async {
        let mut reports = std::pin::pin!(r.0.reports(true));
        next_report(&mut reports, &peer).await;
        // The entire batch became ready while the first event was blocked.
        peer.ack.store(18, SeqCst);
        no_report_for(&mut reports, &r, &peer, 4).await;
        next_report(&mut reports, &peer).await;
        r.0.db.run(false, |_| Ok(())).await.unwrap();
        next_report(&mut reports, &peer).await;
        r.0.db.run(false, |_| Ok(())).await.unwrap();
        assert!(futures::poll!(&mut reports).is_pending());
        assert_eq!(r.progress().acked_seq, 18);
        let sent = peer.reports.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1].events, sent[0].events[..1]);
        assert_eq!(sent[2].from_seq, 2);
        assert_eq!(sent[2].events, sent[0].events[1..]);
    })
    .await;
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn capacity_probe_queued_before_a_concurrent_ack_reads_the_full_suffix() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = journal_with_events(&dir, &peer, 18).await;
    let probe = crate::next::capacity::Prefix::Probe { acked_seq: 0 };
    let pos = CapacityPosition {
        ledger_epoch: REGISTERED_LEDGER,
        stream_epoch: r.progress().stream_epoch,
        acked_seq: 1,
    };
    assert!(r.0.update(None, Some(pos)).await.unwrap());
    let events =
        r.0.db
            .run(false, move |tx| tx.prefix("host", probe, usize::MAX))
            .await
            .unwrap();
    assert_eq!(events.len(), 17);
    assert_eq!(events[0].event_seq, 2);
    assert_eq!(events[16].event_seq, 18);
    assert_eq!(r.progress().attached, 0);
    assert_eq!(r.progress().acked_seq, 1);
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn capacity_probe_lost_reply_uses_failure_backoff_and_replays_full_prefix() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = journal_with_events(&dir, &peer, 18).await;
    with_frozen_time(async {
        let mut reports = std::pin::pin!(r.0.reports(true));
        next_report(&mut reports, &peer).await;
        peer.drop_replies.store(true, SeqCst);
        no_report_for(&mut reports, &r, &peer, 4).await;
        next_report(&mut reports, &peer).await;
        peer.drop_replies.store(false, SeqCst);
        peer.ack.store(18, SeqCst);
        r.0.terminal_ready();
        no_report_for(&mut reports, &r, &peer, 499).await;
        assert_eq!(r.progress().acked_seq, 0);
        tokio::time::advance(Duration::from_millis(100)).await;
        next_report(&mut reports, &peer).await;
        r.0.db.run(false, |_| Ok(())).await.unwrap();
        assert!(futures::poll!(&mut reports).is_pending());
        assert_eq!(r.progress().acked_seq, 18);
        let sent = peer.reports.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[1].events, sent[0].events[..1]);
        assert_eq!(sent[2], sent[0]);
    })
    .await;
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn capacity_report_rechecks_unconfirmed_attachment() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = journal_with_events(&dir, &peer, 2).await;
    with_frozen_time(async {
        let mut reports = std::pin::pin!(r.0.reports(false));
        assert!(futures::poll!(&mut reports).is_pending());
        let batch = r.0.attach(false, 0).await.unwrap();
        assert_eq!(batch.len(), 2);
        assert!(futures::poll!(&mut reports).is_pending());
        no_report_for(&mut reports, &r, &peer, 19).await;
        next_report(&mut reports, &peer).await;
        assert_eq!(peer.reports.lock().unwrap()[0].events, batch);
        assert_eq!(r.progress().acked_seq, 0);
    })
    .await;
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn a_resuming_full_runner_should_not_advertise_two_open_launch_paths() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    settings.admission = 1;
    settings.report_interval = Duration::from_secs(300);
    let host = Host::register(settings, &peer).await;
    host.runner.recover().await.unwrap();
    let api = host.connect();
    assert_eq!(
        run(&host.runner, create("existing")).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    assert_eq!(
        run(&host.runner, target("existing", Kind::Stop, 2, 1))
            .await
            .outcome(),
        ExecutionOutcome::Succeeded
    );
    peer.block.store(true, SeqCst);
    assert_eq!(
        api.submit_one(&create("busy")).await.outcome(),
        AdmissionOutcome::Accepted
    );
    for (version, draining) in [(1, true), (2, false)] {
        let reply = api
            .rpc(Q::Submit(SubmitRequest {
                target_runner_process_id: api.process(),
                control: Some(ControlState {
                    control_version: version,
                    draining,
                    retiring: false,
                }),
                ..Default::default()
            }))
            .await;
        assert!(matches!(reply, A::Submit(_)));
        if draining {
            let stopped = host.heartbeat(10).await;
            assert!(!stopped.accepting_start && !stopped.accepting_create);
            assert_eq!(stopped.applied_control_rev, Some(1));
        }
    }
    let beat = host.heartbeat(11).await;
    assert_eq!(beat.applied_control_rev, Some(2));
    assert_eq!(beat.runner_process_id, api.process());
    let create_reason = api.submit_one(&create("other")).await.reason();
    let start_reason = api
        .submit_one(&target("existing", Kind::Start, 3, 1))
        .await
        .reason();
    peer.release.notify_one();
    wait_for(|| host.runner.progress().inflight == 0 && host.runner.0.scheduler.idle()).await;
    let free = host.heartbeat(12).await;
    assert!(free.accepting_start && free.accepting_create);
    host.shutdown().await;
    assert_eq!(create_reason, Reject::AdmissionFull);
    assert_eq!(start_reason, Reject::AdmissionFull);
    assert_eq!(
        (beat.accepting_create, beat.accepting_start),
        (false, false),
        "fresh resumed heartbeat while both new admissions were rejected with AdmissionFull"
    );
}
