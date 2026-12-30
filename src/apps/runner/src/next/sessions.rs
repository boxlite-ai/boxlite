//! A guest reader belongs to a run. WebSockets borrow it one at a time.
use super::*;
use boxlite::litebox::{RunControl, RunEvent, RunSession};
use futures::StreamExt;
use std::collections::VecDeque;
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    time::{Instant, timeout},
};

#[cfg(test)]
mod tests;
mod websocket;

const GRACE: Duration = Duration::from_secs(300);
const TAIL: usize = 256 << 10;
// Reserve both full tails before launching. A short command only needs
// its allocated buffers and a small per-entry charge after it exits.
const ENTRY: usize = 4 << 10;
const RESERVATION: usize = ENTRY + 2 * TAIL;
type ResultOf<T> = Result<T, &'static str>;

pub(super) struct Budget(Arc<Semaphore>);

impl Budget {
    pub(super) fn new() -> Self {
        Self(Arc::new(Semaphore::new(512 * RESERVATION)))
    }

    pub(super) fn reserve(&self) -> ResultOf<OwnedSemaphorePermit> {
        self.acquire(RESERVATION)
    }

    fn acquire(&self, size: usize) -> ResultOf<OwnedSemaphorePermit> {
        self.0
            .clone()
            .try_acquire_many_owned(size as u32)
            .map_err(|_| "resource_exhausted")
    }
}

/// Allocated on the first session request for a verified Box run.
#[derive(Default)]
pub(super) struct Registry {
    pub(super) end: CancellationToken,
    entries: Mutex<HashMap<String, Arc<Process>>>,
    discovery: tokio::sync::Mutex<()>,
    launches: Arc<tokio::sync::RwLock<()>>,
}

impl Registry {
    // Launches can run concurrently. Keep the guard until the guest's
    // Started frame and the Runner's session entry agree.
    pub(super) async fn launching(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.launches.clone().read_owned().await
    }

    fn find(&self, id: &str) -> Option<Arc<Process>> {
        let entries = self.entries.lock().unwrap();
        if id.is_empty() {
            entries.values().find(|p| p.main).cloned()
        } else {
            entries.get(id).cloned()
        }
    }

    fn remove(&self, process: &Arc<Process>) {
        let mut entries = self.entries.lock().unwrap();
        if entries
            .get(&process.id)
            .is_some_and(|p| Arc::ptr_eq(p, process))
        {
            entries.remove(&process.id);
        }
    }

    async fn retain_exit(&self, process: &Arc<Process>) {
        tokio::select! {
            _ = tokio::time::sleep(GRACE) => {}
            _ = process.evicted.cancelled() => {}
        }
        self.remove(process);
    }
}

#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    start: u64,
}
impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        let skip = (self.bytes.len() + bytes.len()).saturating_sub(TAIL);
        self.start += skip as u64;
        let discard = skip.min(self.bytes.len());
        self.bytes.drain(..discard);
        let keep = &bytes[skip - discard..];
        let needed = self.bytes.len() + keep.len();
        if needed > self.bytes.capacity() {
            self.bytes
                .reserve_exact(needed.next_power_of_two() - self.bytes.len());
        }
        self.bytes.extend(keep);
    }

    fn read(&self, cursor: &mut u64, channel: u8) -> ResultOf<Option<Vec<u8>>> {
        let offset = cursor.checked_sub(self.start).ok_or("slow reader")? as usize;
        if offset == self.bytes.len() {
            return Ok(None);
        }
        let end = (offset + 16384).min(self.bytes.len());
        let mut frame = Vec::with_capacity(end - offset + 1);
        frame.push(channel);
        frame.extend(self.bytes.range(offset..end));
        *cursor += (end - offset) as u64;
        Ok(Some(frame))
    }
}

struct History {
    tails: Option<OwnedSemaphorePermit>,
    streams: [Tail; 2],
    exit: Option<i32>,
    lost: bool,
    detached: Option<Instant>,
    reaping: bool,
    killing: bool,
    next_signal: i32,
    eof: bool,
    input_error: bool,
}

impl History {
    fn release_unused(&mut self) {
        if let Some(permit) = &mut self.tails {
            let used: usize = self.streams.iter().map(|s| s.bytes.capacity()).sum();
            drop(permit.split(permit.num_permits().saturating_sub(used)));
        }
    }
}

