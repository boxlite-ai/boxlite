use super::*;
use delivery::{Inbox, ReceiptSlots};
use store::Decision;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::Instrument;

pub(super) struct Scheduler {
    // Optional admission/execution pair for the local load comparison only.
    #[cfg(test)]
    pub(super) test_pools: std::sync::OnceLock<(tokio::runtime::Handle, tokio::runtime::Handle)>,
    pub starts: Semaphore,
    pub processing: Semaphore,
    waiting: Semaphore,
    pending: Mutex<HashMap<Key, String>>,
    owners: Mutex<HashMap<String, Weak<Owner>>>,
    #[cfg(test)]
    pub panic_before_admission: AtomicBool,
    #[cfg(test)]
    pub panic_after_commit: AtomicBool,
}

#[derive(Default)]
pub(super) struct Owner {
    held: AtomicBool,
    released: Notify,
    pub reconciled: Notify,
}
pub(super) struct Claim(Arc<Owner>);
impl Owner {
    pub fn claim(self: &Arc<Self>) -> Option<Claim> {
        self.held
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Claim(self.clone()))
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        self.0.held.store(false, Ordering::Release);
        self.0.released.notify_waiters();
    }
}

impl Scheduler {
    pub fn new(c: &Settings) -> Self {
        Self {
            #[cfg(test)]
            test_pools: Default::default(),
            starts: Semaphore::new(c.starts),
            processing: Semaphore::new(c.processing),
            waiting: Semaphore::new(c.starts + c.processing),
            pending: Mutex::default(),
            owners: Mutex::default(),
            #[cfg(test)]
            panic_before_admission: AtomicBool::new(false),
            #[cfg(test)]
            panic_after_commit: AtomicBool::new(false),
        }
    }
    // Never wait for a busy Box while holding other Box claims. Mixed,
    // repeated or contended submissions use the per-operation scheduler.
    fn claim_creates(&self, items: &[OperationSubmission]) -> Option<Vec<Claim>> {
        let mut keys = std::collections::HashSet::with_capacity(items.len());
        for i in items {
            if i.kind() != Kind::Create || !keys.insert(key(i)) {
                return None;
            }
        }
        {
            let pending = self.pending.lock().unwrap();
            if keys.iter().any(|k| pending.contains_key(k)) {
                return None;
            }
        }
        items
            .iter()
            .map(|i| self.owner(&i.box_id).claim())
            .collect()
    }

    pub fn idle(&self) -> bool {
        self.pending.lock().unwrap().is_empty()
    }
    pub fn owner(&self, id: &str) -> Arc<Owner> {
        let mut map = self.owners.lock().unwrap();
        if let Some(owner) = map.get(id).and_then(Weak::upgrade) {
            return owner;
        }
        if map.len() > 4096 {
            map.retain(|_, w| w.strong_count() > 0);
        }
        let owner = Arc::default();
        map.insert(id.into(), Arc::downgrade(&owner));
        owner
    }
}

