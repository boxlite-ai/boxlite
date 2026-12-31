use super::*;
use crate::recorder;
#[path = "../../../../../crates/common/tests/support/dispatch.rs"]
mod capture;

#[tokio::test]
async fn first_matches_are_independent_of_batch_order_and_redelivery() {
    use cp_common::telemetry::Service;
    use cp_contracts::dispatch::ExecutionResult;
    let (t, capture) = capture::Capture::start(Service::Api).await;
    let cfg = Config::default();
    let listener = Server::dispatch(([127, 0, 0, 1], 0).into(), cfg.clone(), || {
        |request: RunnerRequest| async move {
            let Some(Request::Submit(batch)) = request.msg else {
                panic!()
            };
            Ok(RunnerResponse {
                msg: Some(Reply::Submit(SubmitResponse {
                    runner_process_id: batch.target_runner_process_id,
                    outcomes: vec![SubmitOutcome::Queued as i32; batch.items.len()],
                })),
            })
        }
    })
    .await
    .unwrap();
    let host = Host {
        id: "runner".into(),
        process: "process".into(),
        addr: listener.addr(),
        position: Default::default(),
        control: Default::default(),
    };
    let client = DispatchClient::new(host.addr, cfg.clone()).unwrap();
    let mut session =
        RunnerSession::new(host, Arc::new(client)).with_metrics(Some(Reports::new(&t)));
    let key = |attempt| ("private-org".to_owned(), "private-op".to_owned(), attempt);
    let mut jobs = Vec::new();
    let mut receivers = Vec::new();
    for n in 1..=4 {
        let (reply, rx) = oneshot::channel();
        receivers.push(rx);
        let (org_id, operation_id, attempt_no) = key(n);
        jobs.push(Submission {
            item: OperationSubmission {
                org_id,
                operation_id,
                attempt_no,
                kind: if n == 4 {
                    OperationKind::Stop
                } else {
                    OperationKind::Create
                } as i32,
                ..Default::default()
            },
            reply,
            position: Default::default(),
            control: Default::default(),
        });
    }
    session.submit(&mut jobs, &cfg).await.unwrap();
    let first = session.pending[&key(1)].state.sent_at.unwrap();
    assert_eq!(session.pending[&key(2)].state.sent_at, Some(first));
    session.mark_sent(&[key(1)], Instant::now());
    assert_eq!(session.pending[&key(1)].state.sent_at, Some(first));
    let result = |n| ExecutionResult {
        org_id: key(n).0,
        operation_id: key(n).1,
        attempt_no: n,
        ..Default::default()
    };
    let receipt = |n| AdmissionReceipt {
        org_id: key(n).0,
        operation_id: key(n).1,
        attempt_no: n,
        outcome: AdmissionOutcome::Accepted as i32,
        ..Default::default()
    };
    let duplicate = |outer, inner| AdmissionReceipt {
        outcome: AdmissionOutcome::Duplicate as i32,
        original: Some(Box::new(OperationProgress {
            receipt: Some(receipt(inner)),
            result: Some(result(inner).encode_to_vec()),
        })),
        ..receipt(outer)
    };
    session.deliver(PollRunnerResponse {
        results: vec![result(1), result(99)],
        ..Default::default()
    });
    let at = session.pending[&key(1)].state.first_result_at.unwrap();
    session.deliver(PollRunnerResponse {
        receipts: vec![
            duplicate(2, 2),
            receipt(4),
            duplicate(3, 99),
            receipt(1),
            receipt(1),
        ],
        results: vec![result(4), result(1)],
        ..Default::default()
    });
    let mut replies = Vec::new();
    for mut rx in receivers {
        replies.push(rx.try_recv().unwrap().unwrap());
    }
    assert_eq!(replies[0].first_result_at, Some(at));
    assert!(replies[1].first_result_at.is_some());
    assert!(replies[2].first_result_at.is_none());
    session.deliver(PollRunnerResponse {
        results: vec![result(1)],
        ..Default::default()
    });
    let points = capture.finish().await;
    for (report, count) in [("receipt", 3), ("result", 2)] {
        assert_eq!(
            points.count("create.submit.wait_duration", &[("report", report)]),
            count
        );
        for (operation, outcome, n) in [
            ("create", "matched", count),
            ("create", "repeated", 1),
            ("other", "matched", 1),
        ] {
            assert_eq!(
                points.count(
                    "cp.report.match",
                    &[
                        ("operation", operation),
                        ("report", report),
                        ("outcome", outcome)
                    ]
                ),
                n
            );
        }
    }
    assert_eq!(
        points.count(
            "cp.report.match",
            &[
                ("operation", "unknown"),
                ("report", "result"),
                ("outcome", "unmatched")
            ]
        ),
        3
    );
    drop(session);
    listener.shutdown().await.unwrap();
}
