use super::*;
use crate::next::tests::recovery::prewrite;

#[tokio::test]
async fn create_recovery_at_commit_boundaries() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let r = &host.runner;
    let api = host.connect();
    let mut finished = Vec::new();
    for name in ["live", "exited", "unverified"] {
        let op = create(name);
        assert_eq!(
            api.submit_one(&op).await.outcome(),
            AdmissionOutcome::Accepted
        );
        wait_for(|| r.progress().pending_results == finished.len() as u64 + 1).await;
        let result = api.finished(&op).await;
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        finished.push(result);
    }
    // Stop at the two durable boundaries without running graceful completion.
    let before = prewrite(r, create("before")).await;
    let mut launched = prewrite(r, create("launched")).await;
    assert!(matches!(
        r.0.execute(&mut launched, false).await,
        Some(Finish::Running(_))
    ));
    let mut unknown = prewrite(r, create("unknown")).await;
    assert!(matches!(
        r.0.execute(&mut unknown, false).await,
        Some(Finish::Running(_))
    ));
    assert_eq!((r.progress().inflight, peer.starts.load(SeqCst)), (3, 5));
    host.shutdown().await;
    {
        let vms = peer.instances.lock().unwrap();
        vms["unknown"].status.store(3, SeqCst);
        vms["unverified"].status.store(3, SeqCst);
        vms["exited"].status.store(2, SeqCst);
    }
    let host = Host::start(&dir, &peer).await;
    let r = &host.runner;
    let api = host.connect();
    for work in [&before, &launched] {
        let result = api.finished(&work.item).await;
        assert_eq!(result.instance_id, work.id);
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    }
    assert_eq!(
        api.progress(&unknown.item).await.state(),
        OperationProgressState::Accepted
    );
    assert_eq!((r.progress().inflight, peer.starts.load(SeqCst)), (1, 6));
    let pending = api.unconfirmed().await;
    assert_eq!(pending.len(), 5);
    for result in finished {
        assert!(pending.contains(&result));
    }
    let rows = inventory(r).await;
    for (name, state) in [
        ("live", InstanceState::Started),
        ("unverified", InstanceState::PendingVerify),
        ("exited", InstanceState::Exited),
    ] {
        let entry = rows.iter().find(|e| e.box_id == name).unwrap();
        assert_eq!(entry.state(), state);
        let mut expected = create(name).reserved.unwrap();
        if state == InstanceState::Exited {
            expected.cpu_milli = 0;
            expected.mem_mib = 0;
        }
        assert_eq!(entry.allocated, Some(expected));
    }
    assert_eq!(r.progress().event_seq, 7);
    let events = r.0.attach(true, 0).await.unwrap();
    assert_eq!(events[6].kind(), CapacityEventKind::Release);
    assert_eq!(events[6].box_id, "exited");
    assert_eq!(events[6].resources.unwrap().disk_bytes, 0);
    balanced(r);
    host.shutdown().await;
    peer.instances.lock().unwrap()["unknown"]
        .status
        .store(1, SeqCst);
    let host = Host::start(&dir, &peer).await;
    let verified = host.connect().finished(&unknown.item).await;
    assert_eq!(verified.instance_id, unknown.id);
    assert_eq!(verified.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(
        (host.runner.progress().event_seq, peer.starts.load(SeqCst)),
        (7, 6)
    );
    host.shutdown().await;
}

