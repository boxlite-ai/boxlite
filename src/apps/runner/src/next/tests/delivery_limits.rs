use super::*;

#[tokio::test]
async fn capacity_splits_large_events_at_the_frame_boundary() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    let max = settings.rpc.frame_bytes;
    settings.report_interval = Duration::from_secs(300);
    let r = open(settings, &peer).await;
    let session = r.session();
    for id in ["a", "b"] {
        let mut item = create(id);
        item.hold_id = "h".repeat(5 << 20);
        submit(&r, &session, vec![item]).await;
        wait_for(|| r.0.workers.is_empty()).await;
    }
    let page = poll(&r, &session, 1000).await;
    assert_eq!(page.results.len(), 2);
    assert_eq!(page.capacity_events.len(), 1);
    assert_eq!(page.capacity_events[0].event_seq, 1);
    assert_eq!(r.progress().attached, 1);
    let frame = WireResponse {
        request_id: u64::MAX,
        runner: Some(RunnerResponse {
            msg: Some(A::PollRunner(page)),
        }),
        ..Default::default()
    };
    assert!(frame.encoded_len() <= max);
    // Restart with both events unacknowledged. The report loop must send
    // two consecutive prefixes even if the API can acknowledge both.
    r.shutdown().await;
    drop(session);
    drop(r);
    peer.reports.lock().unwrap().clear();
    peer.ack.store(2, Ordering::SeqCst);
    let r = open(cfg(&dir), &peer).await;
    wait_for(|| r.progress().acked_seq == 2).await;
    let reports = std::mem::take(&mut *peer.reports.lock().unwrap());
    assert_eq!(reports.len(), 2);
    for (n, report) in reports.into_iter().enumerate() {
        assert_eq!(report.from_seq, n as u64 + 1);
        assert_eq!(report.events.len(), 1);
        assert_eq!(report.events[0].event_seq, report.from_seq);
        let frame = WireRequest {
            request_id: u64::MAX,
            timeout_ms: u64::MAX,
            trace: Some(Trace {
                trace_id: vec![0; 16],
                span_id: u64::MAX,
                sampled: true,
            }),
            control_plane: Some(ControlPlaneRequest {
                msg: Some(control_plane_request::Msg::ReportCapacityEvents(report)),
            }),
            ..Default::default()
        };
        assert!(frame.encoded_len() <= max);
    }
    r.shutdown().await;
}

#[tokio::test]
async fn poll_budget_includes_receipts_before_marking_events_attached() {
    let dir = TempDir::new().unwrap();
    let mut settings = cfg(&dir);
    settings.rpc.frame_bytes = 65536;
    let peer = Arc::new(Peer::default());
    let r = open(settings, &peer).await;
    let s = r.session();
    let mut item = create("a");
    item.hold_id = "h".repeat(60000);
    submit(&r, &s, vec![item.clone()]).await;
    wait_for(|| r.0.workers.is_empty()).await;
    // Duplicate receipts include the saved result. The hold is not part of
    // the input fingerprint and need not be repeated in full.
    item.hold_id = "retry".into();
    submit(&r, &s, vec![item; 50]).await;
    wait_for(|| r.0.workers.is_empty()).await;
    let page = poll(&r, &s, 0).await;
    assert_eq!(page.receipts.len(), 51);
    assert_eq!(page.results.len(), 1);
    assert!(page.capacity_events.is_empty());
    assert_eq!(r.progress().attached, 0);
    with_frozen_time(async {
        // A release still respects the byte budget and leaves the next
        // ordinary poll free to start its own cooldown.
        assert!(r.0.attach(true, 65536).await.unwrap().is_empty());
        assert_eq!(r.progress().attached, 0);
        let events = r.0.attach(true, 0).await.unwrap();
        assert_eq!(events[0].event_seq, 1);
        assert_eq!(r.0.attach(false, 0).await.unwrap(), events);
        assert!(r.0.attach(false, 0).await.unwrap().is_empty());
    })
    .await;
    assert_eq!(r.progress().attached, 1);
    r.shutdown().await;
}

#[tokio::test]
async fn unreportable_single_event_is_rejected_before_admission() {
    let dir = TempDir::new().unwrap();
    let mut settings = cfg(&dir);
    settings.rpc.frame_bytes = 65536;
    settings.registration.runner_id = "r".repeat(255);
    let peer = Arc::new(Peer::default());
    let r = open(settings, &peer).await;
    let mut item = create("a");
    item.payload = Some(Payload::Create(CreateInput {
        runtime_spec: b"{}".to_vec(),
    }));
    item.hold_id = "h".repeat(65536 - 256);
    let request = Q::Submit(SubmitRequest {
        target_runner_process_id: r.process_id().into(),
        items: vec![item],
        ..Default::default()
    });
    assert!(
        RunnerRequest {
            msg: Some(request.clone())
        }
        .encoded_len()
            + 80
            <= 65536
    );
    let A::Submit(response) = call(&r.session(), request).await else {
        panic!()
    };
    assert_eq!(response.outcomes, [SubmitOutcome::Malformed as i32]);
    assert_eq!(r.progress().event_seq, 0);
    r.shutdown().await;
}

