//! Drive the native Runner through the API socket. The API owns the Redis
//! ledger, so simulate replication lag at the boundary Runner can observe.
use super::*;
use cp_contracts::types::MAX_LUA;

#[tokio::test]
async fn start_epoch_must_leave_room_for_the_next_run() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    run(&host.runner, create("box")).await;
    run(&host.runner, target("box", Kind::Stop, 2, 1)).await;
    // Place a real stopped instance at the last legal Start target.
    let db = rusqlite::Connection::open(&host.runner.0.cfg.journal).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE instance SET run_epoch=? WHERE box_id='box' AND state='STOPPED'",
            [MAX_LUA - 1],
        )
        .unwrap(),
        1
    );
    let current = target("box", Kind::Start, 3, MAX_LUA - 1);
    let A::Submit(reply) = api
        .rpc(Q::Submit(SubmitRequest {
            target_runner_process_id: api.process(),
            items: [0, MAX_LUA, MAX_LUA + 1, MAX_LUA - 1]
                .map(|epoch| target("box", Kind::Start, 3, epoch))
                .into(),
            ..Default::default()
        }))
        .await
    else {
        panic!("expected submission outcomes")
    };
    let malformed = SubmitOutcome::Malformed as i32;
    assert_eq!(
        reply.outcomes,
        [
            malformed,
            malformed,
            malformed,
            SubmitOutcome::Queued as i32
        ]
    );
    let receipt = api.receipt().await;
    assert_eq!(receipt.outcome(), AdmissionOutcome::Accepted);
    wait_for(|| host.runner.progress().inflight == 0).await;
    assert_eq!(api.finished(&current).await.run_epoch, MAX_LUA);
    let replay = api.submit_one(&current).await;
    assert_eq!(replay.outcome(), AdmissionOutcome::Duplicate);
    assert_eq!(replay.original.unwrap().receipt, Some(receipt));
    assert_eq!(peer.starts.load(SeqCst), 2);
    assert_eq!(host.runner.progress().event_seq, 3);
    host.shutdown().await;
}

#[tokio::test]
async fn start_epoch_must_match_even_with_a_newer_box_op_seq() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    let op = create("box");
    let all = op.reserved.unwrap();
    let compute = Resources {
        disk_bytes: 0,
        ..all
    };
    api.execute(op, all).await;
    api.execute(target("box", Kind::Stop, 2, 1), compute).await;
    api.execute(target("box", Kind::Start, 3, 1), compute).await;
    api.execute(target("box", Kind::Stop, 4, 2), compute).await;
    host.shutdown().await;

    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    let before = inventory(&host.runner).await;
    assert_eq!(before[0].state(), InstanceState::Stopped);
    assert_eq!(before[0].run_epoch, 2);
    let stats = host.runner.progress();
    for epoch in [1, 3] {
        let wrong = target("box", Kind::Start, 5, epoch);
        let receipt = api.submit_one(&wrong).await;
        assert_eq!(receipt.outcome(), AdmissionOutcome::Rejected, "{receipt:?}");
        assert_eq!(receipt.reason(), Reject::VersionMismatch);
        assert_eq!(
            api.progress(&wrong).await.state(),
            OperationProgressState::NotFound
        );
    }
    assert_eq!(inventory(&host.runner).await, before);
    assert_eq!(host.runner.progress().event_seq, stats.event_seq);
    assert_eq!(host.runner.progress().allocated, stats.allocated);
    assert_eq!(peer.starts.load(SeqCst), 2);

    let current = target("box", Kind::Start, 5, 2);
    let result = api.execute(current.clone(), compute).await;
    assert_eq!(result.run_epoch, 3);
    let replay = api.submit_one(&current).await;
    assert_eq!(replay.outcome(), AdmissionOutcome::Duplicate);
    let original = replay.original.unwrap();
    assert_eq!(
        original.receipt.as_ref().unwrap().event_seq,
        stats.event_seq + 1
    );
    assert_eq!(*original, api.progress(&current).await.progress.unwrap());
    assert_eq!(
        api.submit_one(&target("box", Kind::Start, 5, 1))
            .await
            .reason(),
        Reject::InputConflict
    );
    assert_eq!(peer.starts.load(SeqCst), 3);
    assert_eq!(host.runner.progress().event_seq, stats.event_seq + 1);
    assert_eq!(host.runner.progress().allocated, all);
    host.shutdown().await;
}

