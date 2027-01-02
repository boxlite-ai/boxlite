use super::{
    confirmations,
    session::{Delivery, RunnerSession, Submission},
};
use crate::{
    ResultOf, UNAVAILABLE, UNKNOWN,
    store::{operation::Operation, runner::Host},
};
use cp_contracts::dispatch::{
    CloseAttemptRequest, CloseOutcome, ConfirmResultRequest, InstanceEntry, ListInstancesRequest,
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
    confirm: mpsc::Sender<confirmations::Job>,
}

type Connect = (Host, oneshot::Sender<ResultOf<Handle>>);

pub(crate) struct RunnerClient(mpsc::Sender<Connect>);

// ListInstances uses a strict, bytewise box_id cursor. Start immediately
// before the requested 12-character ID so a single entry covers the target.
fn preceding_box(id: &str) -> ResultOf<String> {
    let mut cursor = id.as_bytes().to_vec();
    if cursor.len() != 12 || !cursor.iter().all(u8::is_ascii_alphanumeric) {
        return Err(UNKNOWN);
    }
    for digit in cursor.iter_mut().rev() {
        *digit = match *digit {
            b'0' => {
                *digit = b'z';
                continue;
            }
            b'A' => b'9',
            b'a' => b'Z',
            value => value - 1,
        };
        return String::from_utf8(cursor).map_err(|_| UNKNOWN);
    }
    Ok(String::new())
}

impl RunnerClient {
    pub fn new(
        settings: &crate::Settings,
        tasks: &TaskTracker,
        stop: CancellationToken,
        journals: crate::store::capacity::Journals,
    ) -> Self {
        let env = settings.environment.clone();
        let links = settings.links.clone();
        let cfg = settings.rpc.clone();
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
                let Ok(client) = links.client(&env, &host, cfg.clone()) else {
                    let _ = reply.send(Err(UNAVAILABLE));
                    continue;
                };
                let (submit, rx) = mpsc::channel(cfg.pending_items);
                let (confirm, requests) = mpsc::channel(cfg.pending_items);
                let client = Arc::new(client);
                let actor = RunnerSession::new(host, client.clone(), &journals);
                let handle = Handle {
                    client: Arc::downgrade(&client),
                    submit,
                    confirm,
                };
                let token = stop.clone();
                let config = cfg.clone();
                workers.spawn(async move {
                    let confirmations = confirmations::run(client, requests, config.clone());
                    tokio::select! {
                        _ = token.cancelled() => {},
                        _ = actor.run(rx, config) => {},
                        _ = confirmations => {},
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

    /// A strict cursor and a one-entry page cover exactly one Box, even
    /// when a missing instance would otherwise return the next Box.
    pub async fn instance(&self, host: &Host, id: &str) -> ResultOf<Option<InstanceEntry>> {
        let request = Request::ListInstances(ListInstancesRequest {
            runner_process_id: host.process.clone(),
            cursor: preceding_box(id)?,
            limit: 1,
        });
        let Reply::ListInstances(page) = self.call(host, request).await? else {
            return Err(UNKNOWN);
        };
        if page.runner_process_id != host.process || page.stream_epoch != host.position.stream_epoch
        {
            return Err(UNKNOWN);
        }
        match page.entries.as_slice() {
            [] if page.next_cursor.is_empty() => Ok(None),
            [entry]
                if entry.box_id.as_str() >= id
                    && entry.box_id.len() == 12
                    && entry.box_id.bytes().all(|c| c.is_ascii_alphanumeric())
                    && !entry.instance_id.is_empty()
                    && (page.next_cursor.is_empty() || page.next_cursor == entry.box_id) =>
            {
                Ok(page.entries.into_iter().next())
            }
            _ => Err(UNKNOWN),
        }
    }

    /// A live instance, a new run and disk-only cleanup all block deletion.
    pub async fn verify_absent(&self, host: &Host, op: &Operation) -> ResultOf<()> {
        if host.position.stream_epoch != op.target()?.stream
            || self
                .instance(host, &op.box_id)
                .await?
                .is_some_and(|entry| entry.box_id == op.box_id || entry.instance_id == op.instance)
        {
            return Err(UNKNOWN);
        }
        Ok(())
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
            box_op_seq: op.box_op_seq,
            control: Some(host.control),
        });
        match self.call(host, req).await? {
            Reply::CloseAttempt(c) => Ok(c.outcome()),
            _ => Err(UNKNOWN),
        }
    }

    pub async fn confirm(&self, host: &Host, op: &Operation) -> ResultOf<()> {
        let req = ConfirmResultRequest {
            runner_process_id: host.process.clone(),
            org_id: op.org.clone(),
            operation_id: op.id.clone(),
            attempt_no: op.attempt,
            result_version: op.result_version,
        };
        let handle = self.session(host).await?;
        confirmations::confirm(&handle.confirm, &handle.client, req).await
    }
}
