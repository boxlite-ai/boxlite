use super::*;
use cp_contracts::dispatch::ExecutionResult;

fn session() -> (RunnerSession, oneshot::Receiver<ResultOf<Delivery>>) {
    let host = Host {
        id: "r".into(),
        process: "p".into(),
        addr: ([127, 0, 0, 1], 9000).into(),
        position: Default::default(),
        control: Default::default(),
    };
    let client = DispatchClient::new(host.addr, Config::default()).unwrap();
    let mut session = RunnerSession::new(host, Arc::new(client));
    let (reply, waiter) = oneshot::channel();
    session.pending.insert(
        ("org".into(), "op".into(), 1),
        Pending {
            state: Default::default(),
            reply,
        },
    );
    (session, waiter)
}

fn result(attempt_no: u32) -> ExecutionResult {
    ExecutionResult {
        org_id: "org".into(),
        operation_id: "op".into(),
        attempt_no,
        ..Default::default()
    }
}

fn accepted() -> AdmissionReceipt {
    AdmissionReceipt {
        org_id: "org".into(),
        operation_id: "op".into(),
        attempt_no: 1,
        outcome: AdmissionOutcome::Accepted as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn first_match_survives_redelivery_and_late_receipt() {
    let (mut session, mut waiter) = session();
    let report = PollRunnerResponse {
        results: vec![result(1)],
        ..Default::default()
    };
    session.deliver(report.clone());
    let first = session
        .pending
        .values()
        .next()
        .unwrap()
        .state
        .first_result_at
        .unwrap();
    assert!(matches!(
        waiter.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    session.deliver(report);
    session.deliver(PollRunnerResponse {
        receipts: vec![accepted()],
        ..Default::default()
    });
    assert_eq!(
        waiter.try_recv().unwrap().unwrap().first_result_at,
        Some(first)
    );
}

#[tokio::test]
async fn duplicate_only_times_the_matching_attempt() {
    for attempt in [1, 2] {
        let (mut session, mut waiter) = session();
        let original = OperationProgress {
            receipt: Some(accepted()),
            result: Some(result(attempt).encode_to_vec()),
        };
        session.deliver(PollRunnerResponse {
            receipts: vec![AdmissionReceipt {
                outcome: AdmissionOutcome::Duplicate as i32,
                original: Some(Box::new(original)),
                ..accepted()
            }],
            ..Default::default()
        });
        assert_eq!(
            waiter
                .try_recv()
                .unwrap()
                .unwrap()
                .first_result_at
                .is_some(),
            attempt == 1
        );
    }
}