pub(super) struct Process {
    _entry: OwnedSemaphorePermit,
    id: String,
    main: bool,
    tty: bool,
    control: Arc<dyn RunControl>,
    input: mpsc::Sender<Option<Vec<u8>>>,
    history: Mutex<History>,
    changed: Notify,
    evicted: CancellationToken,
}

struct Reader {
    process: Arc<Process>,
    cursors: [u64; 2],
    next: usize,
}

// Explicit DELETE and attach compete under the same lock. Cancelling
// an unconfirmed DELETE must not permanently block a surviving process.
struct PendingKill<'a>(&'a Process);

impl Drop for PendingKill<'_> {
    fn drop(&mut self) {
        self.0.history.lock().unwrap().killing = false;
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut history = self.process.history.lock().unwrap();
        history.detached = Some(Instant::now());
    }
}

impl Process {
    fn new(
        id: String,
        main: bool,
        tty: bool,
        control: Arc<dyn RunControl>,
        input: mpsc::Sender<Option<Vec<u8>>>,
        mut capacity: OwnedSemaphorePermit,
    ) -> Self {
        let tails = capacity.split(2 * TAIL);
        Self {
            _entry: capacity,
            id,
            main,
            tty,
            control,
            input,
            history: Mutex::new(History {
                tails,
                streams: Default::default(),
                exit: None,
                lost: false,
                detached: Some(Instant::now()),
                reaping: false,
                killing: false,
                next_signal: 1,
                eof: false,
                input_error: false,
            }),
            changed: Notify::new(),
            evicted: CancellationToken::new(),
        }
    }

    async fn apply(control: &dyn RunControl, tty: bool, action: SessionAction) -> ResultOf<()> {
        match action {
            SessionAction::Kill(()) => control.signal(9).await,
            SessionAction::Signal(sig @ (1 | 2 | 3 | 6 | 10 | 12 | 15 | 28)) => {
                control.signal(sig).await
            }
            SessionAction::Resize(TerminalSize { rows, cols })
                if tty && (1..=65535).contains(&rows) && (1..=65535).contains(&cols) =>
            {
                control.resize(rows, cols).await
            }
            _ => return Err("invalid_argument"),
        }
        .map_err(exec::classify)
    }

    async fn control(&self, action: SessionAction) -> ResultOf<Option<i32>> {
        let kill = {
            let mut history = self.history.lock().unwrap();
            if self.evicted.is_cancelled() {
                return Err("not_found");
            }
            if history.lost {
                return Err("upstream_unavailable");
            }
            if matches!(action, SessionAction::Status(())) {
                return Ok(history.exit);
            }
            if history.killing || history.reaping {
                return Err("invalid_state");
            }
            if matches!(action, SessionAction::Kill(())) {
                if history.exit.is_some() {
                    self.evicted.cancel();
                    return Ok(None);
                }
                history.killing = true;
                Some(PendingKill(self))
            } else if history.exit.is_some() {
                return Err("invalid_state");
            } else {
                None
            }
        };
        Self::apply(self.control.as_ref(), self.tty, action).await?;
        if kill.is_some() {
            // Hide the handle immediately. Keep draining the original reader
            // to deliver the guest's actual exit to any connected client.
            self.evicted.cancel();
        }
        Ok(None)
    }

    fn claim(self: &Arc<Self>) -> ResultOf<Reader> {
        let mut history = self.history.lock().unwrap();
        if self.evicted.is_cancelled() {
            return Err("not_found");
        }
        if history.lost {
            return Err("upstream_unavailable");
        }
        if history.detached.is_none() || history.reaping || history.killing {
            return Err("invalid_state");
        }
        history.detached = None;
        history.next_signal = 1;
        Ok(Reader {
            process: self.clone(),
            cursors: history.streams.each_ref().map(|s| s.start),
            next: 0,
        })
    }

    // Only a claimed reader may take the guest's output. A control-only
    // recovery pays for an entry until the first successful attach.
    async fn open_output(&self, budget: &Budget) -> ResultOf<()> {
        {
            let history = self.history.lock().unwrap();
            if history.tails.is_some() || history.exit.is_some() {
                return Ok(());
            }
        }
        let tails = budget.acquire(2 * TAIL)?;
        self.control.open_output().await.map_err(|err| match err {
            boxlite::BoxliteError::AlreadyExists(_) => "invalid_state",
            _ => exec::classify(err),
        })?;
        let mut history = self.history.lock().unwrap();
        history.tails = Some(tails);
        if history.exit.is_some() {
            history.release_unused();
        }
        Ok(())
    }

