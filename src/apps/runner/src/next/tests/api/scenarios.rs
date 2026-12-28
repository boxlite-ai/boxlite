//! Each client owns a real connection. Restarts reuse the journal and VM evidence.
use super::*;
use cp_contracts::redis::{HashRecord, native::RunnerSnapshot};
use std::sync::atomic::Ordering::SeqCst;

mod failover;
mod journal;
mod reports;
mod revocation;

pub(super) use revocation::revocation;

struct Host {
    runner: Runner,
    peer: Arc<Peer>,
    dispatch: cp_rpc::Server,
    reports: cp_rpc::Server,
}

impl Host {
    async fn register(settings: Settings, peer: &Arc<Peer>) -> Self {
        Self::register_with(settings, peer, async {
            Ok(Arc::new(Runtime(peer.clone())) as Arc<dyn InstanceRuntime>)
        })
        .await
    }

    async fn register_with(
        settings: Settings,
        peer: &Arc<Peer>,
        runtime: impl Future<Output = io::Result<Arc<dyn InstanceRuntime>>>,
    ) -> Self {
        let reports = serve_api(peer.clone()).await;
        let client = DispatchClient::new(reports.addr(), Default::default()).unwrap();
        let runner = Runner::register(
            settings,
            runtime,
            Arc::new(client),
            peer.clone(),
            peer.clone(),
        )
        .await
        .unwrap();
        let dispatch = runner.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        Self {
            runner,
            peer: peer.clone(),
            dispatch,
            reports,
        }
    }

    async fn start(dir: &TempDir, peer: &Arc<Peer>) -> Self {
        let mut settings = cfg(dir);
        // Manual reports can select the exact request that loses its reply.
        settings.report_interval = Duration::from_secs(300);
        let host = Self::register(settings, peer).await;
        host.runner.recover().await.unwrap();
        host
    }

    fn connect(&self) -> ApiMock {
        ApiMock {
            client: DispatchClient::new(self.dispatch.addr(), Default::default()).unwrap(),
            registration: self
                .peer
                .registrations
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .clone(),
            peer: self.peer.clone(),
        }
    }

    async fn heartbeat(&self, seq: u64) -> RunnerSnapshot {
        self.runner.0.refresh_load().await;
        self.runner.0.publish(seq, false).await.unwrap();
        RunnerSnapshot::read(&contract::snapshot(&self.peer)).unwrap()
    }

    async fn shutdown(self) {
        self.dispatch.shutdown().await.unwrap();
        assert!(self.runner.shutdown().await);
        self.reports.shutdown().await.unwrap();
    }
}

impl ApiMock {
    async fn receipt(&self) -> AdmissionReceipt {
        // An earlier unconfirmed result can arrive before the next receipt.
        // These clients fetch result bodies separately by operation or by page.
        timeout(Duration::from_secs(3), async {
            loop {
                let page = self.poll(None).await;
                assert!(page.receipts.len() <= 1, "{page:?}");
                if let Some(receipt) = page.receipts.into_iter().next() {
                    return receipt;
                }
            }
        })
        .await
        .expect("missing admission receipt")
    }

    async fn submit_one(&self, op: &OperationSubmission) -> AdmissionReceipt {
        self.queue(op.clone()).await;
        let receipt = self.receipt().await;
        assert_eq!(receipt.org_id, op.org_id);
        assert_eq!(receipt.operation_id, op.operation_id);
        assert_eq!(receipt.attempt_no, op.attempt_no);
        receipt
    }

    async fn progress(&self, op: &OperationSubmission) -> QueryOperationProgressResponse {
        let A::QueryOperationProgress(reply) = self
            .rpc(Q::QueryOperationProgress(QueryOperationProgressRequest {
                org_id: op.org_id.clone(),
                operation_id: op.operation_id.clone(),
                attempt_no: op.attempt_no,
                runner_process_id: self.process(),
            }))
            .await
        else {
            panic!("missing progress")
        };
        reply
    }

