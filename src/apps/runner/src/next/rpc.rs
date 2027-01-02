use super::*;
use delivery::Inbox;
use prost::Message;
use protocol::{
    operation_submission::Payload, runner_request::Msg as Request, runner_response::Msg as Reply,
};

pub trait ControlPlane: Send + Sync {
    fn register(
        &self,
        r: RegisterRunnerRequest,
    ) -> BoxFuture<'_, io::Result<RegisterRunnerResponse>>;
    fn capacity(
        &self,
        r: ReportCapacityEventsRequest,
    ) -> BoxFuture<'_, io::Result<ReportCapacityEventsResponse>>;
    fn digest(
        &self,
        r: ReportImageDigestRequest,
    ) -> BoxFuture<'_, io::Result<ReportImageDigestResponse>>;
}

macro_rules! method {
    ($name:ident,$variant:ident,$req:ty,$resp:ty) => {
        fn $name(&self, r: $req) -> BoxFuture<'_, io::Result<$resp>> {
            Box::pin(async move {
                let request = ControlPlaneRequest {
                    msg: Some(control_plane_request::Msg::$variant(r)),
                };
                match self.call(request).await?.msg {
                    Some(control_plane_response::Msg::$variant(response)) => Ok(response),
                    _ => Err(invalid("unexpected control plane response")),
                }
            })
        }
    };
}
impl ControlPlane for cp_rpc::DispatchClient<ControlPlaneRequest> {
    method!(
        register,
        RegisterRunner,
        RegisterRunnerRequest,
        RegisterRunnerResponse
    );
    method!(
        capacity,
        ReportCapacityEvents,
        ReportCapacityEventsRequest,
        ReportCapacityEventsResponse
    );
    method!(
        digest,
        ReportImageDigest,
        ReportImageDigestRequest,
        ReportImageDigestResponse
    );
}
impl Runner {
    pub async fn listen(&self, addr: std::net::SocketAddr) -> io::Result<cp_rpc::Server> {
        self.listen_on(addr, None).await
    }

    pub async fn listen_tls(
        &self,
        addr: std::net::SocketAddr,
        tls: cp_rpc::tls::MutualTls,
    ) -> io::Result<cp_rpc::Server> {
        self.listen_on(addr, Some(tls)).await
    }

    async fn listen_on(
        &self,
        addr: std::net::SocketAddr,
        tls: Option<cp_rpc::tls::MutualTls>,
    ) -> io::Result<cp_rpc::Server> {
        let runner = self.clone();
        let expected = tls
            .as_ref()
            .map(|_| format!("api.{}.internal", self.0.cfg.environment));
        cp_rpc::Server::dispatch_upgradable(addr, self.0.cfg.rpc.clone(), tls, move |peer| {
            if peer != expected.as_deref() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let session = runner.session();
            Ok(move |request| {
                let session = session.clone();
                async move { Ok(session.dispatch(request).await) }
            })
        })
        .await
    }
}

pub(super) fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
fn valid(i: &OperationSubmission) -> bool {
    let number = |n: u64| n > 0 && n <= cp_contracts::types::MAX_LUA;
    if !identifier(&i.org_id)
        || !identifier(&i.operation_id)
        || !identifier(&i.box_id)
        || i.attempt_no == 0
        || !number(i.box_op_seq)
        || i.auto_stop && i.kind() != Kind::Stop
        || i.required_caps.iter().any(String::is_empty)
    {
        return false;
    }
    match (i.kind(), &i.payload) {
        (Kind::Create, Some(Payload::Create(spec))) => {
            i.owner_version == 0
                && !spec.runtime_spec.is_empty()
                && i.reserved.is_some_and(|r| {
                    number(r.cpu_milli)
                        && number(r.mem_mib)
                        && r.disk_bytes <= cp_contracts::types::MAX_LUA
                })
        }
        (Kind::Start | Kind::Stop | Kind::Destroy, Some(Payload::Target(t))) => {
            number(i.owner_version)
                && identifier(&t.instance_id)
                && number(t.run_epoch)
                // Start also needs a representable successor.
                && (i.kind() != Kind::Start || t.run_epoch < cp_contracts::types::MAX_LUA)
                && i.hold_id.is_empty()
                && i.dispatch_token.is_empty()
                && i.reserved.is_none()
        }
        _ => false,
    }
}