    async fn reap(&self) {
        let limit = Instant::now() + Duration::from_secs(24 * 3600);
        let tick = Duration::from_secs(30);
        loop {
            tokio::time::sleep(tick).await;
            let signal = {
                let mut history = self.history.lock().unwrap();
                if history.killing || self.evicted.is_cancelled() {
                    continue;
                }
                let grace = if history.next_signal == 1 {
                    GRACE
                } else {
                    tick
                };
                if Instant::now() >= limit {
                    history.next_signal = 9;
                } else if !history.detached.is_some_and(|at| at.elapsed() >= grace) {
                    continue;
                }
                // Reconnect can win before HUP or between escalation steps.
                // It must not race an in-flight signal or a committed kill.
                history.reaping = true;
                history.next_signal
            };
            let _ = timeout(Duration::from_secs(10), self.control.signal(signal)).await;
            let mut history = self.history.lock().unwrap();
            history.reaping = signal == 9;
            history.next_signal = if signal == 1 { 15 } else { 9 };
        }
    }

    async fn drain(
        &self,
        mut events: futures::stream::BoxStream<'static, boxlite::BoxliteResult<RunEvent>>,
    ) -> bool {
        while let Some(Ok(event)) = events.next().await {
            let mut history = self.history.lock().unwrap();
            match event {
                RunEvent::Stdout(bytes) => history.streams[0].push(&bytes),
                RunEvent::Stderr(bytes) => history.streams[1].push(&bytes),
                RunEvent::InputError => history.input_error = true,
                RunEvent::Exit(code) => {
                    history.exit = Some(code);
                    history.reaping = false;
                    history.release_unused();
                }
            }
            self.changed.notify_one();
            if history.exit.is_some() {
                return true;
            }
        }
        self.history.lock().unwrap().lost = true;
        self.changed.notify_one();
        false
    }
}

impl State {
    pub(super) fn register_session(
        self: &Arc<Self>,
        r: &ExecRequest,
        registry: Arc<Registry>,
        session: RunSession,
        capacity: OwnedSemaphorePermit,
        active: Option<Access<'static>>,
    ) -> ResultOf<Arc<Process>> {
        let process = Arc::new(Process::new(
            session.info.execution_id,
            session.info.is_main_session,
            session.info.tty,
            session.control,
            session.input,
            capacity,
        ));
        if !rpc::identifier(&process.id) || registry.end.is_cancelled() {
            return Err("invalid_state");
        }
        {
            let mut entries = registry.entries.lock().unwrap();
            if entries.contains_key(&process.id) {
                return Err("invalid_state");
            }
            entries.insert(process.id.clone(), process.clone());
        }
        let state = self.clone();
        let entry = process.clone();
        let (name, epoch) = (r.box_id.clone(), r.run_epoch);
        self.tasks.spawn(async move {
            let finished = tokio::select! {
                _ = registry.end.cancelled() => false,
                _ = state.stop.cancelled() => false,
                done = entry.drain(session.events) => {
                    if !done { state.activity.require_probe(&name, epoch); }
                    done
                }
                _ = entry.reap(), if active.is_some() => unreachable!(),
            };
            drop(active);
            if finished {
                tokio::select! {
                    _ = registry.end.cancelled() => {}
                    _ = state.stop.cancelled() => {}
                    _ = registry.retain_exit(&entry) => return,
                }
            }
            registry.remove(&entry);
        });
        Ok(process)
    }

    pub(super) async fn session_request(
        self: &Arc<Self>,
        mut r: ExecRequest,
    ) -> (ExecResponse, Option<cp_rpc::Upgrade>) {
        let mut reply = ExecResponse {
            request_id: r.request_id.clone(),
            run_epoch: r.run_epoch,
            runner_process_id: self.cfg.registration.runner_process_id.clone(),
            stage: ExecStage::Rejected as i32,
            ..Default::default()
        };
        let request = r.session.take().expect("session request");
        let result = match request.action {
            Some(SessionAction::Attach(_)) => self.open(&r, request).await,
            _ => match self.inspect_or_control(&r, request, &mut reply).await {
                Ok(()) => {
                    reply.stage = ExecStage::Session as i32;
                    return (reply, None);
                }
                Err(error) => Err(error),
            },
        };
        match result {
            Ok((id, upgrade)) => {
                reply.execution_id = id;
                reply.stage = ExecStage::Attached as i32;
                (reply, Some(upgrade))
            }
            Err(code) => {
                reply.error = code.into();
                (reply, None)
            }
        }
    }

