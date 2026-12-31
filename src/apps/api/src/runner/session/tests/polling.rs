use super::*;
use std::{io, ops::Range, time::Duration};
use tokio::{task::JoinHandle, time::timeout};

type Response = oneshot::Sender<io::Result<RunnerResponse>>;

struct Session {
    journal: Arc<Journal>,
    tx: mpsc::Sender<Submission>,
    requests: mpsc::Receiver<(Request, Response)>,
    waiters: Vec<oneshot::Receiver<ResultOf<Delivery>>>,
    actor: JoinHandle<()>,
    server: Server,
}

impl Session {
    async fn new(count: usize) -> Self {
        let cfg = Config {
            frame_bytes: 4096,
            ..Default::default()
        };
        let (requests, received) = mpsc::channel(1);
        let server = Server::dispatch(([127, 0, 0, 1], 0).into(), cfg.clone(), move || {
            let requests = requests.clone();
            move |request: RunnerRequest| {
                let requests = requests.clone();
                async move {
                    let (reply, response) = oneshot::channel();
                    requests.send((request.msg.unwrap(), reply)).await.unwrap();
                    response.await.unwrap()
                }
            }
        })
        .await
        .unwrap();
        let host = Host {
            id: "r".into(),
            process: "p".into(),
            addr: server.addr(),
            position: CapacityPosition {
                ledger_epoch: 1,
                ..Default::default()
            },
            control: Default::default(),
        };
        let client = DispatchClient::new(host.addr, cfg.clone()).unwrap();
        let runner = RunnerSession::new(host, Arc::new(client), &Journals::default());
        let (tx, rx) = mpsc::channel(128);
        let mut waiters = Vec::new();
        // Fill before spawning so the first receive has a deterministic batch.
        for id in 0..count {
            waiters.push(enqueue(&tx, id, 0));
        }
        Self {
            journal: runner.journal.clone(),
            tx,
            requests: received,
            waiters,
            actor: tokio::spawn(runner.run(rx, cfg)),
            server,
        }
    }

    async fn next(&mut self) -> (Request, Response) {
        timeout(Duration::from_secs(3), self.requests.recv())
            .await
            .expect("session did not send the next RPC")
            .expect("session closed before the next RPC")
    }