pub(super) trait Receipt {
    fn receipt(&self, outcome: AdmissionOutcome) -> AdmissionReceipt;
    fn reject(&self, reason: Reject) -> AdmissionReceipt;
}
impl Receipt for OperationSubmission {
    fn receipt(&self, outcome: AdmissionOutcome) -> AdmissionReceipt {
        AdmissionReceipt {
            org_id: self.org_id.clone(),
            operation_id: self.operation_id.clone(),
            attempt_no: self.attempt_no,
            outcome: outcome as i32,
            ..Default::default()
        }
    }
    fn reject(&self, reason: Reject) -> AdmissionReceipt {
        AdmissionReceipt {
            reason: reason as i32,
            ..self.receipt(AdmissionOutcome::Rejected)
        }
    }
}

#[derive(Clone)]
pub struct Session {
    runner: Runner,
    inbox: Arc<Inbox>,
}

impl Session {
    pub(super) fn new(runner: Runner) -> Self {
        Self {
            runner,
            inbox: Arc::default(),
        }
    }
    pub async fn call(&self, request: RunnerRequest) -> RunnerResponse {
        let result = self
            .handle(request.msg)
            .await
            .unwrap_or_else(|e| Reply::Error(e.to_string()));
        RunnerResponse { msg: Some(result) }
    }
    pub async fn dispatch(
        &self,
        request: RunnerRequest,
    ) -> (RunnerResponse, Option<cp_rpc::Upgrade>) {
        match request.msg {
            Some(Request::Exec(r)) if r.session.is_some() => {
                let (reply, upgrade) = self.runner.0.session_request(*r).await;
                (
                    RunnerResponse {
                        msg: Some(Reply::Exec(Box::new(reply))),
                    },
                    upgrade,
                )
            }
            _ => (self.call(request).await, None),
        }
    }
    fn check(&self, id: &str) -> io::Result<()> {
        if id != self.runner.process_id() {
            return Err(invalid("wrong runner process"));
        }
        Ok(())
    }
    async fn confirm(&self, items: Vec<ConfirmResultRequest>) -> io::Result<Vec<ConfirmOutcome>> {
        let s = &self.runner.0;
        for item in &items {
            self.check(&item.runner_process_id)?;
        }
        let (items, outcomes) =
            s.db.run_kind(store::KindOfJob::Confirm(items.len()), move |tx| {
                let outcomes = tx.confirm_many(&items)?;
                Ok((items, outcomes))
            })
            .await?;
        // Only remove routes after the whole SQLite transaction committed.
        for (item, outcome) in items.into_iter().zip(&outcomes) {
            if *outcome == ConfirmOutcome::Confirmed {
                let key = (item.org_id, item.operation_id);
                let route = s.routes.lock().unwrap().remove(&key);
                if let Some(q) = route.and_then(|w| w.upgrade()) {
                    q.remove(&key);
                }
            }
        }
        if outcomes.contains(&ConfirmOutcome::Confirmed) {
            s.check_retired();
        }
        Ok(outcomes)
    }
    async fn handle(&self, msg: Option<Request>) -> io::Result<Reply> {
        let s = &self.runner.0;
        let size = s.cfg.rpc.frame_bytes;
        let process = self.runner.process_id();
        match msg.ok_or(invalid("unknown runner method"))? {
            Request::Exec(r) => Ok(Reply::Exec(Box::new(s.exec(*r).await))),
            Request::Submit(r) => {
                let mut response = SubmitResponse {
                    runner_process_id: process.into(),
                    ..Default::default()
                };
                if r.target_runner_process_id != process {
                    response.outcomes = vec![SubmitOutcome::WrongProcess as i32; r.items.len()];
                    return Ok(Reply::Submit(response));
                }
                // A piggybacked ACK only describes the capacity ledger.
                // TODO(dispatch): fence old submissions across hosts before
                // reassigning work after failover. Local deduplication cannot
                // see an attempt already accepted by another Runner.
                s.update(r.control, r.position).await?;
                let mut items = Vec::new();
                for item in r.items {
                    response
                        .outcomes
                        .push(if valid(&item) && s.cfg.can_report(&item) {
                            items.push(item);
                            SubmitOutcome::Queued
                        } else {
                            SubmitOutcome::Malformed
                        } as i32);
                }
                if !items.is_empty() {
                    let slots = self.inbox.reserve(items.len(), s.cfg.rpc.pending_items)?;
                    s.dispatch(items, slots)?;
                }
                Ok(Reply::Submit(response))
            }
            Request::PollRunner(r) => {
                self.check(&r.runner_process_id)?;
                s.update_ledger(r.ledger_epoch, r.control, r.position)
                    .await?;
                Ok(Reply::PollRunner(
                    self.inbox
                        .poll(s, Duration::from_millis(r.wait_ms.into()))
                        .await?,
                ))
            }
            Request::QueryOperationProgress(r) => {
                self.check(&r.runner_process_id)?;
                Ok(Reply::QueryOperationProgress(
                    s.db.run(false, move |tx| {
                        tx.progress(&r.org_id, &r.operation_id, r.attempt_no)
                    })
                    .await?,
                ))
            }
            Request::ConfirmResult(r) => {
                let outcome = self.confirm(vec![r]).await?[0];
                Ok(Reply::ConfirmResult(ConfirmResultResponse {
                    outcome: outcome as i32,
                }))
            }
            Request::ConfirmResults(r) => {
                if !(1..=MAX_CONFIRM_ITEMS).contains(&r.items.len())
                    || r.encoded_len() > MAX_CONFIRM_BYTES
                    || r.items.iter().any(|i| {
                        !identifier(&i.org_id)
                            || !identifier(&i.operation_id)
                            || i.attempt_no == 0
                            || i.result_version == 0
                    })
                {
                    return Err(invalid("invalid result confirmation batch"));
                }
                let outcomes = self.confirm(r.items).await?;
                Ok(Reply::ConfirmResults(ConfirmResultsResponse {
                    runner_process_id: process.into(),
                    outcomes: outcomes.into_iter().map(|o| o as i32).collect(),
                }))
            }
            Request::CloseAttempt(r) => {
                if !identifier(&r.org_id) || !identifier(&r.operation_id) || r.attempt_no == 0 {
                    return Err(invalid("invalid close"));
                }
                let prior = s.db.stats().control;
                let outcome = s.db.run(false, move |tx| tx.close(r)).await?;
                if prior != s.db.stats().control {
                    s.beat.notify_one();
                }
                s.changed.notify_waiters();
                Ok(Reply::CloseAttempt(CloseAttemptResponse {
                    outcome: outcome as i32,
                }))
            }
            Request::ListInstances(r) => {
                self.check(&r.runner_process_id)?;
                let (entries, next_cursor) =
                    s.db.run(false, move |tx| {
                        tx.instances(&r.cursor, r.limit.clamp(1, 10000), size)
                    })
                    .await?;
                Ok(Reply::ListInstances(ListInstancesResponse {
                    entries,
                    next_cursor,
                    runner_process_id: process.into(),
                    stream_epoch: s.db.stats().stream_epoch,
                }))
            }
            Request::ListUnconfirmedResults(r) => {
                self.check(&r.runner_process_id)?;
                if !r.cursor.is_empty()
                    && !r
                        .cursor
                        .split_once('/')
                        .is_some_and(|(a, b)| identifier(a) && identifier(b))
                {
                    return Err(invalid("invalid cursor"));
                }
                let (results, next_cursor) =
                    s.db.run(false, move |tx| {
                        tx.results(&r.cursor, r.limit.clamp(1, 10000), size)
                    })
                    .await?;
                Ok(Reply::ListUnconfirmedResults(EncodedResultPage {
                    results,
                    next_cursor,
                    runner_process_id: process.into(),
                }))
            }
        }
    }
}
