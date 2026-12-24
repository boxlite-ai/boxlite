use super::*;
use prost::Message;
use std::collections::VecDeque;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Inbox {
    queue: Mutex<Queue>,
    wake: Notify,
    poll: tokio::sync::Mutex<()>,
}
#[derive(Default)]
struct Queue {
    receipts: VecDeque<(AdmissionReceipt, bool)>,
    results: HashMap<Key, (ExecutionResult, bool, Instant)>,
}

impl Inbox {
    pub fn receipt(dest: &Weak<Self>, r: AdmissionReceipt, kind: Kind) {
        if let Some(q) = dest.upgrade() {
            let attach = kind == Kind::Start && r.outcome() == AdmissionOutcome::Accepted;
            q.queue.lock().unwrap().receipts.push_back((r, attach));
            q.wake.notify_one();
        }
    }
    pub fn result(&self, k: Key, r: ExecutionResult, kind: Kind) {
        self.queue
            .lock()
            .unwrap()
            .results
            .insert(k, (r, kind == Kind::Create, Instant::now()));
        self.wake.notify_one();
    }
    pub fn remove(&self, k: &Key) {
        self.queue.lock().unwrap().results.remove(k);
    }
    pub async fn poll(&self, s: &State, wait: Duration) -> io::Result<PollRunnerResponse> {
        let _poll = self
            .poll
            .try_lock()
            .map_err(|_| invalid("poll already active"))?;
        let end = Instant::now() + wait;
        loop {
            let mut response = PollRunnerResponse::default();
            let mut due = end;
            let mut ordinary = false;
            let mut release = false;
            {
                let mut q = self.queue.lock().unwrap();
                let mut left = s.cfg.rpc.frame_bytes / 2;
                while let Some((r, _)) = q.receipts.front() {
                    let len = r.encoded_len() + 6;
                    if len > left {
                        break;
                    }
                    left -= len;
                    let (receipt, start) = q.receipts.pop_front().unwrap();
                    ordinary |= start;
                    response.receipts.push(receipt);
                }
                let now = Instant::now();
                for (result, create, at) in q.results.values_mut() {
                    if *at > now {
                        due = due.min(*at);
                        continue;
                    }
                    let len = result.encoded_len() + 6;
                    if len > left {
                        break;
                    }
                    left -= len;
                    response.results.push(result.clone());
                    ordinary |= *create;
                    release |= result.released.is_some();
                    *at = now + s.cfg.resend;
                }
            }
            if !response.receipts.is_empty() || !response.results.is_empty() {
                if ordinary || release {
                    response.capacity_events = s.attach(release).await?;
                }
                return Ok(response);
            }
            if Instant::now() >= end {
                return Ok(response);
            }
            tokio::select! {
                _=self.wake.notified()=>{},
                _=tokio::time::sleep_until(due)=>{},
                _=s.stop.cancelled()=>return Ok(response),
            }
        }
    }
}
