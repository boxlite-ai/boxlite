//! Result cleanup is independent of capacity acknowledgements. One bounded
//! queue belongs to one existing Runner session, including its process epoch.
use crate::{ResultOf, UNAVAILABLE, UNKNOWN};
use cp_contracts::dispatch::{
    ConfirmOutcome, ConfirmResultRequest, ConfirmResultsRequest, MAX_CONFIRM_BYTES,
    MAX_CONFIRM_ITEMS, RunnerRequest, runner_request::Msg as Request,
    runner_response::Msg as Reply,
};
use cp_rpc::{Config, DispatchClient};
use prost::Message;
use std::sync::{Arc, Weak};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
mod tests;

type Client = DispatchClient<RunnerRequest>;

enum Decision {
    Confirmed,
    Unary,
}

pub(super) struct Job {
    item: ConfirmResultRequest,
    reply: oneshot::Sender<ResultOf<Decision>>,
}

pub(super) async fn confirm(
    queue: &mpsc::Sender<Job>,
    client: &Weak<Client>,
    item: ConfirmResultRequest,
) -> ResultOf<()> {
    let (reply, wait) = oneshot::channel();
    queue
        .try_send(Job {
            item: item.clone(),
            reply,
        })
        .map_err(|_| UNAVAILABLE)?;
    match wait.await.map_err(|_| UNKNOWN)?? {
        Decision::Confirmed => Ok(()),
        Decision::Unary => {
            let response = client
                .upgrade()
                .ok_or(UNAVAILABLE)?
                .call(RunnerRequest {
                    msg: Some(Request::ConfirmResult(item)),
                })
                .await
                .map_err(|_| UNKNOWN)?;
            match response.msg {
                Some(Reply::ConfirmResult(c)) if c.outcome() == ConfirmOutcome::Confirmed => Ok(()),
                _ => Err(UNKNOWN),
            }
        }
    }
}

pub(super) async fn run(client: Arc<Client>, mut rx: mpsc::Receiver<Job>, cfg: Config) {
    // Reserve room for the tarpc envelope and nested message headers.
    let budget = MAX_CONFIRM_BYTES.min(cfg.frame_bytes.saturating_sub(128));
    let mut jobs = Vec::new();
    let mut legacy = false;
    // Drain only already available requests, without an aggregation timer.
    while rx.recv_many(&mut jobs, MAX_CONFIRM_ITEMS).await != 0 {
        jobs.retain(|job| !job.reply.is_closed());
        let mut pending = jobs.drain(..).peekable();
        while let Some(first) = pending.next() {
            let mut bytes = first.item.encoded_len() + 6;
            let mut items = vec![first.item];
            let mut replies = vec![first.reply];
            while !legacy && let Some(next) = pending.peek() {
                // One tag plus at most five bytes for the length prefix.
                bytes += next.item.encoded_len() + 6;
                if bytes > budget {
                    break;
                }
                let job = pending.next().unwrap();
                items.push(job.item);
                replies.push(job.reply);
            }
            if items.len() == 1 {
                let _ = replies.pop().unwrap().send(Ok(Decision::Unary));
                continue;
            }
            let process = items[0].runner_process_id.clone();
            let request = RunnerRequest {
                msg: Some(Request::ConfirmResults(ConfirmResultsRequest { items })),
            };
            let response = client.call(request).await.ok().and_then(|r| r.msg);
            match response {
                Some(Reply::ConfirmResults(batch))
                    if batch.runner_process_id == process
                        && batch.outcomes.len() == replies.len() =>
                {
                    for (reply, outcome) in replies.into_iter().zip(batch.outcomes) {
                        let result = if outcome == ConfirmOutcome::Confirmed as i32 {
                            Ok(Decision::Confirmed)
                        } else {
                            Err(UNKNOWN)
                        };
                        let _ = reply.send(result);
                    }
                }
                // An older Runner decodes the new oneof as an absent method.
                // Do not retry timeouts or ambiguous replies as unary requests.
                Some(Reply::Error(error)) if error == "unknown runner method" => {
                    legacy = true;
                    for reply in replies {
                        let _ = reply.send(Ok(Decision::Unary));
                    }
                }
                _ => drop(replies), // Waiters report UNKNOWN and retain their durable intent.
            }
        }
    }
}