#[tokio::test]
async fn failed_create_releases_actual_resources_once() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    let r = &host.runner;
    let op = create("failed");
    let all = op.reserved.unwrap();
    peer.fail_after_spawn.store(true, SeqCst);
    peer.missing_evidence.store(true, SeqCst);
    peer.remaining_disk.store(true, SeqCst);
    assert_eq!(
        api.submit_one(&op).await.outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| r.progress().pending_results == 1).await;
    let failed = api.unconfirmed().await.pop().unwrap();
    assert_eq!(failed.outcome(), ExecutionOutcome::Failed);
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, None);
    assert_eq!(r.progress().allocated, all);
    assert_eq!(r.progress().event_seq, 1);
    peer.missing_evidence.store(false, SeqCst);
    peer.processes_alive.store(true, SeqCst);
    // The cleanup worker times out if descendants outlive the runtime handle.
    r.0.observe(true, false).await.unwrap();
    assert_eq!((r.progress().event_seq, r.progress().allocated), (1, all));
    peer.processes_alive.store(false, SeqCst);
    r.0.observe(true, false).await.unwrap();
    let disk = Resources {
        disk_bytes: all.disk_bytes,
        ..Default::default()
    };
    assert_eq!(r.progress().allocated, disk);
    assert_eq!(
        host.heartbeat(20).await.allocated.disk_bytes,
        disk.disk_bytes
    );
    assert!(inventory(r).await[0].cleanup_pending);
    peer.remaining_disk.store(false, SeqCst);
    for _ in 0..2 {
        r.0.observe(true, false).await.unwrap();
    }
    assert!(!r.0.report().await.unwrap());
    let events = peer.reports.lock().unwrap().last().unwrap().events.clone();
    assert_eq!(events.len(), 3);
    let compute = Resources {
        disk_bytes: 0,
        ..all
    };
    for (i, amount) in [all, compute, disk].into_iter().enumerate() {
        let event = &events[i];
        assert_eq!(event.event_seq, i as u64 + 1);
        assert_eq!(event.operation_id, op.operation_id);
        assert_eq!(
            event.kind(),
            if i == 0 {
                CapacityEventKind::Occupy
            } else {
                CapacityEventKind::Release
            }
        );
        assert_eq!(event.resources, Some(amount));
    }
    api.ack(3).await;
    assert_eq!(api.unconfirmed().await, [failed]);
    assert_eq!(r.progress().allocated, Resources::default());
    assert!(inventory(r).await.is_empty());
    balanced(r);
    host.shutdown().await;
}

async fn reject_launches(host: &Host) {
    for op in [create("new"), target("box", Kind::Start, 3, 1)] {
        let receipt = host.connect().submit_one(&op).await;
        assert_eq!(receipt.outcome(), AdmissionOutcome::Rejected);
        assert_eq!(receipt.reason(), Reject::NotAdmitting);
    }
}

async fn stop_and_destroy(host: &Host) {
    let r = &host.runner;
    let before = r.progress().event_seq;
    for (kind, box_op_seq) in [(Kind::Stop, 2), (Kind::Destroy, 3)] {
        let op = target("box", kind, box_op_seq, 1);
        let api = host.connect();
        assert_eq!(
            api.submit_one(&op).await.outcome(),
            AdmissionOutcome::Accepted
        );
        wait_for(|| r.progress().inflight == 0).await;
        let result = api.finished(&op).await;
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        if kind == Kind::Stop {
            // Use a legal Start target, so state validation cannot mask the gate.
            reject_launches(host).await;
        }
    }
    assert_eq!(r.progress().event_seq, before + 2);
    assert!(inventory(r).await.is_empty());
}