// The API commits a contiguous event prefix and may deliver its ACK later.
// Promotion rolls back the prefix independently of the API's ledger epoch.
struct RedisLedger {
    primary: CapacityPosition,
    replica: CapacityPosition,
}

impl RedisLedger {
    fn new(runner: &Runner) -> Self {
        let stats = runner.progress();
        let primary = CapacityPosition {
            ledger_epoch: stats.ledger_epoch,
            stream_epoch: stats.stream_epoch,
            acked_seq: stats.acked_seq,
        };
        Self {
            primary,
            replica: primary,
        }
    }

    fn commit(&mut self, event: &CapacityEvent) -> CapacityPosition {
        assert_eq!(event.stream_epoch, self.primary.stream_epoch);
        assert_eq!(event.ledger_epoch, self.primary.ledger_epoch);
        assert_eq!(event.event_seq, self.primary.acked_seq + 1);
        self.primary.acked_seq = event.event_seq;
        self.primary
    }

    fn replicate(&mut self) {
        self.replica = self.primary;
    }

    fn promote(&mut self) {
        self.primary = self.replica;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum AckDelivery {
    BeforePromotion,
    BeforeEpochChange,
    AfterEpochChange,
}

#[tokio::test]
async fn confirmed_result_replays_only_capacity_debt_until_matching_ack() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    peer.drop_replies.store(true, SeqCst);
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    let op = create("waiting-capacity");
    let result = run(&host.runner, op.clone()).await;
    let events = host.runner.0.attach(true, 0).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind(), CapacityEventKind::Occupy);
    assert!(peer.store_result(&result));
    api.confirm_result(&result).await;
    assert!(api.unconfirmed().await.is_empty());
    assert_eq!(host.runner.progress().acked_seq, 0);
    host.shutdown().await;

    // Restart with no pending results and no additional submissions.
    // The independent reporter must still send the original occupancy.
    peer.reports.lock().unwrap().clear();
    let host = Host::start(&dir, &peer).await;
    let successor = host.connect();
    assert_ne!(successor.process(), api.process());
    assert!(successor.unconfirmed().await.is_empty());
    wait_for(|| !peer.reports.lock().unwrap().is_empty()).await;
    let replay = peer.reports.lock().unwrap()[0].clone();
    assert_eq!(replay.runner_process_id, successor.process());
    assert_eq!(replay.events, events);
    let progress = successor.progress(&op).await;
    assert_eq!(progress.state(), OperationProgressState::Finished);
    let progress = progress.progress.unwrap();
    assert_eq!(progress.receipt.unwrap().event_seq, events[0].event_seq);
    assert!(progress.result.is_none());
    successor
        .poll(Some(CapacityPosition {
            stream_epoch: events[0].stream_epoch + 1,
            ledger_epoch: REGISTERED_LEDGER,
            acked_seq: 1,
        }))
        .await;
    assert_eq!(host.runner.0.attach(true, 0).await.unwrap(), events);
    successor.ack(1).await;
    assert_eq!(host.runner.progress().acked_seq, 1);
    assert!(host.runner.0.attach(true, 0).await.unwrap().is_empty());
    host.shutdown().await;

