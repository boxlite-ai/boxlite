//! One inbox and one poll loop per connected Runner process.
use crate::{ApiError, ResultOf, UNKNOWN, store::runner::Host};
use cp_contracts::dispatch::{
    AdmissionOutcome, CapacityEvent, CapacityPosition, ControlState, OperationProgress,
    OperationSubmission, PollRunnerRequest, PollRunnerResponse, RunnerRequest, SubmitOutcome,
    SubmitRequest, runner_request::Msg as Request, runner_response::Msg as Reply,
};
use cp_rpc::DispatchClient;
use prost::Message;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

type Key = (String, String, u32);
type Answer = oneshot::Sender<ResultOf<Delivery>>;

#[derive(Default)]
pub(crate) struct Delivery {
    pub progress: OperationProgress,
    pub(crate) first_result_at: Option<std::time::Instant>,
    pub events: Arc<[CapacityEvent]>,
}

struct Pending {
    state: Delivery,
    reply: Answer,
}

pub(super) struct Submission {
    pub item: OperationSubmission,
    pub reply: Answer,
    pub position: CapacityPosition,
    pub control: ControlState,
}

pub(super) struct RunnerSession {
    host: Host,
    client: Arc<DispatchClient<RunnerRequest>>,
    pending: HashMap<Key, Pending>,
}

impl RunnerSession {
    pub fn new(host: Host, client: Arc<DispatchClient<RunnerRequest>>) -> Self {
        Self {
            host,
            client,
            pending: HashMap::new(),
        }
    }

    pub async fn run(mut self, mut rx: mpsc::Receiver<Submission>, cfg: cp_rpc::Config) {
        let mut batch = Vec::new();
        loop {
            self.pending.retain(|_, p| !p.reply.is_closed());
            if self.pending.is_empty() {
                match tokio::time::timeout(cfg.idle, rx.recv_many(&mut batch, 32)).await {
                    Ok(1..) => {}
                    _ => break,
                }
            } else {
                while batch.len() < 32 {
                    let Ok(job) = rx.try_recv() else { break };
                    batch.push(job);
                }
            }
            if !batch.is_empty() && self.submit(&mut batch, &cfg).await.is_err() {
                break;
            }
            if !self.pending.is_empty() && self.poll().await.is_err() {
                break;
            }
        }
        // Dropping unresolved replies forces lookup of the durable journal.
    }

    async fn submit(&mut self, jobs: &mut Vec<Submission>, cfg: &cp_rpc::Config) -> ResultOf<()> {
        // Leave space for two u64s, trace context, capacity position and
        // nested message headers. Each item has a tag and a u32 length.
        let budget = cfg
            .frame_bytes
            .saturating_sub(128 + self.host.process.len());
        let mut bytes = 0;
        let mut items = Vec::new();
        let mut keys = Vec::new();
        for job in jobs.drain(..) {
            let item = job.item;
            let size = item.encoded_len() + 6;
            if size > budget {
                let _ = job
                    .reply
                    .send(Err(ApiError::new(413, "submission_too_large")));
                continue;
            }
            if bytes + size > budget {
                self.send(std::mem::take(&mut items), std::mem::take(&mut keys))
                    .await?;
                bytes = 0;
            }
            let key = (
                item.org_id.clone(),
                item.operation_id.clone(),
                item.attempt_no,
            );
            if self.pending.len() >= cfg.pending_items || self.pending.contains_key(&key) {
                let _ = job
                    .reply
                    .send(Err(ApiError::new(503, "runner_session_full")));
                continue;
            }
            self.host.position.acked_seq = self.host.position.acked_seq.max(job.position.acked_seq);
            if job.control.control_version > self.host.control.control_version {
                self.host.control = job.control;
            }
            bytes += size;
            keys.push(key.clone());
            self.pending.insert(
                key,
                Pending {
                    state: Delivery::default(),
                    reply: job.reply,
                },
            );
            items.push(item);
        }
        self.send(items, keys).await
    }

    async fn send(&mut self, items: Vec<OperationSubmission>, keys: Vec<Key>) -> ResultOf<()> {
        if items.is_empty() {
            return Ok(());
        }
        let request = Request::Submit(SubmitRequest {
            target_runner_process_id: self.host.process.clone(),
            items,
            position: Some(self.host.position),
            control: Some(self.host.control),
        });
        let Some(Reply::Submit(response)) = self
            .client
            .call(RunnerRequest { msg: Some(request) })
            .await
            .map_err(|_| UNKNOWN)?
            .msg
        else {
            return Err(UNKNOWN);
        };
        if response.runner_process_id != self.host.process || response.outcomes.len() != keys.len()
        {
            return Err(UNKNOWN);
        }
        // Submit outcomes are positional. Leave each queued item attached
        // to its inbox even when a neighbouring submission needs recovery.
        for (key, outcome) in keys.into_iter().zip(response.outcomes) {
            if outcome != SubmitOutcome::Queued as i32
                && let Some(pending) = self.pending.remove(&key)
            {
                let _ = pending.reply.send(Err(UNKNOWN));
            }
        }
        Ok(())
    }

    async fn poll(&mut self) -> ResultOf<()> {
        let req = Request::PollRunner(PollRunnerRequest {
            runner_process_id: self.host.process.clone(),
            wait_ms: 25,
            position: Some(self.host.position),
            ledger_epoch: self.host.position.ledger_epoch,
            control: Some(self.host.control),
        });
        let Some(Reply::PollRunner(response)) = self
            .client
            .call(RunnerRequest { msg: Some(req) })
            .await
            .map_err(|_| UNKNOWN)?
            .msg
        else {
            return Err(UNKNOWN);
        };
        self.deliver(response);
        Ok(())
    }

    fn deliver(&mut self, response: PollRunnerResponse) {
        let prefix: Arc<[CapacityEvent]> = response.capacity_events.into();
        for receipt in response.receipts {
            let key = (
                receipt.org_id.clone(),
                receipt.operation_id.clone(),
                receipt.attempt_no,
            );
            if let Some(p) = self.pending.get_mut(&key) {
                if receipt.outcome() == AdmissionOutcome::Duplicate {
                    let Some(original) = receipt.original else {
                        continue;
                    };
                    if let Ok(Some(result)) = original.decode_result()
                        && (result.org_id, result.operation_id, result.attempt_no) == key
                    {
                        p.state
                            .first_result_at
                            .get_or_insert_with(std::time::Instant::now);
                    }
                    p.state.progress = *original;
                } else {
                    p.state.progress.receipt = Some(receipt);
                }
                if !prefix.is_empty() {
                    p.state.events = prefix.clone();
                }
            }
        }
        for result in response.results {
            let key = (
                result.org_id.clone(),
                result.operation_id.clone(),
                result.attempt_no,
            );
            if let Some(p) = self.pending.get_mut(&key) {
                p.state
                    .first_result_at
                    .get_or_insert_with(std::time::Instant::now);
                p.state.progress.result = Some(result.encode_to_vec());
                if !prefix.is_empty() {
                    p.state.events = prefix.clone();
                }
            }
        }
        let ready = self.pending.extract_if(|_, p| {
            let progress = &p.state.progress;
            progress.receipt.as_ref().is_some_and(|r| {
                r.outcome() == AdmissionOutcome::Rejected || progress.result.is_some()
            })
        });
        for (_, p) in ready {
            let _ = p.reply.send(Ok(p.state));
        }
    }
}
