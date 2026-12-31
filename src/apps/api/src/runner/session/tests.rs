use super::*;
use cp_contracts::dispatch::{AdmissionReceipt, RunnerResponse, SubmitResponse};
use cp_rpc::{Config, Server};

mod polling;

async fn submit_batch(ids: &[&str], frame_bytes: usize) -> Vec<bool> {
    let cfg = Config {
        frame_bytes,
        ..Default::default()
    };
    let listener = Server::dispatch(([127, 0, 0, 1], 0).into(), cfg.clone(), || {
        let inbox = tokio::sync::watch::Sender::new(Vec::new());
        move |request: RunnerRequest| {
            let inbox = inbox.clone();
            async move {
                let reply = match request.msg.unwrap() {
                    Request::Submit(r) => Reply::Submit(SubmitResponse {
                        runner_process_id: r.target_runner_process_id,
                        outcomes: r
                            .items
                            .into_iter()
                            .map(|i| {
                                if i.operation_id.is_empty() {
                                    return SubmitOutcome::Malformed as i32;
                                }
                                inbox.send_modify(|q| {
                                    q.push(AdmissionReceipt {
                                        org_id: i.org_id,
                                        operation_id: i.operation_id,
                                        attempt_no: i.attempt_no,
                                        outcome: AdmissionOutcome::Rejected as i32,
                                        ..Default::default()
                                    })
                                });
                                SubmitOutcome::Queued as i32
                            })
                            .collect(),
                    }),
                    Request::PollRunner(_) => Reply::PollRunner(PollRunnerResponse {
                        receipts: inbox.send_replace(Vec::new()),
                        ..Default::default()
                    }),
                    _ => unreachable!(),
                };
                Ok(RunnerResponse { msg: Some(reply) })
            }
        }
    })
    .await
    .unwrap();
    let host = Host {
        id: "r".into(),
        process: "p".into(),
        addr: listener.addr(),
        position: CapacityPosition {
            ledger_epoch: 1,
            ..Default::default()
        },
        control: Default::default(),
    };
    let client = DispatchClient::new(host.addr, cfg.clone()).unwrap();
    let session = RunnerSession::new(host, Arc::new(client), &Journals::default());
    let (tx, rx) = mpsc::channel(ids.len());
    let mut waiters = Vec::new();
    for id in ids {
        let (reply, waiter) = oneshot::channel();
        waiters.push(waiter);
        tx.send(Submission {
            item: OperationSubmission {
                org_id: "org".into(),
                operation_id: id.to_string(),
                attempt_no: 1,
                input_fingerprint: "x".repeat(if *id == "oversized" { 1200 } else { 640 }),
                ..Default::default()
            },
            reply,
            position: Default::default(),
            control: Default::default(),
        })
        .await
        .unwrap();
    }
    drop(tx);
    let actor = tokio::spawn(session.run(rx, cfg));
    let mut got = Vec::new();
    for (id, waiter) in ids.iter().zip(waiters) {
        let answer = tokio::time::timeout(std::time::Duration::from_secs(3), waiter)
            .await
            .unwrap()
            .ok()
            .and_then(Result::ok);
        got.push(
            answer
                .and_then(|a| a.progress.receipt)
                .is_some_and(|r| r.operation_id == *id),
        );
    }
    actor.await.unwrap();
    listener.shutdown().await.unwrap();
    got
}

#[tokio::test]
async fn malformed_submission_does_not_drop_queued_peers() {
    assert_eq!(
        submit_batch(&["one", "", "two"], 4096).await,
        [true, false, true]
    );
}

#[tokio::test]
async fn individually_valid_items_share_a_session_across_frames() {
    assert_eq!(submit_batch(&["one", "two"], 1024).await, [true, true]);
}

#[tokio::test]
async fn oversized_submission_does_not_break_the_session() {
    assert_eq!(
        submit_batch(&["one", "oversized", "two"], 1024).await,
        [true, false, true]
    );
}