    let host = Host::start(&dir, &peer).await;
    let restored = host.connect();
    assert_eq!(restored.registration.acked_seq, 1);
    assert_eq!(
        restored.submit_one(&op).await.outcome(),
        AdmissionOutcome::Duplicate
    );
    assert!(restored.unconfirmed().await.is_empty());
    assert!(host.runner.0.attach(true, 0).await.unwrap().is_empty());
    assert_eq!(Some(host.runner.progress().allocated), op.reserved);
    assert_eq!(peer.starts.load(SeqCst), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn promotion_cannot_reopen_a_confirmed_create_after_runner_restart() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    let mut ledger = RedisLedger::new(&host.runner);
    let op = create("persist");
    let result = run(&host.runner, op.clone()).await;
    let event = host.runner.0.attach(true, 0).await.unwrap().pop().unwrap();
    api.poll(Some(ledger.commit(&event))).await;
    assert!(peer.store_result(&result));
    api.confirm_result(&result).await;
    host.shutdown().await;

    let host = Host::start(&dir, &peer).await;
    let successor = host.connect();
    assert_ne!(successor.process(), api.process());
    assert_eq!(successor.registration.acked_seq, 1);
    // A registration against the already regressed ledger would fail at the API.
    ledger.promote();
    assert_eq!(ledger.primary.acked_seq, 0);
    successor.poll(Some(ledger.primary)).await;
    assert_eq!(host.runner.progress().acked_seq, 1);
    assert!(host.runner.0.attach(true, 0).await.unwrap().is_empty());
    let duplicate = successor.submit_one(&op).await;
    assert_eq!(duplicate.outcome(), AdmissionOutcome::Duplicate);
    let progress = successor.progress(&op).await;
    assert_eq!(progress.state(), OperationProgressState::Finished);
    assert_eq!(duplicate.original.as_deref(), progress.progress.as_ref());
    assert!(progress.progress.unwrap().result.is_none());
    assert_eq!(
        inventory(&host.runner).await[0].instance_id,
        result.instance_id
    );
    assert_eq!(Some(host.runner.progress().allocated), op.reserved);
    assert_eq!(peer.starts.load(SeqCst), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn promotion_after_success_can_lose_a_release() {
    use AckDelivery::*;
    for delivery in [BeforePromotion, BeforeEpochChange, AfterEpochChange] {
        let dir = TempDir::new().unwrap();
        let peer = Arc::new(Peer::default());
        let host = Host::start(&dir, &peer).await;
        let api = host.connect();
        let r = &host.runner;
        let mut ledger = RedisLedger::new(r);
        let op = create("box");
        let closed = create("cancelled");
        assert_eq!(api.close_attempt(&closed).await, CloseOutcome::Closed);
        run(r, op.clone()).await;
        let first = r.0.attach(true, 0).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind(), CapacityEventKind::Occupy);
        api.poll(Some(ledger.commit(&first[0]))).await;
        ledger.replicate();

        let stop = target("box", Kind::Stop, 2, 1);
        let result = run(r, stop.clone()).await;
        let release = r.0.attach(true, 0).await.unwrap().pop().unwrap();
        assert_eq!(release.kind(), CapacityEventKind::Release);
        assert_eq!(release.operation_id, result.operation_id);
        let delayed = ledger.commit(&release);
        if delivery == BeforePromotion {
            api.poll(Some(delayed)).await;
        }
        ledger.promote();
        assert_eq!(ledger.primary.acked_seq, 1);
        let successor = host.connect();
        if delivery == BeforeEpochChange {
            api.poll(Some(delayed)).await;
        }
        ledger.primary.ledger_epoch += 1;
        successor.poll(Some(ledger.primary)).await;
        if delivery == AfterEpochChange {
            api.poll(Some(delayed)).await;
        }

        let snapshot = host.heartbeat(10).await;
        assert_eq!(snapshot.ledger_epoch, ledger.primary.ledger_epoch);
        assert_eq!(snapshot.event_seq, 2);
        assert_eq!(snapshot.allocated.cpu_milli, 0);
        assert_eq!(snapshot.allocated.memory_mib, 0);
        assert_eq!(
            snapshot.allocated.disk_bytes,
            op.reserved.unwrap().disk_bytes
        );
        let replay = r.0.attach(true, 0).await.unwrap();
        if delivery == AfterEpochChange {
            assert_eq!(snapshot.acked_seq, 1);
            assert_eq!(
                replay,
                [CapacityEvent {
                    ledger_epoch: ledger.primary.ledger_epoch,
                    ..release
                }]
            );
            successor.poll(Some(ledger.commit(&replay[0]))).await;
        } else {
            // A local ACK beyond the promoted prefix requires reconciliation.
            assert_eq!(snapshot.acked_seq, 2);
            assert!(replay.is_empty());
        }
        assert_eq!(r.progress().acked_seq, 2);
        assert_eq!(successor.finished(&stop).await, result);
        assert_eq!(
            successor.submit_one(&op).await.outcome(),
            AdmissionOutcome::Duplicate
        );
        assert_eq!(successor.submit_one(&closed).await.reason(), Reject::Closed);
        assert_eq!(inventory(r).await[0].state(), InstanceState::Stopped);
        assert_eq!(peer.starts.load(SeqCst), 1);
        assert_eq!(r.progress().event_seq, 2);
        balanced(r);
        host.shutdown().await;
    }
}