#[tokio::test]
async fn pending_receipts_bound_duplicates_and_reject_whole_batches() {
    let dir = TempDir::new().unwrap();
    let mut settings = cfg(&dir);
    settings.rpc.pending_items = 2;
    let peer = Arc::new(Peer::default());
    let r = open(settings, &peer).await;
    let item = create("a");
    run(&r, item.clone()).await;
    let s = r.session();
    submit(&r, &s, vec![item.clone()]).await;
    let attempt = |items| RunnerRequest {
        msg: Some(Q::Submit(SubmitRequest {
            target_runner_process_id: r.process_id().into(),
            items,
            ..Default::default()
        })),
    };
    assert!(matches!(
        s.call(attempt(vec![create("b"), item.clone()])).await.msg,
        Some(A::Error(_))
    ));
    submit(&r, &s, vec![item.clone()]).await;
    assert!(matches!(
        s.call(attempt(vec![item.clone()])).await.msg,
        Some(A::Error(_))
    ));
    let other = r.session();
    submit(&r, &other, vec![item.clone()]).await;
    assert_eq!(
        poll(&r, &other, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Duplicate
    );
    let mut receipts = poll(&r, &s, 1000).await.receipts;
    if receipts.len() < 2 {
        receipts.extend(poll(&r, &s, 1000).await.receipts);
    }
    assert_eq!(receipts.len(), 2);
    assert!(
        receipts
            .iter()
            .all(|r| r.outcome() == AdmissionOutcome::Duplicate)
    );
    assert_eq!(
        status(&r, &create("b")).await,
        OperationProgressState::NotFound
    );
    submit(&r, &s, vec![item.clone(), item]).await;
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    r.shutdown().await;
}

#[tokio::test]
async fn receipt_reservation_returns_to_same_connection_after_panic() {
    let dir = TempDir::new().unwrap();
    let mut settings = cfg(&dir);
    settings.rpc.pending_items = 1;
    let peer = Arc::new(Peer::default());
    let r = open(settings, &peer).await;
    let s = r.session();
    r.0.scheduler
        .panic_before_admission
        .store(true, Ordering::SeqCst);
    submit(&r, &s, vec![create("a")]).await;
    wait_for(|| r.0.workers.is_empty()).await;
    assert_eq!(
        status(&r, &create("a")).await,
        OperationProgressState::NotFound
    );
    submit(&r, &s, vec![create("a")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    r.shutdown().await;
}

#[tokio::test]
async fn query_and_duplicate_forward_the_original_result_bytes() {
    #[derive(prost::Message)]
    struct Progress {
        #[prost(bytes, optional, tag = "2")]
        result: Option<Vec<u8>>,
    }
    #[derive(prost::Message)]
    struct TypedProgress {
        #[prost(message, optional, tag = "2")]
        result: Option<ExecutionResult>,
    }
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let item = create("a");
    let original = run(&r, item.clone()).await;
    r.shutdown().await;
    drop(r);
    let mut bytes = original.encode_to_vec();
    bytes.extend([0xa0, 0x06, 0x01]); // unknown field 100 from another writer
    rusqlite::Connection::open(cfg(&dir).journal)
        .unwrap()
        .execute(
            "UPDATE operation SET result_bytes=? WHERE operation_id=?",
            rusqlite::params![bytes, item.operation_id],
        )
        .unwrap();
    let r = open(cfg(&dir), &peer).await;
    let s = r.session();
    let request = Q::QueryOperationProgress(QueryOperationProgressRequest {
        runner_process_id: r.process_id().into(),
        org_id: item.org_id.clone(),
        operation_id: item.operation_id.clone(),
        attempt_no: item.attempt_no,
    });
    let A::QueryOperationProgress(reply) = call(&s, request.clone()).await else {
        panic!()
    };
    submit(&r, &s, vec![item]).await;
    let duplicate = poll(&r, &s, 1000).await.receipts.pop().unwrap();
    assert_eq!(duplicate.outcome(), AdmissionOutcome::Duplicate);
    for progress in [reply.progress.unwrap(), *duplicate.original.unwrap()] {
        let wire = progress.encode_to_vec();
        let raw = Progress::decode(&wire[..]).unwrap().result.unwrap();
        assert_eq!(raw, bytes);
        assert_eq!(
            TypedProgress::decode(&wire[..]).unwrap().result.unwrap(),
            original
        );
    }
    assert_eq!(confirm(&r, &original).await, ConfirmOutcome::Confirmed);
    let A::QueryOperationProgress(reply) = call(&s, request).await else {
        panic!()
    };
    assert!(reply.progress.unwrap().result.is_none());
    r.shutdown().await;
}