impl State {
    pub fn dispatch(
        self: &Arc<Self>,
        items: Vec<OperationSubmission>,
        mut slots: ReceiptSlots,
    ) -> io::Result<()> {
        if self.stop.is_cancelled() {
            for i in items {
                trace::operation(&i, "runner.op_permission").record("outcome", "Rejected");
                slots.send(i.reject(Reject::NotAdmitting), i.kind());
            }
            return Ok(());
        }
        // One SQLite batch, but each caller waits under its own trace parent.
        let admissions: Vec<_> = items
            .iter()
            .map(|item| trace::operation(item, "runner.op_permission"))
            .collect();
        let claims = self.scheduler.claim_creates(&items);
        let claimed = claims.is_some();
        let job = if claimed {
            store::KindOfJob::Create(items.len())
        } else {
            store::KindOfJob::Lookup(items.len())
        };
        let s = self.clone();
        let batch = items.clone();
        let parents = admissions.clone();
        let requested = std::time::Instant::now();
        // The queued write owns the claims until commit or rollback, even
        // if its async receiver is cancelled while SQLite is still working.
        let pending = self.db.try_batch(job, move |tx| {
            let rows = tx.submit(batch, &s, claimed, parents)?;
            Ok((rows, claims))
        })?;
        let s = self.clone();
        let coordinate = async move {
            let rows = pending.await.map(|(rows, timing)| {
                timing.record(requested, &admissions, &s.db);
                rows
            });
            let Ok((rows, claims)) = rows else {
                for (i, admission) in items.into_iter().zip(admissions) {
                    admission.record("outcome", "Rejected");
                    slots.send(i.reject(Reject::NotAdmitting), i.kind());
                }
                return;
            };
            let mut tasks = JoinSet::new();
            let mut operations = HashMap::new();
            let mut claims = claims.unwrap_or_default().into_iter();
            for ((i, decision), admission) in items.into_iter().zip(rows).zip(admissions) {
                let guard = claims.next();
                let k = key(&i);
                let state = s.clone();
                let mut receipt = slots.take_one();
                let identity = (
                    k.clone(),
                    i.box_id.clone(),
                    i.attempt_no,
                    matches!(decision, Decision::Wait),
                );
                let task = match decision {
                    Decision::Reply(r) => {
                        admission.record("outcome", tracing::field::debug(r.outcome()));
                        receipt.send(r, i.kind());
                        continue;
                    }
                    Decision::Accepted(work, reply) => {
                        let guard = guard.expect("accept requires exclusive Box claim");
                        tasks.spawn(async move {
                            tokio::select! {
                                _=state.abort.cancelled()=>{},
                                _=state.execute_claimed(work,reply,receipt,admission,guard)=>{}
                            }
                        })
                    }
                    Decision::Wait => {
                        drop(guard);
                        let hash = store::fingerprint(&i);
                        let mut pending = s.scheduler.pending.lock().unwrap();
                        if let Some(prev) = pending.get(&k) {
                            let reply = if *prev == hash {
                                i.receipt(AdmissionOutcome::Duplicate)
                            } else {
                                i.reject(Reject::InputConflict)
                            };
                            drop(pending);
                            admission.record("outcome", tracing::field::debug(reply.outcome()));
                            receipt.send(reply, i.kind());
                            continue;
                        }
                        pending.insert(k, hash);
                        drop(pending);
                        tasks.spawn(async move {
                            tokio::select! {
                                _=state.abort.cancelled()=>{},
                                _=state.schedule(i,receipt,admission)=>{}
                            }
                        })
                    }
                };
                operations.insert(task.id(), identity);
            }
            while let Some(result) = tasks.join_next_with_id().await {
                let (id, failed) = match result {
                    Ok((id, ())) => (id, false),
                    Err(e) => (e.id(), e.is_panic()),
                };
                let Some((k, box_id, attempt, was_pending)) = operations.remove(&id) else {
                    if failed {
                        tracing::error!(
                            "executor recovery panicked; leaving operation for reconciliation"
                        );
                    }
                    continue;
                };
                if was_pending {
                    s.scheduler.pending.lock().unwrap().remove(&k);
                }
                s.check_retired();
                if failed && !s.abort.is_cancelled() {
                    tracing::error!(%box_id, operation_id=%k.1, attempt, "executor panicked");
                    let state = s.clone();
                    let inbox = slots.inbox.clone();
                    // Supervise recovery too, but never restart a panicking recovery in a loop.
                    tasks.spawn(async move {
                        tokio::select! {
                            _ = state.abort.cancelled() => {},
                            _ = state.recover_interrupted(k, box_id, attempt, inbox) => {},
                        }
                    });
                }
            }
        };
        #[cfg(test)]
        if let Some((admission, _)) = self.scheduler.test_pools.get() {
            self.workers.spawn_on(coordinate, admission);
            return Ok(());
        }
        self.workers.spawn(coordinate);
        Ok(())
    }

    async fn recover_interrupted(
        self: &Arc<Self>,
        k: Key,
        box_id: String,
        attempt: u32,
        inbox: Weak<Inbox>,
    ) {
        let owner = self.scheduler.owner(&box_id);
        let guard = loop {
            let released = owner.released.notified();
            if let Some(guard) = owner.claim() {
                break guard;
            }
            released.await;
        };
        // A panic before acceptance or after completion has no unfinished work.
        match self
            .db
            .run(false, move |tx| tx.interrupted(k, attempt))
            .await
        {
            Ok(Some(work)) => {
                self.perform(work, true, inbox).await;
            }
            Ok(None) => {}
            Err(error) => tracing::error!(%error, %box_id, "cannot read interrupted operation"),
        }
        drop(guard);
        owner.reconciled.notify_waiters();
        self.check_retired();
    }

