use super::*;

#[tokio::test]
async fn independent_creates_share_a_write_and_replay_only_their_own_history() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let done = create("done");
    let conflict = create("original");
    run(&r, done.clone()).await;
    run(&r, conflict.clone()).await;
    let closed = create("closed");
    assert_eq!(close(&r, &closed).await, CloseOutcome::Closed);
    wait_for(|| r.0.scheduler.owner(&done.box_id).claim().is_some()).await;
    let changed = OperationSubmission {
        box_id: "changed".into(),
        ..conflict
    };
    let mut other = create("new");
    other.operation_id = done.operation_id.clone();
    other.org_id = "second".into();
    let invalid = OperationSubmission {
        deadline_ms: 1,
        ..create("expired")
    };
    let s = r.session();
    r.0.db.start_timing();
    submit(&r, &s, vec![done, changed, closed, invalid, other.clone()]).await;
    let mut replies = Vec::new();
    while replies.len() < 5 {
        let poll = poll(&r, &s, 1000).await;
        assert!(!poll.receipts.is_empty() || !poll.results.is_empty());
        replies.extend(poll.receipts);
    }
    assert_eq!(replies.len(), 5);
    assert_eq!(
        replies
            .iter()
            .filter(|v| v.outcome() == AdmissionOutcome::Duplicate && v.original.is_some())
            .count(),
        1
    );
    for reason in [Reject::Closed, Reject::InputConflict, Reject::Expired] {
        assert_eq!(replies.iter().filter(|v| v.reason() == reason).count(), 1);
    }
    assert!(
        replies
            .iter()
            .any(|v| v.outcome() == AdmissionOutcome::Accepted && v.org_id == other.org_id)
    );
    wait_for(|| r.progress().inflight == 0).await;
    assert_eq!(peer.starts.load(Ordering::SeqCst), 3);
    assert_eq!(r.progress().event_seq, 3);
    let report = r.0.db.timing_report();
    assert_eq!(report["create"]["execute_us"]["n"], 1);
    assert!(report.get("accept").is_none());
    assert!(report.get("lookup").is_none());
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn failed_create_group_exposes_no_receipt_of_success_and_can_be_retried() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let db = rusqlite::Connection::open(&r.0.cfg.journal).unwrap();
    db.execute_batch(
        "CREATE TRIGGER deny_group BEFORE UPDATE OF event_seq ON host_meta
         WHEN NEW.event_seq >= 2 BEGIN SELECT RAISE(ABORT,'test flush failure'); END;",
    )
    .unwrap();
    let s = r.session();
    let items = vec![create("first"), create("second")];
    submit(&r, &s, items.clone()).await;
    let response = poll(&r, &s, 1000).await;
    assert_eq!(response.receipts.len(), 2);
    assert!(
        response
            .receipts
            .iter()
            .all(|v| v.reason() == Reject::NotAdmitting)
    );
    assert!(response.results.is_empty());
    assert_eq!(r.progress().inflight, 0);
    assert_eq!(r.progress().event_seq, 0);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 0);
    balanced(&r);
    db.execute_batch("DROP TRIGGER deny_group").unwrap();
    for item in &items {
        assert_eq!(status(&r, item).await, OperationProgressState::NotFound);
        assert!(r.0.scheduler.owner(&item.box_id).claim().is_some());
    }
    wait_for(|| r.0.accepting()).await;
    submit(&r, &s, items).await;
    wait_for(|| peer.starts.load(Ordering::SeqCst) == 2 && r.progress().inflight == 0).await;
    assert_eq!(r.progress().event_seq, 2);
    assert_eq!(r.progress().pending_results, 2);
    balanced(&r);
    assert!(r.shutdown().await);
}