    async fn close_attempt(&self, op: &OperationSubmission) -> CloseOutcome {
        let A::CloseAttempt(reply) = self
            .rpc(Q::CloseAttempt(CloseAttemptRequest {
                org_id: op.org_id.clone(),
                operation_id: op.operation_id.clone(),
                attempt_no: op.attempt_no,
                runner_process_id: self.process(),
                box_version: op.box_version,
                control: None,
            }))
            .await
        else {
            panic!("missing close response")
        };
        reply.outcome()
    }

    async fn unconfirmed(&self) -> Vec<ExecutionResult> {
        let A::ListUnconfirmedResults(page) = self
            .rpc(Q::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
                runner_process_id: self.process(),
                limit: 100,
                ..Default::default()
            }))
            .await
        else {
            panic!("missing result page")
        };
        assert!(page.next_cursor.is_empty());
        page.into_typed().unwrap().results
    }

    pub(super) async fn confirm_result(&self, result: &ExecutionResult) {
        let A::ConfirmResult(reply) = self
            .rpc(Q::ConfirmResult(ConfirmResultRequest {
                runner_process_id: self.process(),
                org_id: result.org_id.clone(),
                operation_id: result.operation_id.clone(),
                result_version: result.result_version,
                attempt_no: result.attempt_no,
            }))
            .await
        else {
            panic!("missing confirmation")
        };
        assert_eq!(reply.outcome(), ConfirmOutcome::Confirmed);
    }

    pub(super) async fn ack(&self, seq: u64) {
        self.poll(Some(CapacityPosition {
            ledger_epoch: REGISTERED_LEDGER,
            stream_epoch: self.registration.stream_epoch,
            acked_seq: seq,
        }))
        .await;
    }

    async fn finished(&self, op: &OperationSubmission) -> ExecutionResult {
        let reply = self.progress(op).await;
        assert_eq!(reply.state(), OperationProgressState::Finished);
        reply.progress.unwrap().decode_result().unwrap().unwrap()
    }
}

#[tokio::test]
async fn concurrent_submit_from_two_apis() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let r = &host.runner;
    let (a, b) = (host.connect(), host.connect());
    let op = create("shared");
    let owner = r.0.scheduler.owner(&op.box_id);
    let guard = owner.claim().unwrap();
    peer.block.store(true, SeqCst);
    tokio::join!(a.queue(op.clone()), b.queue(op.clone()));
    // Neither client can receive Accepted while the Box is busy.
    // Keep the outstanding poll alive: canceling it can race receipt delivery.
    let mut left = std::pin::pin!(a.receipt());
    let mut right = std::pin::pin!(b.receipt());
    let (winner, retry, duplicate) = tokio::select! {
        d = &mut left => (right, &a, d),
        d = &mut right => (left, &b, d),
    };
    assert_eq!(duplicate.outcome(), AdmissionOutcome::Duplicate);
    assert!(duplicate.original.is_none());
    assert_eq!(
        retry.progress(&op).await.state(),
        OperationProgressState::NotFound
    );
    let mut changed = op.clone();
    changed.reserved.as_mut().unwrap().mem_mib += 1;
    assert_eq!(
        retry.submit_one(&changed).await.reason(),
        Reject::InputConflict
    );
    drop(guard);
    let accepted = winner.await;
    assert_eq!(accepted.outcome(), AdmissionOutcome::Accepted);
    let duplicate = retry.submit_one(&op).await;
    assert_eq!(duplicate.outcome(), AdmissionOutcome::Duplicate);
    let original = duplicate.original.unwrap();
    assert_eq!(original.receipt.as_ref(), Some(&accepted));
    assert!(original.result.is_none());
    peer.block.store(false, SeqCst);
    peer.release.notify_one();
    wait_for(|| r.progress().pending_results == 1).await;
    let result = retry.unconfirmed().await.pop().unwrap();
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    assert!(peer.store_result(&result));
    for confirmed in [false, true] {
        if confirmed {
            retry.confirm_result(&result).await;
        }
        let duplicate = retry.submit_one(&op).await;
        assert_eq!(duplicate.outcome(), AdmissionOutcome::Duplicate);
        let progress = retry.progress(&op).await;
        assert_eq!(progress.state(), OperationProgressState::Finished);
        assert_eq!(duplicate.original.as_deref(), progress.progress.as_ref());
        assert_eq!(
            duplicate
                .original
                .unwrap()
                .decode_result()
                .unwrap()
                .as_ref(),
            (!confirmed).then_some(&result)
        );
        assert_eq!(
            retry.submit_one(&changed).await.reason(),
            Reject::InputConflict
        );
    }
    assert_eq!((peer.starts.load(SeqCst), r.progress().event_seq), (1, 1));
    assert_eq!(Some(r.progress().allocated), op.reserved);
    let mut other = create("other");
    other.operation_id = op.operation_id;
    other.org_id = "other-org".into();
    assert_eq!(
        retry.submit_one(&other).await.outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| r.progress().pending_results == 1).await;
    let second = retry.unconfirmed().await.pop().unwrap();
    assert_eq!(second.org_id, other.org_id);
    assert_ne!(second.instance_id, result.instance_id);
    assert!(peer.store_result(&second));
    assert_eq!(peer.commit.lock().unwrap().len(), 2);
    assert_eq!((peer.starts.load(SeqCst), r.progress().event_seq), (2, 2));
    balanced(r);
    host.shutdown().await;
}