    async fn execute_claimed(
        self: &Arc<Self>,
        work: Work,
        receipt: AdmissionReceipt,
        mut receipts: ReceiptSlots,
        admission: tracing::Span,
        guard: Claim,
    ) {
        let i = &work.item;
        let kind = i.kind();
        admission.record("outcome", "Accepted");
        // SQLite sequence numbers fit OTLP's signed integer type.
        admission.record("event_seq", receipt.event_seq as i64);
        drop(admission);

        if kind == Kind::Destroy || kind == Kind::Stop && !i.auto_stop {
            self.activity.block(&i.box_id, work.epoch);
        }
        receipts.send(receipt, kind);
        self.trigger();
        let dest = std::mem::take(&mut receipts.inbox);
        #[cfg(test)]
        if let Some((_, execution)) = self.scheduler.test_pools.get() {
            // The execution task owns the claim until it actually stops.
            // Tracking it separately also makes drain wait for cancellation.
            let state = self.clone();
            let task = self.workers.spawn_on(
                async move {
                    state.finish_claimed(work, dest, guard).await;
                },
                execution,
            );
            if let Err(error) = tokio_util::task::AbortOnDropHandle::new(task).await
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
            return;
        }
        self.finish_claimed(work, dest, guard).await;
    }

    async fn finish_claimed(self: &Arc<Self>, work: Work, dest: Weak<Inbox>, guard: Claim) {
        self.perform(work, false, dest).await;
        #[cfg(test)]
        assert!(
            !self
                .scheduler
                .panic_after_commit
                .swap(false, Ordering::SeqCst),
            "injected panic after commit"
        );
        let owner = guard.0.clone();
        drop(guard);
        owner.reconciled.notify_waiters();
    }

