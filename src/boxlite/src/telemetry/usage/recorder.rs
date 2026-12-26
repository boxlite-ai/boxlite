//! One per process and telemetry directory. Calls add to memory under a mutex.
//! One thread moves memory to the shared spool every minute and when asked
//! to drain, then uploads if an upload is due.
use chrono::{DateTime, Utc};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Once,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use super::{
    counts::{Context, Slots},
    events::{LIMIT, Trace},
    spool::{Active, Counts, Spool, Target},
    state, upload,
};
use crate::telemetry::{config, event::Event};

const FLUSH_INTERVAL: Duration = Duration::from_secs(60);
/// The longest a closing client or an exiting process waits for the thread.
pub(super) const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Memory {
    counts: Counts,
    // `box_ref` holds the client's own reference until a flush salts it.
    traces: Vec<Trace>,
    trace_bytes: usize,
    running: bool,
    // Drains asked for, and the newest one a finished flush has answered.
    drains_requested: u64,
    drains_served: u64,
}

impl Memory {
    fn is_empty(&self) -> bool {
        self.counts.is_empty() && self.traces.is_empty()
    }

    fn take(&mut self) -> (Counts, Vec<Trace>) {
        self.trace_bytes = 0;
        (
            std::mem::take(&mut self.counts),
            std::mem::take(&mut self.traces),
        )
    }
}

pub(super) struct Recorder {
    root: PathBuf,
    // A forked child inherits this memory but not the thread.
    owner: u32,
    interval: Duration,
    memory: Mutex<Memory>,
    wake: Condvar,
    drained: Condvar,
    clients: AtomicUsize,
}

static RECORDERS: Mutex<Vec<Arc<Recorder>>> = Mutex::new(Vec::new());
static REGISTRY_OWNER: AtomicU32 = AtomicU32::new(0);

// Only a forked child may not wait: a thread that no longer exists may have
// held the registry at the fork. The first user claims it before locking, so
// a child forked meanwhile already sees another owner.
fn registry() -> Option<MutexGuard<'static, Vec<Arc<Recorder>>>> {
    let pid = std::process::id();
    let owner = REGISTRY_OWNER
        .compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed)
        .map_or_else(|owner| owner, |_| pid);
    let guard = if owner == pid {
        RECORDERS.lock().ok()?
    } else {
        RECORDERS.try_lock().ok()?
    };
    REGISTRY_OWNER.store(pid, Ordering::Relaxed);
    Some(guard)
}

extern "C" fn drain_at_exit() {
    if let Ok(recorders) = RECORDERS.try_lock().map(|list| list.clone()) {
        drain_each(recorders);
    }
}

/// Flush what this process recorded and wait for it, within `SHUTDOWN_WAIT`.
pub(super) fn drain_all() {
    if let Some(recorders) = registry().map(|list| list.clone()) {
        drain_each(recorders);
    }
}

fn drain_each(recorders: Vec<Arc<Recorder>>) {
    let deadline = Instant::now() + SHUTDOWN_WAIT;
    for recorder in recorders {
        recorder.drain(deadline);
    }
}

