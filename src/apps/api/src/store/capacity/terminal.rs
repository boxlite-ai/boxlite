//! Only successful creates share rechecks. Each operation writes its proof
//! immediately. Batches never wait for another request to arrive.
use super::{CapacityStore, Journal, Operation};
use crate::{Action, ResultOf, UNKNOWN, middleware::CreateIo, now};
use cp_contracts::{
    dispatch::{ExecutionOutcome, ExecutionResult},
    redis::Key,
};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::Instant;

const LIMIT: usize = 32;
const MAX_BATCH_BYTES: usize = 32 * 1024;
const CHECK: &str = concat!(
    "local function check(KEYS, ARGV)\n",
    include_str!("../terminal.lua"),
    "\nend
    local out = {}
    for i=0,#KEYS/5-1 do
        local fields = {unpack(ARGV, i*13+1, i*13+13)}
        fields[14] = 'check'
        out[i+1] = check({unpack(KEYS,i*5+1,i*5+5)}, fields)
    end
    return out"
);

pub(crate) struct Proof {
    keys: [String; 5],
    args: [String; 13],
    seq: u64,
}

struct Pending {
    proof: Proof,
    outcome: OnceLock<ResultOf<()>>,
    signal: Notify,
}

impl Proof {
    pub fn new(
        store: &CapacityStore,
        op: &Operation,
        sender: &str,
        seq: u64,
        result: &ExecutionResult,
    ) -> ResultOf<Self> {
        let target = op.target()?;
        let cache = &store.runners.cache;
        let ledger = cache.key(Key::Ledger(&target.runner))?;
        let reg = cache.key(Key::Registration(&target.runner))?;
        let released = result.released.unwrap_or_default();
        let prior = matches!(op.action, Action::Stop | Action::Delete)
            && result.outcome() == ExecutionOutcome::Succeeded
            && released.cpu_milli == 0;
        Ok(Self {
            seq,
            keys: [
                ledger.clone(),
                store.binding(op)?,
                format!("{ledger}:box:{}:{}", op.org, op.box_id),
                reg.clone(),
                format!("{reg}:processes"),
            ],
            args: [
                target.ledger.to_string(),
                target.stream.to_string(),
                target.token.clone(),
                format!("{:x}", Sha256::digest(result.encode_to_vec())),
                seq.to_string(),
                released.cpu_milli.to_string(),
                released.mem_mib.to_string(),
                released.disk_bytes.to_string(),
                if result.residual.is_some() { "1" } else { "0" }.into(),
                if prior { "prior" } else { "current" }.into(),
                sender.into(),
                target.process.clone(),
                result.runner_process_id.clone(),
            ],
        })
    }

    fn bytes(&self) -> usize {
        self.args.iter().chain(&self.keys).map(String::len).sum()
    }

    // Background recovery only. Coalesce proofs for the same Runner process,
    // ledger and stream. A missing proof remains due on the durable index.
    pub async fn checked(
        self,
        store: &CapacityStore,
        journal: &Journal,
        window: Duration,
    ) -> ResultOf<bool> {
        let item = Arc::new(Pending {
            proof: self,
            outcome: OnceLock::new(),
            signal: Notify::new(),
        });
        let batch = journal.join(&item);
        let since = Instant::now();
        if !window.is_zero() {
            tokio::time::sleep(window).await;
        }
        if item.outcome.get().is_none() {
            batch.check(store, since, journal.through()).await?;
        }
        match item.outcome.get() {
            None => Ok(false),
            Some(done) => (*done).map(|()| true),
        }
    }

    pub async fn record(&self, store: &CapacityStore) -> ResultOf<bool> {
        self.record_for(store, false).await
    }

    pub async fn record_for(&self, store: &CapacityStore, pin: bool) -> ResultOf<bool> {
        let mut args = [""; 14];
        args[..13].copy_from_slice(&self.args.each_ref().map(String::as_str));
        if pin {
            args[13] = "pin";
        }
        #[cfg(test)]
        let checked_at = Instant::now();
        let code: i32 = store
            .runners
            .cache
            .eval(include_str!("../terminal.lua"), &self.keys, &args)
            .await?;
        #[cfg(test)]
        let _ = super::RECORDED_CHECKS.try_with(|checks| checks.send((checked_at, code)));
        match code {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(UNKNOWN),
        }
    }
}

#[derive(Default)]
pub(super) struct Batch {
    members: Mutex<Vec<Weak<Pending>>>,
    checked: AsyncMutex<Option<(Instant, u64)>>,
}