    async fn schedule(
        self: &Arc<Self>,
        i: OperationSubmission,
        mut receipts: ReceiptSlots,
        admission: tracing::Span,
    ) {
        let kind = i.kind();
        let mut reject = |why| {
            admission.record("outcome", "Rejected");
            receipts.send(i.reject(why), kind)
        };
        let launch = matches!(kind, Kind::Create | Kind::Start);
        let budget = if launch {
            Duration::from_millis(i.deadline_ms.saturating_sub(now())).min(self.cfg.wait_max)
        } else {
            self.cfg.wait_max
        };
        let deadline = Instant::now() + budget;
        let owner = self.scheduler.owner(&i.box_id);
        let mut slot = None;
        loop {
            let wake = self.changed.notified();
            let released = owner.released.notified();
            let reconciled = owner.reconciled.notified();
            let mut needs_verification = false;
            if self.draining.load(Ordering::Acquire) && (launch || slot.is_some())
                || self.db.stats().control.retiring
            {
                return reject(Reject::NotAdmitting);
            }
            if launch && i.deadline_ms <= now() {
                return reject(Reject::Expired);
            }
            if let Some(guard) = owner.claim() {
                #[cfg(test)]
                assert!(
                    !self
                        .scheduler
                        .panic_before_admission
                        .swap(false, Ordering::SeqCst),
                    "injected panic before admission"
                );
                let item = i.clone();
                let s = self.clone();
                let decision = self
                    .db
                    .run_kind(store::KindOfJob::Accept, move |tx| {
                        if s.stop.is_cancelled() {
                            return Ok(Decision::Reply(item.reject(Reject::NotAdmitting)));
                        }
                        tx.accept(item, &s.cfg, s.physical(), s.runtime_ready_for_admission(), |name| {
                            s.runtime.mint_id(name)
                        })
                    })
                    .instrument(tracing::info_span!(target: "cp.operation", parent: &admission, "runner.journal.accept"))
                    .await;
                match decision {
                    Err(_) => return reject(Reject::NotAdmitting),
                    Ok(Decision::Reply(reply)) => {
                        admission.record("outcome", tracing::field::debug(reply.outcome()));
                        return receipts.send(reply, kind);
                    }
                    Ok(Decision::Accepted(work, receipt)) => {
                        drop(slot);
                        self.scheduler.pending.lock().unwrap().remove(&key(&i));
                        self.execute_claimed(work, receipt, receipts, admission, guard)
                            .await;
                        return;
                    }
                    Ok(Decision::Wait) => {
                        // A pending verification needs a new observation. Do
                        // not wake ourselves by releasing our tentative claim.
                        drop(guard);
                        needs_verification = true;
                    }
                }
            }
            if slot.is_none() {
                let Ok(p) = self.scheduler.waiting.try_acquire() else {
                    return reject(Reject::AdmissionFull);
                };
                slot = Some(p);
            }
            let wait = tracing::info_span!(target: "cp.operation", parent: &admission, "runner.wait_admission");
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    return reject(if launch && i.deadline_ms <= now() {
                        Reject::Expired
                    } else {
                        Reject::NotAdmitting
                    });
                }
                _ = released, if !needs_verification => continue,
                _ = reconciled, if needs_verification => continue,
                _ = wake => {}
            }
            drop(wait);
            let query = i.clone();
            match self.db.run(false, move |tx| tx.lookup(&query))
                .instrument(tracing::info_span!(target: "cp.operation", parent: &admission, "runner.journal.recheck")).await {
                Ok(Some(reply)) => return receipts.send(reply, kind),
                Err(_) => return reject(Reject::NotAdmitting),
                _ => {}
            }
        }
    }
    pub async fn perform(self: &Arc<Self>, w: Work, recover: bool, dest: Weak<Inbox>) -> bool {
        let stage = if recover {
            "runner.recovery"
        } else {
            "runner.operation"
        };
        let span = trace::operation(&w.item, stage);
        self.perform_traced(w, recover, dest).instrument(span).await
    }

    async fn perform_traced(
        self: &Arc<Self>,
        mut w: Work,
        recover: bool,
        dest: Weak<Inbox>,
    ) -> bool {
        let kind = w.item.kind();
        // Test idleness and close the access gate in the same critical
        // section, before queueing for a stop slot.
        let finish = if !recover
            && w.item.auto_stop
            && w.before == "STARTED"
            && (!self.activity.try_stop(&w.item.box_id, w.epoch, now())
                || !self.confirm_idle(&w).await)
        {
            Some(Finish::Failed("NOT_IDLE"))
        } else {
            let _processing = if matches!(kind, Kind::Destroy | Kind::Stop) {
                self.scheduler.processing.acquire().await.ok()
            } else {
                None
            };
            self.execute(&mut w, recover).await
        };
        let Some(finish) = finish else {
            tracing::Span::current().record("outcome", "Unresolved");
            self.healthy.store(false, Ordering::Release);
            self.beat.notify_one();
            return false;
        };
        let k = key(&w.item);
        if dest.strong_count() > 0 {
            self.routes.lock().unwrap().insert(k.clone(), dest);
        }
        loop {
            let host = self.cfg.registration.runner_id.clone();
            let process = self.cfg.registration.runner_process_id.clone();
            let (work, f) = (w.clone(), finish.clone());
            match self
                .db
                .run(true, move |tx| tx.complete(&work, &f, &process, &host))
                .instrument(tracing::info_span!(target: "cp.operation", "runner.journal.complete"))
                .await
            {
                Ok(Some(result)) => {
                    tracing::Span::current()
                        .record("outcome", tracing::field::debug(result.outcome()));
                    if matches!(finish, Finish::Running(_))
                        || kind == Kind::Stop && matches!(finish, Finish::Failed(_))
                    {
                        self.activity.running(&w);
                    } else if kind == Kind::Stop && matches!(finish, Finish::Uncertain(_)) {
                        self.activity.suspend(&w.item.box_id, w.epoch);
                    } else {
                        self.activity.end(&w.item.box_id, w.epoch);
                    }
                    let mut routes = self.routes.lock().unwrap();
                    if let Some(inbox) = routes.get(&k).and_then(Weak::upgrade) {
                        inbox.result(k, result, kind);
                    } else {
                        routes.remove(&k);
                    }
                    self.terminal_ready();
                    return true;
                }
                Ok(None) => return true,
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiter_capacity_tracks_start_and_processing_slots() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cfg = super::super::tests::cfg(&dir);
        for (starts, processing) in [(2048, 2048), (1, 2), (7, 3)] {
            cfg.starts = starts;
            cfg.processing = processing;
            let scheduler = Scheduler::new(&cfg);
            assert_eq!(scheduler.starts.available_permits(), starts);
            assert_eq!(scheduler.processing.available_permits(), processing);
            let held = scheduler
                .waiting
                .try_acquire_many((starts + processing) as u32)
                .unwrap();
            assert!(scheduler.waiting.try_acquire().is_err());
            drop(held);
            assert_eq!(scheduler.waiting.available_permits(), starts + processing);
        }
    }
}