#[tokio::test]
async fn journal_fault_admission_matrix() {
    for fault in ["event_log_gap", "allocation_mismatch", "corrupt"] {
        let dir = TempDir::new().unwrap();
        let peer = Arc::new(Peer::default());
        let host = Host::start(&dir, &peer).await;
        let result = run(&host.runner, create("box")).await;
        let stream = host.runner.progress().stream_epoch;
        host.shutdown().await;
        let settings = cfg(&dir);
        if fault == "corrupt" {
            // The journal thread closes asynchronously. Its last WAL checkpoint
            // can restore the header if we overwrite the file before it exits.
            let mut wal = settings.journal.clone().into_os_string();
            wal.push("-wal");
            let wal = PathBuf::from(wal);
            wait_for(|| !wal.try_exists().unwrap()).await;
            std::fs::write(&settings.journal, b"invalid SQLite header").unwrap();
            let attempt = Runner::register(
                settings,
                async { panic!("opened runtime on corrupt journal") },
                peer.clone(),
                peer.clone(),
                peer.clone(),
            )
            .await;
            assert!(attempt.is_err());
            assert_eq!(peer.registrations.lock().unwrap().len(), 1);
            assert_eq!(peer.starts.load(SeqCst), 1);
            assert_eq!(peer.removes.load(SeqCst), 0);
            continue;
        }
        let sql = if fault == "event_log_gap" {
            "DELETE FROM capacity_event WHERE seq=1"
        } else {
            "UPDATE host_meta SET allocated_cpu_milli=3000"
        };
        assert_eq!(
            rusqlite::Connection::open(settings.journal)
                .unwrap()
                .execute(sql, [])
                .unwrap(),
            1
        );
        let host = Host::start(&dir, &peer).await;
        let api = host.connect();
        let r = &host.runner;
        assert_eq!(r.progress().fault, Some(fault));
        assert_eq!(r.progress().stream_epoch, stream);
        assert_eq!(api.unconfirmed().await, [result]);
        assert_eq!(
            api.progress(&create("box")).await.state(),
            OperationProgressState::Finished
        );
        stop_and_destroy(&host).await;
        if fault == "event_log_gap" {
            api.ack(3).await;
            assert_eq!(r.progress().acked_seq, 0);
            assert!(!r.0.report().await.unwrap());
            assert!(peer.reports.lock().unwrap().is_empty());
        }
        assert_eq!(peer.starts.load(SeqCst), 1);
        host.shutdown().await;
    }
}

async fn control(api: &ApiMock, version: u64, retiring: bool) {
    let reply = api
        .rpc(Q::PollRunner(PollRunnerRequest {
            runner_process_id: api.process(),
            control: Some(ControlState {
                control_version: version,
                draining: true,
                retiring,
            }),
            ..Default::default()
        }))
        .await;
    assert!(matches!(reply, A::PollRunner(_)));
}

#[tokio::test]
async fn draining_and_retiring_across_restart() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let created = run(&host.runner, create("box")).await;
    let old = host.connect();
    control(&old, 1, false).await;
    let beat = host.heartbeat(10).await;
    assert!(!beat.accepting_create && !beat.accepting_start && !beat.retiring);
    stop_and_destroy(&host).await;
    control(&old, 2, true).await;
    host.shutdown().await;
    let host = Host::start(&dir, &peer).await;
    let api = host.connect();
    assert_ne!(old.process(), api.process());
    let A::Submit(reply) = api
        .rpc(Q::Submit(SubmitRequest {
            target_runner_process_id: old.process(),
            items: vec![create("late")],
            ..Default::default()
        }))
        .await
    else {
        panic!("missing submit")
    };
    assert_eq!(reply.outcomes, [SubmitOutcome::WrongProcess as i32]);
    control(&api, 1, false).await;
    reject_launches(&host).await;
    for kind in [Kind::Stop, Kind::Destroy] {
        assert_eq!(
            api.submit_one(&target("box", kind, 4, 1)).await.reason(),
            Reject::NotAdmitting
        );
    }
    let beat = host.heartbeat(20).await;
    assert!(beat.retiring && !beat.retired);
    assert_eq!(beat.applied_control_rev, Some(2));
    let results = api.unconfirmed().await;
    assert_eq!(results.len(), 3);
    assert!(results.contains(&created));
    api.ack(3).await;
    assert!(!host.heartbeat(21).await.retired);
    for result in results {
        api.confirm_result(&result).await;
    }
    wait_for(|| host.runner.0.scheduler.idle()).await;
    assert!(host.heartbeat(22).await.retired);
    assert_eq!(peer.starts.load(SeqCst), 1);
    host.shutdown().await;
}