impl Recorder {
    fn new(root: &Path, interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_owned(),
            owner: std::process::id(),
            interval,
            memory: Default::default(),
            wake: Condvar::new(),
            drained: Condvar::new(),
            clients: AtomicUsize::new(0),
        })
    }

    /// The recorder of this process for `root`, joined as one more client.
    pub fn shared(root: &Path) -> Option<Arc<Self>> {
        let mut recorders = registry()?;
        let pid = std::process::id();
        let position = recorders
            .iter()
            .position(|item| item.owner == pid && item.root == root);
        let recorder = match position {
            Some(position) => recorders[position].clone(),
            None => {
                let recorder = Self::new(root, FLUSH_INTERVAL);
                recorders.push(recorder.clone());
                recorder
            }
        };
        recorder.clients.fetch_add(1, Ordering::Relaxed);
        Some(recorder)
    }

    /// A client closed. The last one asks for a flush and does not wait: a
    /// drop may run on an async worker or an event loop.
    pub fn leave(&self) {
        if self.clients.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.request();
        }
    }

    /// Whether this process created the recorder. A forked child must not
    /// touch a lock that a thread of its parent may have held at the fork.
    pub fn owned(&self) -> bool {
        self.owner == std::process::id()
    }

    /// Ask the running thread to flush now. Gives the memory and the number
    /// of this request, for a caller that waits.
    fn request(&self) -> Option<(MutexGuard<'_, Memory>, u64)> {
        if !self.owned() {
            return None;
        }
        let mut memory = self.memory.lock().ok()?;
        if !memory.running {
            return None;
        }
        memory.drains_requested += 1;
        let mine = memory.drains_requested;
        self.wake.notify_one();
        Some((memory, mine))
    }

    pub fn record(
        self: &Arc<Self>,
        context: &Context,
        target: &Target,
        slots: &Slots,
        events: Vec<Event>,
        now: DateTime<Utc>,
    ) {
        if !self.owned() {
            return;
        }
        let Ok(mut memory) = self.memory.lock() else {
            return;
        };
        let day = now.date_naive();
        for key in slots.keys() {
            memory.counts.add(day, context.backend, key, 1);
        }
        let known = |item: &Active| item.day == day && item.context == *context;
        if slots.active() && !memory.counts.active.iter().any(known) {
            memory.counts.active.push(Active {
                day,
                context: context.clone(),
                target: Some(target.clone()),
            });
        }
        for event in events {
            let trace = Trace {
                context: context.clone(),
                event,
            };
            let size = serde_json::to_vec(&trace).map_or(usize::MAX, |line| line.len() + 1);
            // A full queue drops the event and waits for the timed flush.
            if memory.trace_bytes.saturating_add(size) >= LIMIT {
                continue;
            }
            memory.trace_bytes += size;
            memory.traces.push(trace);
        }
        if !memory.running {
            memory.running = self.start();
        }
    }

    fn start(self: &Arc<Self>) -> bool {
        static EXIT_HOOK: Once = Once::new();
        // SAFETY: the hook is a plain function that takes no arguments.
        EXIT_HOOK.call_once(|| unsafe {
            libc::atexit(drain_at_exit);
        });
        let recorder = self.clone();
        std::thread::Builder::new()
            .name("boxlite-telemetry".into())
            .spawn(move || recorder.run())
            .is_ok()
    }

    fn run(&self) {
        loop {
            let (counts, traces, serving) = {
                let Ok(memory) = self.memory.lock() else {
                    return;
                };
                let waiting = |memory: &mut Memory| memory.drains_requested == memory.drains_served;
                let Ok((mut memory, _)) =
                    self.wake.wait_timeout_while(memory, self.interval, waiting)
                else {
                    return;
                };
                let (counts, traces) = memory.take();
                // Only drains asked for before this take are answered by it.
                (counts, traces, memory.drains_requested)
            };
            if let Err(err) = self.flush(counts, traces) {
                tracing::debug!(kind = ?err.kind(), "usage not flushed");
            }
            let Ok(mut memory) = self.memory.lock() else {
                return;
            };
            if serving > memory.drains_served {
                memory.drains_served = serving;
                self.drained.notify_all();
                // A later drain or calls made during the flush keep the thread alive.
                memory.running =
                    !memory.is_empty() || memory.drains_requested > memory.drains_served;
                if !memory.running {
                    return;
                }
            }
        }
    }

    fn flush(&self, counts: Counts, mut traces: Vec<Trace>) -> io::Result<()> {
        let settings = config::settings(&self.root)?;
        if !counts.is_empty() || !traces.is_empty() {
            state::prepare(&self.root)?;
            // Counts and daily activity survive a damaged identity file.
            match state::Identity::load(&self.root) {
                Ok(identity) => {
                    for trace in &mut traces {
                        let own = trace.event.box_ref.take();
                        trace.event.box_ref =
                            own.map(|id| identity.reference("client", &id.to_string()));
                    }
                }
                Err(err) => {
                    tracing::debug!(kind = ?err.kind(), "traces not flushed");
                    traces.clear();
                }
            }
            Spool::new(&self.root, settings.endpoint.as_str()).write(&counts, &traces)?;
        }
        if cfg!(test) {
            return Ok(());
        }
        upload::run(&self.root, &settings)
    }

    /// Ask the thread to flush now and wait until it has, or until `deadline`.
    pub fn drain(&self, deadline: Instant) {
        let Some((mut memory, mine)) = self.request() else {
            return;
        };
        while memory.drains_served < mine {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let Ok((guard, _)) = self.drained.wait_timeout(memory, left) else {
                return;
            };
            memory = guard;
        }
    }

    #[cfg(test)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A recorder as a forked child sees the one it inherited.
    #[cfg(test)]
    pub fn inherited(root: &Path) -> Arc<Self> {
        let mut recorder = Self::new(root, FLUSH_INTERVAL);
        let own = Arc::get_mut(&mut recorder).unwrap();
        own.owner = std::process::id().wrapping_add(1);
        *own.clients.get_mut() = 1;
        recorder
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{ENDPOINT, Kind, Sdk, usage::counts::Backend};
    use uuid::Uuid;

    fn record(recorder: &Arc<Recorder>, keys: &[&str], events: usize) {
        let context = Context::new(Sdk::Rust, Backend::Local).unwrap();
        let now = Utc::now();
        let events = (0..events)
            .map(|_| Event::new(Kind::Create, Uuid::new_v4(), now))
            .collect();
        recorder.record(
            &context,
            &Target::current(),
            &Slots::resolve(keys).unwrap(),
            events,
            now,
        );
    }

    fn spool(recorder: &Recorder) -> Spool {
        Spool::new(recorder.root(), ENDPOINT)
    }

    fn drain(recorder: &Recorder) {
        recorder.drain(Instant::now() + SHUTDOWN_WAIT);
    }

    #[test]
    fn a_call_only_writes_memory_and_a_drain_flushes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let recorder = Recorder::new(&root, FLUSH_INTERVAL);
        for _ in 0..3 {
            record(&recorder, &["box.create"], 1);
        }
        assert!(!root.exists());
        drain(&recorder);
        let flushed = spool(&recorder).flushed();
        assert_eq!(flushed.counts.counts[0].counts["box.create"], 3);
        assert_eq!(flushed.counts.active.len(), 1);
        assert_eq!(flushed.traces.len(), 3);
        // The thread ended with nothing left, and the next call starts another.
        assert!(!recorder.memory.lock().unwrap().running);
        record(&recorder, &["box.create"], 0);
        drain(&recorder);
        assert_eq!(
            spool(&recorder).flushed().counts.counts[0].counts["box.create"],
            4
        );
    }

    #[test]
    fn the_timer_flushes_without_a_drain() {
        let tmp = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(&tmp.path().join("state"), Duration::from_millis(20));
        record(&recorder, &["box.list"], 0);
        let started = Instant::now();
        while spool(&recorder).flushed().counts.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        drain(&recorder);
    }

    #[test]
    fn a_full_trace_queue_drops_the_overflow_without_an_early_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(&tmp.path().join("state"), FLUSH_INTERVAL);
        let context = Context::new(Sdk::Rust, Backend::Local).unwrap();
        let line = serde_json::to_vec(&Trace {
            context,
            event: Event::new(Kind::Create, Uuid::new_v4(), Utc::now()),
        })
        .unwrap()
        .len()
            + 1;
        let fits = (LIMIT - 1) / line;
        // One call past the limit: its count is kept and its event is dropped.
        record(&recorder, &["box.create"], fits + 1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!recorder.root.join("spool").exists(), "flushed early");
        drain(&recorder);
        let flushed = spool(&recorder).flushed();
        assert_eq!(flushed.traces.len(), fits);
        assert_eq!(flushed.counts.counts[0].counts["box.create"], 1);
    }

    #[test]
    fn an_invalid_config_at_the_flush_stores_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let recorder = Recorder::new(&root, FLUSH_INTERVAL);
        record(&recorder, &["box.create"], 1);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.json"), br#"{"enabled":false}"#).unwrap();
        drain(&recorder);
        assert!(!root.join("spool").exists());
        assert!(!root.join("identity.json").exists());
    }

    #[test]
    fn a_damaged_identity_keeps_counts_and_daily_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        state::prepare(&root).unwrap();
        std::fs::write(root.join("identity.json"), b"corrupt").unwrap();
        let recorder = Recorder::new(&root, FLUSH_INTERVAL);
        record(&recorder, &["box.start"], 1);
        drain(&recorder);
        let flushed = spool(&recorder).flushed();
        assert_eq!(flushed.counts.counts[0].counts["box.start"], 1);
        assert_eq!(flushed.counts.active.len(), 1);
        assert!(flushed.traces.is_empty());
    }

    #[test]
    fn concurrent_calls_keep_every_count_and_event() {
        const THREADS: usize = 20;
        const CALLS: usize = 50;
        let tmp = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(&tmp.path().join("state"), FLUSH_INTERVAL);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for _ in 0..CALLS {
                        record(&recorder, &["box.create"], 1);
                    }
                });
            }
        });
        drain(&recorder);
        let flushed = spool(&recorder).flushed();
        assert_eq!(
            flushed.counts.counts[0].counts["box.create"],
            (THREADS * CALLS) as u64
        );
        assert_eq!(flushed.traces.len(), THREADS * CALLS);
    }

    #[test]
    fn a_drain_during_a_flush_still_flushes_later_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let recorder = Recorder::new(&root, Duration::from_millis(10));
        state::prepare(&root).unwrap();
        // Stall the timer flush inside its file work.
        let holder = state::open_private(&root.join("spool.lock")).unwrap();
        holder.lock().unwrap();
        record(&recorder, &["box.create"], 0);
        let started = Instant::now();
        while !recorder.memory.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
        record(&recorder, &["box.create"], 0);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| drain(&recorder));
            std::thread::sleep(Duration::from_millis(50));
            holder.unlock().unwrap();
            waiter.join().unwrap();
        });
        assert_eq!(
            spool(&recorder).flushed().counts.counts[0].counts["box.create"],
            2
        );
    }

    #[test]
    fn a_closing_client_asks_for_a_flush_without_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let recorder = Recorder::new(&root, FLUSH_INTERVAL);
        recorder.clients.store(1, Ordering::Relaxed);
        state::prepare(&root).unwrap();
        // Stall the flush inside its file work, as a slow disk or upload would.
        let holder = state::open_private(&root.join("spool.lock")).unwrap();
        holder.lock().unwrap();
        record(&recorder, &["box.create"], 0);
        let started = Instant::now();
        recorder.leave();
        assert!(started.elapsed() < Duration::from_secs(1));
        // The flush it asked for is under way: memory was taken.
        while !recorder.memory.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
        holder.unlock().unwrap();
        drain(&recorder);
        assert_eq!(
            spool(&recorder).flushed().counts.counts[0].counts["box.create"],
            1
        );
    }

    #[test]
    fn the_first_clients_of_a_process_wait_for_the_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        REGISTRY_OWNER.store(0, Ordering::Relaxed);
        // Another thread is registering the first client of this process.
        let held = RECORDERS.lock().unwrap();
        std::thread::scope(|scope| {
            let second = scope.spawn(|| Recorder::shared(&root).is_some());
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
            assert!(second.join().unwrap(), "the second client records nothing");
        });
    }

    #[test]
    fn a_forked_child_neither_records_nor_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(&tmp.path().join("state"), FLUSH_INTERVAL);
        record(&recorder, &["box.create"], 1);
        // Hold the memory lock across the fork, as another thread could.
        let held = recorder.memory.lock().unwrap();
        // SAFETY: the child only calls the code under test and `_exit`.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            record(&recorder, &["box.create"], 1);
            recorder.drain(Instant::now() + SHUTDOWN_WAIT);
            recorder.leave();
            // SAFETY: leave without running the parent's exit hooks.
            unsafe { libc::_exit(0) };
        }
        drop(held);
        let started = Instant::now();
        let mut status = 0;
        loop {
            // SAFETY: `status` is a valid out pointer for this child.
            let done = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if done == pid {
                break;
            }
            if started.elapsed() > Duration::from_secs(5) {
                // SAFETY: the child is ours and still running.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                panic!("the forked child waited on the parent's recorder");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        drain(&recorder);
        assert_eq!(
            spool(&recorder).flushed().counts.counts[0].counts["box.create"],
            1
        );
    }
}
