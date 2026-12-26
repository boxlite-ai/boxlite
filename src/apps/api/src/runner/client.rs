use super::session::{Delivery, RunnerSession, Submission};
use crate::{
    ResultOf, UNAVAILABLE, UNKNOWN,
    store::{operation::Operation, runner::Host},
};
use cp_contracts::dispatch::{
    CloseAttemptRequest, CloseOutcome, ConfirmOutcome, ConfirmResultRequest, ListInstancesRequest,
    ListUnconfirmedResultsRequest, OperationSubmission, QueryOperationProgressRequest,
    QueryOperationProgressResponse, RunnerRequest, SubmitRequest, runner_request::Msg as Request,
    runner_response::Msg as Reply,
};
use cp_rpc::DispatchClient;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Clone)]
struct Handle {
    client: Weak<DispatchClient<RunnerRequest>>,
    submit: mpsc::Sender<Submission>,
}

type Connect = (Host, oneshot::Sender<ResultOf<Handle>>);

pub(crate) struct RunnerClient(mpsc::Sender<Connect>);

impl RunnerClient {
    pub fn new(cfg: cp_rpc::Config, tasks: &TaskTracker, stop: CancellationToken) -> Self {
        let (tx, mut rx) = mpsc::channel::<Connect>(cfg.pending_items);
        let workers = tasks.clone();
        tasks.spawn(async move {
            let mut connections: HashMap<_, Handle> = HashMap::new();
            loop {
                let (host, reply) = tokio::select! {
                    _ = stop.cancelled() => break,
                    Some(job) = rx.recv() => job,
                    else => break,
                };
                // Each session coalesces only acknowledgements for one journal and ledger.
                let key = (
                    host.id.clone(),
                    host.process.clone(),
                    host.addr,
                    host.position.stream_epoch,
                    host.position.ledger_epoch,
                );
                if let Some(handle) = connections.get(&key).filter(|h| !h.submit.is_closed()) {
                    let _ = reply.send(Ok(handle.clone()));
                    continue;
                }
                connections.retain(|_, handle| !handle.submit.is_closed());
                if connections.len() >= cfg.connections {
                    let _ = reply.send(Err(UNAVAILABLE));
                    continue;
                }
                let Ok(client) = DispatchClient::new(host.addr, cfg.clone()) else {
                    let _ = reply.send(Err(UNAVAILABLE));
                    continue;
                };
                let (submit, rx) = mpsc::channel(cfg.pending_items);
                let client = Arc::new(client);
                let actor = RunnerSession::new(host, client.clone());
                let handle = Handle {
                    client: Arc::downgrade(&client),
                    submit,
                };
                let token = stop.clone();
                let config = cfg.clone();
                workers.spawn(async move {
                    tokio::select! {
                        _ = token.cancelled() => {},
                        _ = actor.run(rx,config) => {},
                    }
                });
                connections.insert(key, handle.clone());
                let _ = reply.send(Ok(handle));
            }
        });
        Self(tx)
    }

    async fn session(&self, host: &Host) -> ResultOf<Handle> {
        let (tx, rx) = oneshot::channel();
        self.0
            .try_send((host.clone(), tx))
            .map_err(|_| UNAVAILABLE)?;
        rx.await.map_err(|_| UNAVAILABLE)?
    }

    pub async fn submit(&self, host: &Host, item: OperationSubmission) -> ResultOf<Delivery> {
        let handle = self.session(host).await?;
        let (reply, rx) = oneshot::channel();
        handle
            .submit
            .try_send(Submission {
                item,
                reply,
                position: host.position,
                control: host.control,
            })
            .map_err(|_| UNAVAILABLE)?;
        rx.await.map_err(|_| UNKNOWN)?
    }

    async fn call(&self, host: &Host, req: Request) -> ResultOf<Reply> {
        self.session(host)
            .await?
            .client
            .upgrade()
            .ok_or(UNAVAILABLE)?
            .call(RunnerRequest { msg: Some(req) })
            .await
            .map_err(|_| UNKNOWN)?
            .msg
            .ok_or(UNKNOWN)
    }

    /// Any first entry (including cleanup without a live instance) rules
    /// out retirement. Only an empty, final page can prove an empty list.
    pub async fn inventory_empty(&self, host: &Host) -> ResultOf<bool> {
        let instances = Request::ListInstances(ListInstancesRequest {
            runner_process_id: host.process.clone(),
            limit: 1,
            cursor: String::new(),
        });
        let results = Request::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
            runner_process_id: host.process.clone(),
            limit: 1,
            cursor: String::new(),
        });
        let (Reply::ListInstances(instances), Reply::ListUnconfirmedResults(results)) =
            tokio::try_join!(self.call(host, instances), self.call(host, results))?
        else {
            return Err(UNKNOWN);
        };
        if instances.runner_process_id != host.process
            || instances.stream_epoch != host.position.stream_epoch
            || results.runner_process_id != host.process
        {
            return Err(UNKNOWN);
        }
        Ok(instances.entries.is_empty()
            && instances.next_cursor.is_empty()
            && results.results.is_empty()
            && results.next_cursor.is_empty())
    }

    /// An idle session needs the same control update as one carrying work.
    /// Polling here would consume receipts owned by the session's poll loop.
    pub async fn deliver_control(&self, host: &Host) -> ResultOf<()> {
        let request = Request::Submit(SubmitRequest {
            target_runner_process_id: host.process.clone(),
            control: Some(host.control),
            ..Default::default()
        });
        match self.call(host, request).await? {
            Reply::Submit(reply)
                if reply.runner_process_id == host.process && reply.outcomes.is_empty() =>
            {
                Ok(())
            }
            _ => Err(UNKNOWN),
        }
    }

    pub async fn query(
        &self,
        host: &Host,
        op: &Operation,
    ) -> ResultOf<QueryOperationProgressResponse> {
        let req = Request::QueryOperationProgress(QueryOperationProgressRequest {
            runner_process_id: host.process.clone(),
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            attempt_no: op.attempt,
        });
        match self.call(host, req).await? {
            Reply::QueryOperationProgress(status) => Ok(status),
            _ => Err(UNKNOWN),
        }
    }

    pub async fn close(&self, host: &Host, op: &Operation) -> ResultOf<CloseOutcome> {
        let req = Request::CloseAttempt(CloseAttemptRequest {
            runner_process_id: host.process.clone(),
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            attempt_no: op.attempt,
            box_version: op.version,
            control: Some(host.control),
        });
        match self.call(host, req).await? {
            Reply::CloseAttempt(c) => Ok(c.outcome()),
            _ => Err(UNKNOWN),
        }
    }

    pub async fn confirm(&self, host: &Host, op: &Operation) -> ResultOf<()> {
        let req = Request::ConfirmResult(ConfirmResultRequest {
            runner_process_id: host.process.clone(),
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            attempt_no: op.attempt,
            result_version: op.result_version,
        });
        match self.call(host, req).await? {
            Reply::ConfirmResult(c) if c.outcome() == ConfirmOutcome::Confirmed => Ok(()),
            _ => Err(UNKNOWN),
        }
    }
}
