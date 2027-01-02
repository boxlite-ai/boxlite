use super::*;

fn request(r: &Runner, result: &ExecutionResult) -> ConfirmResultRequest {
    ConfirmResultRequest {
        runner_process_id: r.process_id().into(),
        org_id: result.org_id.clone(),
        operation_id: result.operation_id.clone(),
        attempt_no: result.attempt_no,
        result_version: result.result_version,
    }
}

async fn batch(r: &Runner, items: Vec<ConfirmResultRequest>) -> A {
    let message = RunnerRequest {
        msg: Some(Q::ConfirmResults(ConfirmResultsRequest { items })),
    };
    let decoded = <RunnerRequest as Message>::decode(message.encode_to_vec().as_slice()).unwrap();
    r.session().call(decoded).await.msg.unwrap()
}

#[tokio::test]
async fn independent_outcomes_survive_duplicate_delivery_and_restart() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let one = run(&r, create("one")).await;
    let two = run(&r, create("two")).await;
    let ok = request(&r, &one);
    let pending = request(&r, &two);
    let items = vec![
        ok.clone(),
        ConfirmResultRequest {
            org_id: "other".into(),
            ..pending.clone()
        },
        ConfirmResultRequest {
            result_version: pending.result_version + 1,
            ..pending.clone()
        },
        ConfirmResultRequest {
            attempt_no: pending.attempt_no + 1,
            ..pending
        },
        ok.clone(),
    ];
    assert_eq!(r.progress().pending_results, 2);
    let expected = vec![
        ConfirmOutcome::Confirmed as i32,
        ConfirmOutcome::NotFound as i32,
        ConfirmOutcome::VersionMismatch as i32,
        ConfirmOutcome::VersionMismatch as i32,
        ConfirmOutcome::Confirmed as i32,
    ];
    for _ in 0..2 {
        let A::ConfirmResults(reply) = batch(&r, items.clone()).await else {
            panic!()
        };
        assert_eq!(reply.outcomes, expected);
        assert_eq!(reply.runner_process_id, r.process_id());
        assert_eq!(r.progress().pending_results, 1);
    }
    assert_eq!(replay(&r, String::new()).await.results, vec![two.clone()]);
    assert!(r.shutdown().await);
    let resumed = open(cfg(&dir), &peer).await;
    assert_eq!(resumed.progress().pending_results, 1);
    assert!(matches!(batch(&resumed, vec![ok]).await, A::Error(_)));
    assert_eq!(confirm(&resumed, &two).await, ConfirmOutcome::Confirmed);
    assert_eq!(resumed.progress().pending_results, 0);
    assert!(resumed.shutdown().await);
}

#[tokio::test]
async fn invalid_batches_reject_before_pruning_any_result() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let result = run(&r, create("one")).await;
    let good = request(&r, &result);
    let huge = ConfirmResultRequest {
        operation_id: "x".repeat(255),
        ..good.clone()
    };
    for items in [
        vec![],
        vec![
            good.clone(),
            ConfirmResultRequest {
                runner_process_id: "stale".into(),
                ..good.clone()
            },
        ],
        vec![
            good.clone(),
            ConfirmResultRequest {
                attempt_no: 0,
                ..good.clone()
            },
        ],
        vec![good.clone(); MAX_CONFIRM_ITEMS + 1],
        vec![huge; MAX_CONFIRM_ITEMS],
    ] {
        assert!(matches!(batch(&r, items).await, A::Error(_)));
        assert_eq!(r.progress().pending_results, 1);
    }
    let A::ConfirmResults(reply) = batch(&r, vec![good; MAX_CONFIRM_ITEMS]).await else {
        panic!()
    };
    assert_eq!(
        reply.outcomes,
        vec![ConfirmOutcome::Confirmed as i32; MAX_CONFIRM_ITEMS]
    );
    assert_eq!(r.progress().pending_results, 0);
    assert!(r.shutdown().await);
}

#[tokio::test]
async fn later_create_sees_freed_result_budget_in_the_same_transaction() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    settings.results.items = 2;
    let r = open(settings, &peer).await;
    let one = run(&r, create("one")).await;
    let two = run(&r, create("two")).await;
    assert!(!r.0.accepting());

    // Hold one unrelated transaction so confirmation and the next Create
    // are already queued together when the writer takes the next batch.
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (unblock, gate) = std::sync::mpsc::channel();
    let blocker =
        r.0.db
            .try_batch(store::KindOfJob::Other, move |_| {
                entered.send(()).unwrap();
                gate.recv().unwrap();
                Ok(())
            })
            .unwrap();
    waiting.await.unwrap();
    let mut confirmation = std::pin::pin!(batch(&r, vec![request(&r, &one), request(&r, &two)]));
    assert!(futures::poll!(&mut confirmation).is_pending());
    let s = r.session();
    submit(&r, &s, vec![create("third")]).await;
    unblock.send(()).unwrap();
    blocker.await.unwrap();
    let A::ConfirmResults(confirmed) = confirmation.await else {
        panic!()
    };
    assert_eq!(confirmed.outcomes, [ConfirmOutcome::Confirmed as i32; 2]);
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| r.progress().inflight == 0).await;
    assert_eq!(r.progress().pending_results, 1);
    balanced(&r);
    assert!(r.shutdown().await);
}
