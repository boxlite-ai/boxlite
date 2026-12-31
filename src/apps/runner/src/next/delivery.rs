use super::*;
use prost::Message;
use std::{collections::VecDeque, sync::atomic::AtomicUsize};
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Inbox {
    queue: Mutex<Queue>,
    pending: AtomicUsize,
    wake: Notify,
    poll: tokio::sync::Mutex<()>,
}
#[derive(Default)]
struct Queue {
    receipts: VecDeque<(AdmissionReceipt, Kind)>,
    results: HashMap<Key, (ExecutionResult, bool, Instant)>,
}

// A slot follows each submission from lookup to dequeue. The weak reference
// lets a disconnected session discard its queue even while a VM is starting.
pub(super) struct ReceiptSlots {
    pub inbox: Weak<Inbox>,
    remaining: usize,
    pub arrival: std::time::Instant,
    metrics: Option<Arc<metrics::Metrics>>,
}

impl ReceiptSlots {
    pub fn take_one(&mut self) -> Self {
        self.remaining -= 1;
        Self {
            inbox: self.inbox.clone(),
            remaining: 1,
            arrival: self.arrival,
            metrics: self.metrics.clone(),
        }
    }

    pub fn send(&mut self, r: AdmissionReceipt, kind: Kind) {
        if kind == Kind::Create
            && let Some(m) = &self.metrics
        {
            m.reply(r.outcome());
        }
        if let Some(q) = self.inbox.upgrade() {
            q.queue.lock().unwrap().receipts.push_back((r, kind));
            self.remaining -= 1;
            q.wake.notify_one();
        }
    }
}

impl Drop for ReceiptSlots {
    fn drop(&mut self) {
        // A failed lookup, cancellation or panic may leave slots unfilled.
        if self.remaining != 0
            && let Some(q) = self.inbox.upgrade()
        {
            q.pending.fetch_sub(self.remaining, Ordering::Relaxed);
        }
    }
}

impl Inbox {
    pub fn reserve(
        self: &Arc<Self>,
        count: usize,
        limit: usize,
        arrival: std::time::Instant,
        metrics: Option<Arc<metrics::Metrics>>,
    ) -> io::Result<ReceiptSlots> {
        let mut pending = self.pending.load(Ordering::Relaxed);
        loop {
            if count > limit.saturating_sub(pending) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "receipt queue full; poll or split the batch",
                ));
            }
            // The counter owns only the quota. The queue mutex publishes data.
            match self.pending.compare_exchange_weak(
                pending,
                pending + count,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => pending = current,
            }
        }
        Ok(ReceiptSlots {
            inbox: Arc::downgrade(self),
            remaining: count,
            arrival,
            metrics,
        })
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
            let (mut receipts, mut results) = (0, 0);
            let mut ordinary = false;
            let mut release = false;
            let mut left = s.cfg.rpc.frame_bytes / 2;
            {
                let mut q = self.queue.lock().unwrap();
                while let Some((r, _)) = q.receipts.front() {
                    let len = r.encoded_len() + 6;
                    if len > left {
                        break;
                    }
                    left -= len;
                    let (receipt, kind) = q.receipts.pop_front().unwrap();
                    ordinary |=
                        kind == Kind::Start && receipt.outcome() == AdmissionOutcome::Accepted;
                    if kind == Kind::Create {
                        receipts += 1;
                        results += u64::from(
                            receipt
                                .original
                                .as_ref()
                                .is_some_and(|p| p.result.is_some()),
                        );
                    }
                    response.receipts.push(receipt);
                }
                if !response.receipts.is_empty() {
                    self.pending
                        .fetch_sub(response.receipts.len(), Ordering::Relaxed);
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
                    results += u64::from(*create);
                    release |= result.released.is_some();
                    *at = now + s.cfg.resend;
                }
            }
            if !response.receipts.is_empty() || !response.results.is_empty() {
                if ordinary || release {
                    response.capacity_events =
                        s.attach(release, s.cfg.rpc.frame_bytes / 2 - left).await?;
                }
                if let Some(m) = &s.metrics {
                    m.handed(receipts, results);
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