    async fn accept(&mut self, ids: Range<usize>) {
        let (request, reply) = self.next().await;
        let Request::Submit(request) = request else {
            panic!("expected Submit, got {request:?}");
        };
        assert_eq!(
            request
                .items
                .iter()
                .map(|i| i.operation_id.clone())
                .collect::<Vec<_>>(),
            ids.clone().map(|i| i.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(request.position.unwrap().acked_seq, ids.end as u64);
        assert_eq!(request.control.unwrap().control_version, ids.end as u64);
        respond(
            reply,
            Reply::Submit(SubmitResponse {
                runner_process_id: request.target_runner_process_id,
                outcomes: vec![SubmitOutcome::Queued as i32; ids.len()],
            }),
        );
    }

    async fn poll(&mut self, wait_ms: u32) -> Response {
        let (request, reply) = self.next().await;
        let Request::PollRunner(request) = request else {
            panic!("expected PollRunner, got {request:?}");
        };
        assert_eq!(
            request.wait_ms, wait_ms,
            "wait must follow this round's fetch"
        );
        reply
    }

    async fn finish(self) {
        drop(self.tx);
        timeout(Duration::from_secs(3), self.actor)
            .await
            .expect("session did not stop")
            .unwrap();
        assert!(self.requests.is_empty(), "unexpected extra RPC");
        self.server.shutdown().await.unwrap();
    }
}

fn enqueue(
    tx: &mpsc::Sender<Submission>,
    id: usize,
    input_size: usize,
) -> oneshot::Receiver<ResultOf<Delivery>> {
    let (reply, waiter) = oneshot::channel();
    tx.try_send(Submission {
        item: OperationSubmission {
            org_id: "org".into(),
            operation_id: id.to_string(),
            attempt_no: 1,
            input_fingerprint: "x".repeat(input_size),
            ..Default::default()
        },
        reply,
        position: CapacityPosition {
            acked_seq: id as u64 + 1,
            ..Default::default()
        },
        control: ControlState {
            control_version: id as u64 + 1,
            ..Default::default()
        },
    })
    .unwrap();
    waiter
}

fn respond(reply: Response, msg: Reply) {
    reply.send(Ok(RunnerResponse { msg: Some(msg) })).unwrap();
}

fn rejected(ids: Range<usize>) -> Reply {
    Reply::PollRunner(PollRunnerResponse {
        receipts: ids
            .map(|id| AdmissionReceipt {
                org_id: "org".into(),
                operation_id: id.to_string(),
                attempt_no: 1,
                outcome: AdmissionOutcome::Rejected as i32,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    })
}

#[tokio::test]
async fn poll_wait_tracks_each_fetch_across_batch_boundaries() {
    for count in [1, 31, 32, 33, 65] {
        let mut session = Session::new(count).await;
        for start in (0..count).step_by(32) {
            session.accept(start..(start + 32).min(count)).await;
            let reply = session.poll(0).await;
            respond(reply, rejected(0..0));
        }
        // Empty responses do not prevent the next nonempty fetch from using zero.
        let reply = session.poll(25).await;
        respond(reply, rejected(0..count - 1));
        // Receiving receipts also does not make an empty fetch use zero.
        let reply = session.poll(25).await;
        respond(reply, rejected(count - 1..count));
        for waiter in session.waiters.drain(..) {
            let delivery = timeout(Duration::from_secs(3), waiter)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                delivery.progress.receipt.unwrap().outcome(),
                AdmissionOutcome::Rejected
            );
        }
        session.finish().await;
    }
}

#[tokio::test]
async fn fetched_but_rejected_jobs_still_disable_poll_wait() {
    let mut session = Session::new(1).await;
    session.accept(0..1).await;
    let reply = session.poll(0).await;
    let duplicate = enqueue(&session.tx, 0, 0);
    let oversized = enqueue(&session.tx, 1, 5000);
    respond(reply, rejected(0..0));
    // Both jobs are rejected locally: there must be no Submit RPC this round.
    let reply = session.poll(0).await;
    assert!(duplicate.await.unwrap().is_err());
    assert!(oversized.await.unwrap().is_err());
    respond(reply, rejected(0..0));
    let reply = session.poll(25).await;
    respond(reply, rejected(0..1));
    assert!(session.waiters.pop().unwrap().await.unwrap().is_ok());
    session.finish().await;
}

#[tokio::test]
async fn cancelled_pending_reply_stops_polling() {
    let mut session = Session::new(1).await;
    session.accept(0..1).await;
    let reply = session.poll(0).await;
    session.waiters.clear();
    respond(reply, rejected(0..0));
    session.finish().await;
}

#[tokio::test]
async fn empty_closed_queue_sends_no_rpc() {
    Session::new(0).await.finish().await;
}

#[tokio::test]
async fn failed_rpc_drops_pending_and_unfetched_replies() {
    for fail_poll in [false, true] {
        let mut session = Session::new(33).await;
        let reply = if fail_poll {
            session.accept(0..32).await;
            session.poll(0).await
        } else {
            let (request, reply) = session.next().await;
            assert!(matches!(request, Request::Submit(_)));
            reply
        };
        reply
            .send(Err(io::ErrorKind::ConnectionReset.into()))
            .unwrap();
        for waiter in session.waiters.drain(..) {
            assert!(
                timeout(Duration::from_secs(3), waiter)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        session.finish().await;
    }
}

#[tokio::test]
async fn polling_advertises_new_progress_without_a_new_submission() {
    let mut session = Session::new(1).await;
    session.accept(0..1).await;
    let reply = session.poll(0).await;
    session.journal.advance(7);
    session.journal.advance(3);
    respond(reply, rejected(0..0));
    let (Request::PollRunner(req), reply) = session.next().await else {
        panic!("expected another poll")
    };
    assert_eq!(req.position.unwrap().acked_seq, 7);
    respond(reply, rejected(0..1));
    session.waiters.pop().unwrap().await.unwrap().unwrap();
    session.finish().await;
}