#[tokio::test]
async fn close_attempt_races_create_admission() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = Host::start(&dir, &peer).await;
    let (a, b) = (host.connect(), host.connect());
    let op = create("waiting");
    let owner = host.runner.0.scheduler.owner(&op.box_id);
    let guard = owner.claim().unwrap();
    a.queue(op.clone()).await;
    wait_for(|| !host.runner.0.scheduler.idle()).await;
    assert_eq!(
        b.progress(&op).await.state(),
        OperationProgressState::NotFound
    );
    assert_eq!(b.close_attempt(&op).await, CloseOutcome::Closed);
    assert_eq!(a.receipt().await.reason(), Reject::Closed);
    drop(guard);
    let never_sent = create("late");
    assert_eq!(b.close_attempt(&never_sent).await, CloseOutcome::Closed);
    host.shutdown().await;

    let host = Host::start(&dir, &peer).await;
    let (a, b) = (host.connect(), host.connect());
    for closed in [&op, &never_sent] {
        assert_eq!(b.close_attempt(closed).await, CloseOutcome::AlreadyClosed);
        assert_eq!(a.submit_one(closed).await.reason(), Reject::Closed);
        assert_eq!(
            b.progress(closed).await.state(),
            OperationProgressState::Closed
        );
    }
    assert_eq!(
        (peer.starts.load(SeqCst), host.runner.progress().event_seq),
        (0, 0)
    );
    peer.block.store(true, SeqCst);
    let next = OperationSubmission {
        attempt_no: 2,
        hold_id: "new-hold".into(),
        dispatch_token: "new-token".into(),
        ..op.clone()
    };
    assert_eq!(
        a.submit_one(&next).await.outcome(),
        AdmissionOutcome::Accepted
    );
    assert_eq!(b.close_attempt(&next).await, CloseOutcome::Accepted);
    assert_eq!(b.submit_one(&op).await.reason(), Reject::Closed);
    peer.release.notify_one();
    wait_for(|| host.runner.progress().pending_results == 1).await;
    assert_eq!(b.close_attempt(&next).await, CloseOutcome::Accepted);
    let result = b.unconfirmed().await.pop().unwrap();
    assert_eq!(result.attempt_no, 2);
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    let events = host.runner.0.attach(true, 0).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].hold_id, next.hold_id);
    assert_eq!(peer.starts.load(SeqCst), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn api_takeover_before_create_result() {
    for delay_ms in [9_999, 10_001] {
        let dir = TempDir::new().unwrap();
        let peer = Arc::new(Peer::default());
        let host = Host::start(&dir, &peer).await;
        let r = &host.runner;
        let (a, b) = (host.connect(), host.connect());
        let op = create("takeover");
        let owner = r.0.scheduler.owner(&op.box_id);
        let guard = owner.claim().unwrap();
        peer.block.store(true, SeqCst);
        a.queue(op.clone()).await;
        wait_for(|| !r.0.scheduler.idle()).await;
        with_frozen_time(async {
            // The API's receipt timeout is independent of the absolute operation deadline.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            tokio::time::advance(Duration::from_millis(delay_ms)).await;
            assert_eq!(
                b.progress(&op).await.state(),
                OperationProgressState::NotFound
            );
            let sample = host.heartbeat(10).await;
            assert!(sample.accepting_create);
            if tokio::time::Instant::now() < deadline {
                drop(guard);
                let receipt = tokio::time::timeout_at(deadline, a.receipt())
                    .await
                    .unwrap();
                assert_eq!(receipt.outcome(), AdmissionOutcome::Accepted);
                drop(a);
            } else {
                assert!(
                    tokio::time::timeout_at(deadline, a.receipt())
                        .await
                        .is_err()
                );
                drop(a);
                drop(guard);
            }
            wait_for(|| peer.starts.load(SeqCst) == 1).await;
            assert_eq!(
                b.progress(&op).await.state(),
                OperationProgressState::Accepted
            );
            assert!(b.unconfirmed().await.is_empty());
            assert!(!r.0.report().await.unwrap());
            let early = peer.reports.lock().unwrap().last().unwrap().events[0].clone();
            assert_eq!(early.kind(), CapacityEventKind::Occupy);
            assert_eq!(early.operation_id, op.operation_id);
            assert_eq!(r.progress().acked_seq, 0);
            assert_eq!(Some(r.progress().allocated), op.reserved);
            peer.release.notify_one();
            wait_for(|| r.progress().pending_results == 1).await;
        })
        .await;
        let result = b.unconfirmed().await.pop().unwrap();
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        assert_eq!(b.finished(&op).await, result);
        assert_eq!((peer.starts.load(SeqCst), r.progress().event_seq), (1, 1));
        assert_eq!(inventory(r).await[0].state(), InstanceState::Started);
        host.shutdown().await;
    }
}

#[tokio::test]
async fn api_takeover_after_capacity_ack() {
    for (event_ack, result_ack) in [(true, false), (false, true), (false, false), (true, true)] {
        let dir = TempDir::new().unwrap();
        let peer = Arc::new(Peer::default());
        let host = Host::start(&dir, &peer).await;
        let r = &host.runner;
        let a = host.connect();
        let op = create("persist");
        a.queue(op.clone()).await;
        wait_for(|| r.progress().pending_results == 1).await;
        let result = a.unconfirmed().await.pop().unwrap();
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        if event_ack {
            assert!(!r.0.report().await.unwrap());
            let event = peer.reports.lock().unwrap()[0].events[0].clone();
            assert_eq!(event.operation_id, result.operation_id);
            a.ack(event.event_seq).await;
        }
        if result_ack {
            assert!(peer.store_result(&result));
            a.confirm_result(&result).await;
        }
        drop(a);
        let b = host.connect();
        assert_eq!(peer.commit.lock().unwrap().len(), usize::from(result_ack));
        assert_eq!((peer.starts.load(SeqCst), r.progress().event_seq), (1, 1));
        assert_eq!(inventory(r).await[0].state(), InstanceState::Started);
        assert_eq!(Some(r.progress().allocated), op.reserved);
        assert_eq!(r.progress().acked_seq, u64::from(event_ack));
        assert_eq!(r.progress().pending_results, u64::from(!result_ack));
        let pending = b.unconfirmed().await;
        if result_ack {
            assert!(pending.is_empty());
        } else {
            assert_eq!(pending, std::slice::from_ref(&result));
            assert!(peer.store_result(&pending[0]));
        }
        let events = r.0.attach(true, 0).await.unwrap();
        assert_eq!(events.len(), usize::from(!event_ack));
        if !event_ack {
            assert_eq!(events[0].operation_id, result.operation_id);
            b.ack(events[0].event_seq).await;
        }
        // The confirmation itself can succeed while its reply is lost.
        b.confirm_result(&result).await;
        host.connect().confirm_result(&result).await;
        assert!(b.unconfirmed().await.is_empty());
        assert_eq!(r.progress().acked_seq, 1);
        assert_eq!(peer.starts.load(SeqCst), 1);
        assert_eq!(peer.commit.lock().unwrap().len(), 1);
        host.shutdown().await;
    }
}