    async fn resolve_session(
        self: &Arc<Self>,
        r: &ExecRequest,
        registry: &Arc<Registry>,
        id: &str,
        by: Instant,
    ) -> ResultOf<Arc<Process>> {
        if let Some(process) = registry.find(id) {
            return Ok(process);
        }
        // The main alias and its ID must share the same control handle,
        // waiter and reader. Serialize only first lookups for this run.
        let _guard = registry.discovery.lock().await;
        if let Some(process) = registry.find(id) {
            return Ok(process);
        }
        let capacity = self.session_budget.acquire(ENTRY)?;
        let instance = self.exec_instance(r, by).await?;
        let session = instance
            .recover_session(r.run_epoch, id)
            .await
            .map_err(exec::classify)?;
        if (id.is_empty() && !session.info.is_main_session)
            || (!id.is_empty() && session.info.execution_id != id)
        {
            return Err("not_found");
        }
        if !session.info.is_main_session {
            // The guest can list a process before its Started frame arrives.
            // Let its launcher publish the original stream before adopting it.
            // Never hold the exclusive lock across a guest request.
            drop(registry.launches.write().await);
            if let Some(process) = registry.find(id) {
                return Ok(process);
            }
        }
        self.register_session(r, registry.clone(), session, capacity, None)
    }

    async fn inspect_or_control(
        self: &Arc<Self>,
        r: &ExecRequest,
        request: SessionRequest,
        reply: &mut ExecResponse,
    ) -> ResultOf<()> {
        use prost::Message;
        let action = request.action.ok_or("invalid_argument")?;
        let list = matches!(action, SessionAction::List(()));
        let id = request.execution_id;
        if r.command.is_some() || (list && !id.is_empty()) || (!list && !rpc::identifier(&id)) {
            return Err("invalid_argument");
        }
        let by = Instant::now()
            + Duration::from_millis(r.accept_until_ms.saturating_sub(now()).min(5000));
        if list {
            self.admit(r, by, || self.activity.observe(r))?;
            let bx = self.exec_instance(r, by).await?;
            let items = bx.inventory(r.run_epoch).await.map_err(exec::classify)?;
            reply.sessions = items
                .into_iter()
                .map(|item| SessionInfo {
                    execution_id: item.execution_id,
                    argv: item.argv,
                    started_at: item.started_at,
                    tty: item.tty,
                    is_main_session: item.is_main_session,
                })
                .collect();
            if reply.encoded_len() > 1 << 20 {
                reply.sessions = vec![];
                return Err("resource_exhausted");
            }
            return Ok(());
        }
        let (_access, registry) = self.admit(r, by, || self.activity.session(r))?;
        let process = self.resolve_session(r, &registry, &id, by).await?;
        reply.execution_id = id;
        reply.exit_code = process.control(action).await?;
        Ok(())
    }

    async fn open(
        self: &Arc<Self>,
        r: &ExecRequest,
        request: SessionRequest,
    ) -> ResultOf<(String, cp_rpc::Upgrade)> {
        let id = request.execution_id;
        let Some(SessionAction::Attach(write)) = request.action else {
            return Err("invalid_argument");
        };
        if r.command.is_some() || (!id.is_empty() && !rpc::identifier(&id)) {
            return Err("invalid_argument");
        }
        let by = Instant::now()
            + Duration::from_millis(r.accept_until_ms.saturating_sub(now()).min(5000));
        let (mut access, registry) = self.admit(r, by, || self.activity.session(r))?;
        let process = self.resolve_session(r, &registry, &id, by).await?;
        let mut reader = process.claim()?;
        process.open_output(&self.session_budget).await?;
        let stop = self.stop.clone();
        let upgrade: cp_rpc::Upgrade = Box::new(move |stream| {
            Box::pin(async move {
                access.reconnect_for(GRACE);
                tokio::select! {
                    _ = stop.cancelled() => {}
                    _ = registry.end.cancelled() => {}
                    _ = reader.serve(stream, write) => {}
                }
            })
        });
        Ok((process.id.clone(), upgrade))
    }
}