impl Journal {
    fn join(&self, item: &Arc<Pending>) -> Arc<Batch> {
        let mut current = self.current.lock().unwrap();
        if let Some(batch) = current.upgrade() {
            let mut members = batch.members.lock().unwrap();
            members.retain(|m| m.strong_count() != 0);
            let bytes = members
                .iter()
                .filter_map(Weak::upgrade)
                .map(|p| p.proof.bytes())
                .sum::<usize>();
            if members.len() < LIMIT && bytes + item.proof.bytes() <= MAX_BATCH_BYTES {
                members.push(Arc::downgrade(item));
                drop(members);
                return batch;
            }
        }
        let batch = Arc::new(Batch::default());
        batch.members.lock().unwrap().push(Arc::downgrade(item));
        *current = Arc::downgrade(&batch);
        batch
    }

    pub async fn wait_create(
        &self,
        store: &CapacityStore,
        op: &Operation,
        proof: Proof,
        interval: Duration,
    ) -> ResultOf<()> {
        let started = Instant::now();
        let mut progress = self.through.subscribe();
        let seq = proof.seq;
        let item = Arc::new(Pending {
            proof,
            outcome: OnceLock::new(),
            signal: Notify::new(),
        });
        let batch = self.join(&item);
        let mut next = seq;
        let mut rounds = 0;
        loop {
            let remaining = op.deadline.saturating_sub(now());
            if remaining == 0 {
                return Err(UNKNOWN);
            }
            if let Some(done) = item.outcome.get() {
                if seq.is_multiple_of(64) || started.elapsed() >= Duration::from_millis(100) {
                    tracing::info!(runner=%op.runner, seq, through=self.through(), rounds, elapsed_ms=started.elapsed().as_millis() as u64, "capacity confirmation");
                }
                return *done;
            }
            let since = Instant::now();
            tokio::select! {
                _ = item.signal.notified() => continue,
                _ = progress.wait_for(|&through| through >= next) => {},
                _ = tokio::time::sleep(interval.min(Duration::from_millis(remaining))) => {},
            }
            if now() >= op.deadline {
                return Err(UNKNOWN);
            }
            let observed = self.through();
            next = seq.max(observed.saturating_add(1));
            rounds += 1;
            batch.check(store, since, observed).await?;
        }
    }
}

impl Batch {
    async fn check(&self, store: &CapacityStore, since: Instant, observed: u64) -> ResultOf<()> {
        let mut last = self.checked.lock().await;
        if last.is_some_and(|(time, ack)| time > since && ack >= observed) {
            return Ok(());
        }
        let start = Instant::now();
        let pending: Vec<_> = self
            .members
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|p| p.outcome.get().is_none())
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let keys: Vec<_> = pending
            .iter()
            .flat_map(|p| p.proof.keys.iter().cloned())
            .collect();
        let args: Vec<_> = pending
            .iter()
            .flat_map(|p| p.proof.args.iter().map(String::as_str))
            .collect();
        let codes: Vec<i32> = CreateIo::start("api.capacity_batch")
            .finish(store.runners.cache.eval(CHECK, &keys, &args).await)?;
        if codes.len() != pending.len() {
            return Err(UNKNOWN);
        }
        if pending[0].proof.seq.is_multiple_of(64) || start.elapsed().as_millis() >= 50 {
            tracing::info!(
                seq = pending[0].proof.seq,
                through = observed,
                checked = pending.len(),
                ready = codes.iter().filter(|&&code| code == 1).count(),
                elapsed_us = start.elapsed().as_micros() as u64,
                "capacity proofs checked"
            );
        }
        *last = Some((start, observed));
        for (item, code) in pending.iter().zip(codes) {
            if code != 0 {
                let _ = item
                    .outcome
                    .set(if code == 1 { Ok(()) } else { Err(UNKNOWN) });
                item.signal.notify_one();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiters_are_bounded_and_cancelled_slots_are_reusable() {
        let journal = Journal::default();
        let join = |seq| {
            let p = Arc::new(Pending {
                proof: Proof {
                    seq,
                    keys: Default::default(),
                    args: Default::default(),
                },
                outcome: OnceLock::new(),
                signal: Notify::new(),
            });
            (journal.join(&p), p)
        };
        let mut batch: Vec<_> = (1..=LIMIT as u64).map(join).collect();
        assert!(batch.iter().all(|(b, _)| Arc::ptr_eq(b, &batch[0].0)));
        let cancelled = Arc::downgrade(&batch[0].1);
        batch.remove(0);
        assert!(cancelled.upgrade().is_none());
        let (same, _accepted) = join(LIMIT as u64 + 1);
        let (next, _overflow) = join(LIMIT as u64 + 2);
        assert!(Arc::ptr_eq(&same, &batch[0].0));
        assert!(!Arc::ptr_eq(&same, &next));
    }
}
