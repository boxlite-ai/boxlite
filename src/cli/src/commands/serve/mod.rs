//! `boxlite serve` — long-running REST API server.
//!
//! Holds a single BoxliteRuntime and exposes the full REST API
//! over HTTP so that `Boxlite.rest()` clients can connect.

mod browser_guard;
mod handlers;
mod types;
mod web_console;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use clap::Args;
use futures::StreamExt;
use tokio::sync::OnceCell;
use tokio::sync::RwLock;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};

use boxlite::runtime::options::{
    InboundNetworkConfig, MountSpec, NetworkMode, OutboundNetworkConfig, VolumeSpec,
};
use boxlite::{
    BoxCommand, BoxInfo, BoxOptions, BoxStatus, BoxliteRuntime, ExecStdin, Execution, LiteBox,
    NetworkSpec, RootfsSpec,
};

use crate::cli::GlobalFlags;
use crate::defaults::{LOCAL_SERVE_HOST, LOCAL_SERVE_PORT};

use self::types::{
    BoxResponse, CreateBoxRequest, ErrorBody, ErrorDetail, ExecRequest, NetworkInfoResponse,
};

fn parse_api_key(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        Err("API key must not be empty".to_string())
    } else {
        Ok(raw.to_string())
    }
}

// ============================================================================
// CLI Args
// ============================================================================

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Port to listen on. Defaults to `LOCAL_SERVE_PORT`.
    #[arg(long, default_value_t = LOCAL_SERVE_PORT)]
    pub port: u16,

    /// Host/address to bind to. Defaults to `LOCAL_SERVE_HOST`.
    #[arg(long, default_value_t = LOCAL_SERVE_HOST.to_string())]
    pub host: String,

    /// Require a matching bearer token or console session for API requests.
    /// `GET /v1/config`, the console page, its assets and sign-in stay public.
    /// Without a key, local requests need no credentials.
    #[arg(
        long,
        env = "BOXLITE_SERVE_API_KEY",
        hide_env_values = true,
        value_parser = parse_api_key
    )]
    pub api_key: Option<String>,

    /// Extra name the `Host` header may carry while the server is bound to
    /// loopback (repeatable), for a reverse proxy that forwards its own name.
    /// `localhost`, `127.0.0.1` and `[::1]` are always accepted; any other
    /// name is refused so a DNS-rebinding web page cannot reach the API.
    #[arg(long = "allowed-host", value_name = "HOST")]
    pub allowed_hosts: Vec<String>,
}

// ============================================================================
// Shared State
// ============================================================================

struct AppState {
    runtime: BoxliteRuntime,
    /// Cached box handles (box_id -> Arc<LiteBox>).
    boxes: RwLock<HashMap<String, Arc<LiteBox>>>,
    /// Active executions (execution_id -> ActiveExecution). Holds an
    /// `Arc` so attach sessions can drop the map lock before doing
    /// long-running WS pumping while keeping the exec alive.
    executions: RwLock<HashMap<String, Arc<ActiveExecution>>>,
    /// Optional expected API key (`--api-key` / `$BOXLITE_SERVE_API_KEY`).
    /// `None` ⇒ permissive (no auth enforced).
    api_key: Option<String>,
    /// Lifecycle deadlines (in seconds) and synchronous execution activity per box.
    ///
    /// Held here rather than in `BoxOptions` because the engine accepts neither
    /// on a local runtime, which is what `serve` drives:
    ///
    /// - `auto_stop` is refused outright — `reject_local_unsupported_options`
    ///   (`runtime/rt_impl.rs:1743`) returns Unsupported, because a local
    ///   runtime has no sweeper of its own.
    /// - `auto_delete` is accepted but means something else: `removes_on_stop()`
    ///   is `effective_auto_delete() > 0`, so passing a deadline through makes
    ///   the engine delete the box the instant it stops — the opposite of
    ///   waiting — and forces it non-detached.
    ///
    /// `serve` is the sweeper, so it keeps the policy and acts on it.
    ///
    /// In memory only: a restart forgets every deadline, and a box created
    /// before it is never swept.
    lifecycle: RwLock<HashMap<String, BoxLifecycle>>,
    /// Last observed user activity per box, for AutoStop.
    ///
    /// `serve` holds the `$BOXLITE_HOME` lock for its whole life, so nothing
    /// else can touch these boxes while it runs and this map is a complete
    /// record. A box it has not seen is seeded at the current tick rather than
    /// measured against `BoxInfo.last_updated`, which tracks state transitions
    /// and would report a long-running busy box as idle since boot.
    last_activity: RwLock<HashMap<String, Instant>>,
    /// Recovered exit status, scoped by canonical box ID and retained for the
    /// same grace period as executions whose output this server owns.
    recovered_terminals: RwLock<HashMap<TerminalKey, TerminalSlot>>,
    /// Signed-in browsers of the web console, which present a session cookie
    /// instead of the API key. Empty unless `--api-key` is set.
    browser_sessions: web_console::BrowserSessions,
}

/// Scope of a terminal record: the box a client addresses plus the execution.
type TerminalKey = (String, String);

/// One recovered session's terminal status, shared between its watcher and the
/// status handler. Unset means the watcher is still waiting.
type TerminalSlot = Arc<OnceCell<RecoveredTerminal>>;

/// A recovered wait outcome. Transport failures are not process exits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::commands::serve) struct RecoveredTerminal {
    pub(in crate::commands::serve) exit_code: Option<i32>,
    pub(in crate::commands::serve) error: Option<String>,
    recorded_at: Instant,
}

/// The deadlines `serve` enforces for one box. `0` disables either.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::commands::serve) struct LifecyclePolicy {
    pub auto_stop: u32,
    pub auto_delete: u32,
}

impl LifecyclePolicy {
    fn is_empty(&self) -> bool {
        self.auto_stop == 0 && self.auto_delete == 0
    }
}

#[derive(Default)]
struct BoxLifecycle {
    policy: LifecyclePolicy,
    sync_exec: Arc<std::sync::Mutex<SyncExecActivity>>,
}

#[derive(Default)]
struct SyncExecActivity {
    in_flight: usize,
    last_activity: Option<Instant>,
}

impl SyncExecActivity {
    /// Fold completion into the idle clock, or exempt the box while busy.
    fn idle_time(&self, idle: std::time::Duration, now: Instant) -> Option<std::time::Duration> {
        if self.in_flight != 0 {
            return None;
        }
        Some(match self.last_activity {
            Some(last) => idle.min(now.saturating_duration_since(last)),
            None => idle,
        })
    }
}

struct SyncExecGuard(Arc<std::sync::Mutex<SyncExecActivity>>);

impl Drop for SyncExecGuard {
    fn drop(&mut self) {
        let mut activity = self.0.lock().unwrap();
        activity.in_flight -= 1;
        activity.last_activity = Some(Instant::now());
    }
}

impl AppState {
    async fn track_sync_exec(&self, box_id: &str) -> SyncExecGuard {
        let mut lifecycle = self.lifecycle.write().await;
        let activity = &lifecycle.entry(box_id.to_owned()).or_default().sync_exec;
        activity.lock().unwrap().in_flight += 1;
        SyncExecGuard(Arc::clone(activity))
    }

    /// Start one wait observer without claiming an output reader.
    pub(in crate::commands::serve) async fn watch_recovered(
        &self,
        box_id: &str,
        exec_id: &str,
        execution: boxlite::Execution,
    ) {
        let key = (box_id.to_string(), exec_id.to_string());
        let slot = {
            let mut terminals = self.recovered_terminals.write().await;
            if terminals.contains_key(&key) {
                return;
            }
            let slot = Arc::new(OnceCell::new());
            terminals.insert(key, Arc::clone(&slot));
            slot
        };
        tokio::spawn(async move {
            let terminal = match execution.wait().await {
                Ok(result) => RecoveredTerminal {
                    exit_code: Some(result.code()),
                    error: None,
                    recorded_at: Instant::now(),
                },
                Err(error) => RecoveredTerminal {
                    exit_code: None,
                    error: Some(error.to_string()),
                    recorded_at: Instant::now(),
                },
            };
            let _ = slot.set(terminal);
        });
    }

    /// The terminal status of a previously recovered execution, if it ended.
    pub(in crate::commands::serve) async fn recovered_terminal(
        &self,
        box_id: &str,
        exec_id: &str,
    ) -> Option<RecoveredTerminal> {
        let terminals = self.recovered_terminals.read().await;
        terminals
            .get(&(box_id.to_string(), exec_id.to_string()))
            .and_then(|slot| slot.get().cloned())
    }

    /// A new box lifecycle must not reuse the previous main session's status
    /// or output reader: its execution ID is the persistent container ID.
    async fn forget_recovered(&self, box_id: &str) {
        self.recovered_terminals
            .write()
            .await
            .retain(|(owner, _), _| owner != box_id);
        self.executions
            .write()
            .await
            .retain(|_, active| active.box_id() != box_id);
    }

    /// Remember a box's deadlines without disturbing its in-flight executions.
    pub(in crate::commands::serve) async fn set_lifecycle(
        &self,
        box_id: &str,
        policy: LifecyclePolicy,
    ) {
        if policy.is_empty() {
            return;
        }
        self.lifecycle
            .write()
            .await
            .entry(box_id.to_owned())
            .or_default()
            .policy = policy;
    }

    /// The box's deadlines, or an all-zero policy when it has none.
    pub(in crate::commands::serve) async fn lifecycle_of(&self, box_id: &str) -> LifecyclePolicy {
        self.lifecycle
            .read()
            .await
            .get(box_id)
            .map(|entry| entry.policy)
            .unwrap_or_default()
    }

    /// Render a box for the wire, with the deadlines this server holds.
    ///
    /// The single place a `BoxResponse` is built, because `BoxInfo` cannot
    /// carry these two fields here: `build_box_options` withholds both from the
    /// runtime, so `BoxInfo` reports the zeroes it was handed. Reading them off
    /// `info` would answer with no deadline on a box the sweep is enforcing one
    /// for. A box with no stored policy reports none, so a clone or an import
    /// does not inherit the deadline of the box it came from.
    pub(in crate::commands::serve) async fn box_response(&self, info: &BoxInfo) -> BoxResponse {
        let mut resp = box_info_to_response(info);
        // `auto_resume` is not overlaid: it *is* forwarded to the runtime, so
        // `info` already carries the caller's value back.
        let policy = self.lifecycle_of(info.id.as_ref()).await;
        resp.auto_stop = policy.auto_stop;
        resp.auto_delete = policy.auto_delete;
        resp
    }

    /// Mark a box as used right now, resetting its AutoStop window.
    ///
    /// Synchronous execution completion also updates the canonical clock in
    /// `SyncExecActivity`, so cancellation can refresh it without awaiting.
    pub(in crate::commands::serve) async fn record_box_activity(&self, box_id: &str) {
        self.last_activity
            .write()
            .await
            .insert(box_id.to_string(), Instant::now());
    }

    /// Forget everything held about a box that is gone.
    ///
    /// Without this both maps grow for the life of the process, one entry per
    /// box ever deleted.
    pub(in crate::commands::serve) async fn forget_box(&self, box_id: &str) {
        self.lifecycle.write().await.remove(box_id);
        self.last_activity.write().await.remove(box_id);
        self.forget_recovered(box_id).await;
    }

    /// Drop idle clocks for spellings that name no box.
    ///
    /// `forget_box` covers boxes this server deleted, but not ids that were
    /// never boxes: `record_activity` stamps the clock straight off the request
    /// path, before any handler can reject an unknown id, so a client looping
    /// over made-up ids would otherwise grow the map for the life of the
    /// process — and `serve` binds `0.0.0.0` and may run with no API key.
    ///
    /// Only `last_activity` is pruned. It is the map unauthenticated input can
    /// grow, and re-seeding a live box costs nothing but a fresh window. The
    /// `lifecycle` map is written only with a resolved, canonical
    /// id, so pruning it would buy nothing and would race: a box created after
    /// the caller's `list_info` snapshot would have its deadline dropped and
    /// never re-added.
    pub(in crate::commands::serve) async fn retain_known_boxes(
        &self,
        live: &[(String, Option<String>)],
    ) {
        self.last_activity
            .write()
            .await
            .retain(|spelling, _| box_named_by(spelling, live).is_some());
    }
}

/// Which stdio session an [`ActiveExecution`] fronts.
///
/// Both kinds live in the same `executions` registry, keyed by execution
/// id — but only an exec session can be *addressed* by that id: the main
/// session's id is the container id, which the guest assigns and `BoxInfo`
/// does not carry, so a client on `/boxes/{id}/attach` can only name the
/// box. Marking the kind at insert time is what lets `find_main_session`
/// recognize an already-open main session from the box id alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::commands::serve) enum SessionKind {
    /// A tenant exec — `POST /boxes/{box_id}/exec`.
    Exec,
    /// The box's main command session: the container's init (docker
    /// semantics — `run IMAGE COMMAND` runs COMMAND *as* init). The guest
    /// registers it under `execution_id == container_id`.
    Main,
}

/// Response header on the `/boxes/{box_id}/attach` upgrade carrying the
/// main session's execution id (the container id).
///
/// The client cannot know that id up front, but it needs one for every
/// *other* thing an `Execution` does — signal, resize, kill, status probe,
/// reconnect — all of which are addressed by execution id. Handing it back
/// on the 101 makes the main session an ordinary session from that point
/// on: no parallel control path, no second-class `Execution`. The client
/// half of this contract is `RestBox::attach` in
/// `src/boxlite/src/rest/litebox.rs`, which pins the same header name.
pub(in crate::commands::serve) const MAIN_SESSION_ID_HEADER: &str = "x-boxlite-execution-id";

/// Server-side state for one execution. The underlying `Execution`'s
/// stdout/stderr are consumed once at creation and tee'd into broadcast
/// channels so any number of attach sessions (over time) can subscribe.
/// The `Execution` itself is kept in the map so `wait()`, `kill()`,
/// `signal()`, `resize_tty()` and reattach all work.
pub(in crate::commands::serve) struct ActiveExecution {
    box_id: String,
    kind: SessionKind,
    execution: Execution,
    /// Stdin sink owned by the WS `/attach` session.
    stdin: tokio::sync::Mutex<Option<ExecStdin>>,
    /// Backlog-aware broadcast tees. Late subscribers see the backlog
    /// snapshot on subscribe, then live data — matching the Go runner's
    /// streamBus pattern.
    stdout_bus: Arc<BacklogBroadcast>,
    stderr_bus: Arc<BacklogBroadcast>,
    /// Single-attach + reaper state, all under one Mutex.
    attach: tokio::sync::Mutex<AttachState>,
    /// Whether the exec has been seen to complete (Done fired). Set by
    /// the wait task; checked by the reaper to skip already-exited execs.
    done: std::sync::atomic::AtomicBool,
    /// Watch-channel mirror of `done` for async observers. The wait task
    /// flips this to `true` after `Execution::wait()` returns; SSE and WS
    /// handlers `select!` on `done_rx.changed()` so they break out of their
    /// loops the instant the process completes (rather than waiting for the
    /// broadcast channel's receivers to see `Closed`, which they never do
    /// because `ActiveExecution` owns the master Senders for its lifetime).
    /// Pattern: Vector `RepairState` watch::channel<EnumState>
    /// (src/sinks/redis/sink.rs:130-135); ours is binary so bool suffices.
    done_tx: tokio::sync::watch::Sender<bool>,
    /// Final exit code, populated once Done fires. Read by the WS attach
    /// handler to send the `{"type":"exit", "exit_code":N}` text frame.
    exit_code: std::sync::atomic::AtomicI32,
    /// Stamped when the wait task fires. Used by the retention check so
    /// execs that ran longer than `COMPLETED_RETENTION_GRACE` are not
    /// evicted immediately on exit.
    done_at: std::sync::Mutex<Option<Instant>>,
    /// Used by the reaper to enforce the 24 h hard cap.
    created_at: Instant,
}

struct AttachState {
    connected: bool,
    /// Wall-clock instant when the single-attach slot last went idle.
    /// Initialized to the exec's creation time so a client that never
    /// calls `/attach` still escalates through SIGHUP→SIGTERM→SIGKILL
    /// at the reconnect_grace boundary. Cleared on successful
    /// `mark_connected()`, re-stamped on `mark_disconnected()`.
    last_disconnect_at: Option<Instant>,
    signaled_hup: bool,
    signaled_term: bool,
    /// Set by the reaper's final escalation (SIGKILL path). Once true,
    /// `mark_connected()` rejects so a late attach can't race the kill.
    reaping_kill: bool,
    /// True while the reaper is delivering a cooperative signal (HUP/TERM).
    /// `mark_connected()` rejects while set, closing the TOCTOU gap between
    /// `try_escalate_*` releasing the lock and `signal()` reaching the
    /// process. Cleared by `finish_escalation()` after delivery.
    escalating: bool,
}

/// Bounded buffer size for the stdout/stderr broadcast channels.
/// 256 chunks at ~4 KB each = ~1 MB of slack for a transiently slow
/// subscriber before it sees `RecvError::Lagged`.
const ATTACH_BROADCAST_CAPACITY: usize = 256;

/// Byte-capped backlog retained for replay on late (re)attach.
/// Matches the Go runner's `streamBusBacklogCap` (256 KiB).
const BACKLOG_BYTE_CAP: usize = 256 * 1024;

/// Broadcast sender with a bounded byte backlog for replay on subscribe.
///
/// Pattern mirrors Go runner's `streamBus` — `send()` appends to a
/// byte-capped backlog AND fans out via broadcast; `subscribe()` replays
/// the backlog snapshot then switches to live broadcast.
struct BacklogBroadcast {
    tx: tokio::sync::broadcast::Sender<Vec<u8>>,
    state: std::sync::Mutex<BacklogState>,
    cap: usize,
}

struct BacklogState {
    backlog: std::collections::VecDeque<Vec<u8>>,
    total_bytes: usize,
}

impl BacklogBroadcast {
    fn new(capacity: usize, backlog_cap: usize) -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(capacity);
        Self {
            tx,
            state: std::sync::Mutex::new(BacklogState {
                backlog: std::collections::VecDeque::new(),
                total_bytes: 0,
            }),
            cap: backlog_cap,
        }
    }

    fn send(&self, data: Vec<u8>) {
        let mut state = self.state.lock().unwrap();
        state.total_bytes += data.len();
        state.backlog.push_back(data.clone());
        // Always retain at least the most recent chunk so a late subscriber
        // sees something, even if a single chunk exceeds the byte cap.
        while state.total_bytes > self.cap && state.backlog.len() > 1 {
            if let Some(old) = state.backlog.pop_front() {
                state.total_bytes -= old.len();
            } else {
                break;
            }
        }
        // Broadcast under the same lock so subscribe() can't snapshot
        // the backlog AND receive the same chunk from the live channel.
        let _ = self.tx.send(data);
    }

    /// Subscribe with atomic backlog replay. The returned receiver
    /// yields the backlog snapshot first, then live broadcasts — no
    /// gap, no interleaving. Both the backlog snapshot and the
    /// broadcast subscribe happen under the state lock, which `send()`
    /// also holds through its `tx.send()`, preventing duplicates.
    fn subscribe(&self) -> BacklogReceiver {
        let state = self.state.lock().unwrap();
        let replay: std::collections::VecDeque<Vec<u8>> = state.backlog.iter().cloned().collect();
        let rx = self.tx.subscribe();
        BacklogReceiver { replay, rx }
    }
}

/// Receiver that yields backlog chunks first, then live broadcast.
/// Created by `BacklogBroadcast::subscribe()`.
struct BacklogReceiver {
    replay: std::collections::VecDeque<Vec<u8>>,
    rx: tokio::sync::broadcast::Receiver<Vec<u8>>,
}

impl BacklogReceiver {
    async fn recv(&mut self) -> Result<Vec<u8>, tokio::sync::broadcast::error::RecvError> {
        if let Some(chunk) = self.replay.pop_front() {
            return Ok(chunk);
        }
        self.rx.recv().await
    }

    fn try_recv(&mut self) -> Result<Vec<u8>, tokio::sync::broadcast::error::TryRecvError> {
        if let Some(chunk) = self.replay.pop_front() {
            return Ok(chunk);
        }
        self.rx.try_recv()
    }
}

impl ActiveExecution {
    fn new(
        box_id: String,
        kind: SessionKind,
        mut execution: Execution,
        stdin: Option<ExecStdin>,
    ) -> Arc<Self> {
        let stdout = execution.stdout();
        let stderr = execution.stderr();

        let stdout_bus = Arc::new(BacklogBroadcast::new(
            ATTACH_BROADCAST_CAPACITY,
            BACKLOG_BYTE_CAP,
        ));
        let stderr_bus = Arc::new(BacklogBroadcast::new(
            ATTACH_BROADCAST_CAPACITY,
            BACKLOG_BYTE_CAP,
        ));
        let (done_tx, _) = tokio::sync::watch::channel(false);

        let now = Instant::now();
        let active = Arc::new(Self {
            box_id,
            kind,
            execution,
            stdin: tokio::sync::Mutex::new(stdin),
            stdout_bus: stdout_bus.clone(),
            stderr_bus: stderr_bus.clone(),
            attach: tokio::sync::Mutex::new(AttachState {
                connected: false,
                last_disconnect_at: Some(now),
                signaled_hup: false,
                signaled_term: false,
                reaping_kill: false,
                escalating: false,
            }),
            done: std::sync::atomic::AtomicBool::new(false),
            done_tx,
            exit_code: std::sync::atomic::AtomicI32::new(-1),
            done_at: std::sync::Mutex::new(None),
            created_at: now,
        });

        // Spawn pumps that read the (single-consumer) Stream half and
        // fan out via the backlog-aware broadcast. Unlike raw broadcast,
        // BacklogBroadcast retains recent output so late subscribers
        // see the backlog on subscribe.
        let stdout_handle = if let Some(mut out) = stdout {
            let bus = stdout_bus;
            Some(tokio::spawn(async move {
                while let Some(line) = out.next().await {
                    bus.send(line.into_bytes());
                }
            }))
        } else {
            None
        };
        let stderr_handle = if let Some(mut err) = stderr {
            let bus = stderr_bus;
            Some(tokio::spawn(async move {
                while let Some(line) = err.next().await {
                    bus.send(line.into_bytes());
                }
            }))
        } else {
            None
        };

        // Wait task: records exit code + flips done. Barriers the pump
        // tasks so all output is broadcast before done_tx fires.
        {
            let active = Arc::clone(&active);
            tokio::spawn(async move {
                if let Ok(result) = active.execution.wait().await {
                    active
                        .exit_code
                        .store(result.exit_code, std::sync::atomic::Ordering::SeqCst);
                }
                if let Some(h) = stdout_handle {
                    let _ = h.await;
                }
                if let Some(h) = stderr_handle {
                    let _ = h.await;
                }
                *active.done_at.lock().unwrap() = Some(Instant::now());
                active.done.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = active.done_tx.send(true);
            });
        }

        active
    }

    pub(in crate::commands::serve) fn box_id(&self) -> &str {
        &self.box_id
    }

    pub(in crate::commands::serve) fn kind(&self) -> SessionKind {
        self.kind
    }

    pub(in crate::commands::serve) fn stdout_bus(&self) -> &BacklogBroadcast {
        &self.stdout_bus
    }

    pub(in crate::commands::serve) fn stderr_bus(&self) -> &BacklogBroadcast {
        &self.stderr_bus
    }

    pub(in crate::commands::serve) fn stdin(&self) -> &tokio::sync::Mutex<Option<ExecStdin>> {
        &self.stdin
    }

    pub(in crate::commands::serve) fn execution(&self) -> &Execution {
        &self.execution
    }

    pub(in crate::commands::serve) fn is_done(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Subscribe to the "process is done" watch channel. Callers select
    /// on `rx.changed()` to wake the instant the wait task fires.
    pub(in crate::commands::serve) fn done_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.done_tx.subscribe()
    }

    pub(in crate::commands::serve) fn exit_code(&self) -> i32 {
        self.exit_code.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(in crate::commands::serve) fn created_at(&self) -> Instant {
        self.created_at
    }

    /// Whether a completed execution should still be retained in the map.
    /// Used by the reaper and tests.
    pub(in crate::commands::serve) fn should_retain(&self, now: Instant) -> bool {
        if !self.is_done() {
            return true;
        }
        let done_at = self.done_at.lock().unwrap();
        match *done_at {
            Some(at) => now.duration_since(at) <= COMPLETED_RETENTION_GRACE,
            None => true,
        }
    }

    /// Attempt to claim the single-attach slot. Returns true on success;
    /// false if another client is already attached OR the reaper has
    /// claimed a terminal kill. Resets escalation flags on success so a
    /// fresh disconnect starts a fresh reap clock.
    pub(in crate::commands::serve) async fn mark_connected(&self) -> bool {
        let mut s = self.attach.lock().await;
        if s.connected || s.reaping_kill || s.escalating {
            return false;
        }
        s.connected = true;
        s.last_disconnect_at = None;
        s.signaled_hup = false;
        s.signaled_term = false;
        true
    }

    pub(in crate::commands::serve) async fn mark_disconnected(&self) {
        let mut s = self.attach.lock().await;
        s.connected = false;
        s.last_disconnect_at = Some(Instant::now());
    }

    /// Set the terminal reaping flag so mark_connected() rejects.
    /// Used by the hard-cap kill path which bypasses the escalation
    /// state machine.
    pub(in crate::commands::serve) async fn mark_reaping_kill(&self) {
        let mut s = self.attach.lock().await;
        s.reaping_kill = true;
    }

    async fn is_reaping_kill(&self) -> bool {
        let s = self.attach.lock().await;
        s.reaping_kill
    }

    /// Reaper: atomically try to escalate to SIGHUP. Sets `escalating`
    /// to block concurrent `mark_connected()` during signal delivery.
    /// Returns `true` if the transition was taken; `false` if skipped.
    async fn try_escalate_hup(&self, now: Instant, reconnect_grace: std::time::Duration) -> bool {
        let mut s = self.attach.lock().await;
        if s.connected || s.signaled_hup || s.reaping_kill || s.escalating {
            return false;
        }
        let Some(disc) = s.last_disconnect_at else {
            return false;
        };
        if now.duration_since(disc) <= reconnect_grace {
            return false;
        }
        s.signaled_hup = true;
        s.escalating = true;
        s.last_disconnect_at = Some(now);
        true
    }

    /// Reaper: atomically try to escalate to SIGTERM.
    async fn try_escalate_term(&self, now: Instant, shutdown_grace: std::time::Duration) -> bool {
        let mut s = self.attach.lock().await;
        if s.connected || !s.signaled_hup || s.signaled_term || s.reaping_kill || s.escalating {
            return false;
        }
        let Some(disc) = s.last_disconnect_at else {
            return false;
        };
        if now.duration_since(disc) <= shutdown_grace {
            return false;
        }
        s.signaled_term = true;
        s.escalating = true;
        s.last_disconnect_at = Some(now);
        true
    }

    /// Reaper: atomically try to escalate to SIGKILL. Once this returns
    /// `true`, `mark_connected()` will reject — the exec is doomed.
    async fn try_escalate_kill(&self, now: Instant, shutdown_grace: std::time::Duration) -> bool {
        let mut s = self.attach.lock().await;
        if s.connected || !s.signaled_term || s.reaping_kill {
            return false;
        }
        let Some(disc) = s.last_disconnect_at else {
            return false;
        };
        if now.duration_since(disc) <= shutdown_grace {
            return false;
        }
        s.reaping_kill = true;
        true
    }

    /// Clear the `escalating` flag after successful signal delivery.
    async fn finish_escalation(&self) {
        let mut s = self.attach.lock().await;
        s.escalating = false;
    }

    /// Atomically mark the exec as doomed AND clear escalating. Used when
    /// signal delivery fails during escalation — ensures no gap between
    /// clearing escalating and setting reaping_kill where mark_connected
    /// could slip through.
    async fn escalation_failed_mark_doomed(&self) {
        let mut s = self.attach.lock().await;
        s.escalating = false;
        s.reaping_kill = true;
    }
}

// ============================================================================
// Phase 5.7 — Orphan reaper
// ============================================================================

const REAPER_TICK: std::time::Duration = std::time::Duration::from_secs(30);
const REAPER_SIGNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Budget for one runtime call on the lifecycle sweep.
///
/// Stopping or removing a box is heavier than signalling an exec, so it gets a
/// wider budget than `REAPER_SIGNAL_TIMEOUT` — but it is still bounded: the
/// sweep shares its task with orphan-exec reaping, so an unbounded await on a
/// wedged microVM would stall that too. A call that times out leaves the
/// deadline unmet and the next tick retries it.
///
/// This bounds each call, not the pass: boxes are swept one at a time, as the
/// orphan reaper walks its own candidates, so a tick can still run long.
const LIFECYCLE_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const DEFAULT_RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(300);
const DEFAULT_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
const DEFAULT_MAX_SESSION_LIFETIME: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
const COMPLETED_RETENTION_GRACE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Minimal duration parser: accepts `<n>s`, `<n>m`, `<n>h`, or a bare
/// integer interpreted as seconds. Mirrors Go's `time.ParseDuration` for
/// the cases we actually use. Returns `fallback` on any error or unset
/// env var, logging a warning so operators don't silently inherit the
/// default.
fn resolve_duration(var: &str, fallback: std::time::Duration) -> std::time::Duration {
    let raw = match std::env::var(var) {
        Ok(s) if !s.is_empty() => s,
        _ => return fallback,
    };
    let parsed = if let Some(rest) = raw.strip_suffix('h') {
        rest.parse::<u64>()
            .ok()
            .map(|n| std::time::Duration::from_secs(n * 3600))
    } else if let Some(rest) = raw.strip_suffix('m') {
        rest.parse::<u64>()
            .ok()
            .map(|n| std::time::Duration::from_secs(n * 60))
    } else if let Some(rest) = raw.strip_suffix('s') {
        rest.parse::<u64>().ok().map(std::time::Duration::from_secs)
    } else {
        raw.parse::<u64>().ok().map(std::time::Duration::from_secs)
    };
    match parsed {
        Some(d) => d,
        None => {
            tracing::warn!(env = var, value = %raw,
                "invalid duration env var (use Ns/Nm/Nh), using default");
            fallback
        }
    }
}

/// What the sweep should do with one box.
#[derive(Debug, PartialEq, Eq)]
enum LifecycleAction {
    Leave,
    Stop,
    Delete,
}

/// Decide one box's fate from its policy and observed clocks alone.
///
/// Split out from the sweep so the rule is testable without a VM, a runtime or
/// a clock. `0` disables either deadline, matching the wire contract.
fn decide_lifecycle(
    status: BoxStatus,
    auto_stop_secs: u32,
    auto_delete_secs: u32,
    idle: std::time::Duration,
    since_stop: std::time::Duration,
) -> LifecycleAction {
    // A running box is stopped once it has been idle for the whole window.
    if status == BoxStatus::Running
        && auto_stop_secs > 0
        && idle >= std::time::Duration::from_secs(u64::from(auto_stop_secs))
    {
        return LifecycleAction::Stop;
    }

    // A box that has come to rest is deleted once it has been at rest for the
    // whole window, measured from that transition rather than from last use: a
    // box that was busy right up to its stop must still age out on schedule.
    //
    // `Failed` counts as at rest — it will never run again on its own, so
    // excluding it would leak exactly the boxes nobody goes back to clean up.
    let at_rest = matches!(status, BoxStatus::Stopped | BoxStatus::Failed);
    if at_rest
        && auto_delete_secs > 0
        && since_stop >= std::time::Duration::from_secs(u64::from(auto_delete_secs))
    {
        return LifecycleAction::Delete;
    }

    LifecycleAction::Leave
}

/// How long a box has been idle, seeding the clock if this `serve` has not seen
/// it before.
///
/// The read guard must be released before the write lock is taken. Holding it
/// across the `.write().await` — which is what a `match` on the guard does,
/// since the scrutinee temporary outlives the arms — self-deadlocks on tokio's
/// `RwLock` and hangs the whole reaper loop, orphan-exec reaping included.
/// The clock is keyed by whatever spelling the caller used, so every stamp that
/// resolves to this box counts and the newest wins. `boxes` is the live set,
/// needed because resolving a prefix depends on what else exists. A box seen for
/// the first time is seeded under its canonical id.
async fn idle_or_seed(
    last_activity: &RwLock<HashMap<String, Instant>>,
    box_id: &str,
    boxes: &[(String, Option<String>)],
    now: Instant,
) -> std::time::Duration {
    let stamped = {
        let clocks = last_activity.read().await;
        clocks
            .iter()
            .filter(|(spelling, _)| box_named_by(spelling, boxes) == Some(box_id))
            .map(|(_, stamped)| *stamped)
            .max()
    };
    match stamped {
        Some(stamped) => now.saturating_duration_since(stamped),
        None => {
            last_activity.write().await.insert(box_id.to_string(), now);
            std::time::Duration::ZERO
        }
    }
}

/// The box a client's spelling resolves to, or `None` if it names none.
///
/// Mirrors `BoxManager::lookup_box` (litebox/manager.rs:102): an exact id, then
/// an exact name, then a prefix — and a prefix matching more than one box
/// resolves to nothing there, so it resolves to nothing here. The empty
/// spelling is the one divergence, rejected here rather than treated as a
/// prefix of everything; `activity_box_id` never yields one.
///
/// Resolving rather than enumerating, because prefixes cannot be listed: there
/// are as many as the id is long. Without this, `boxlite --url … exec 01HJK4`
/// would stamp a key the sweep never reads and its box would be AutoStopped
/// mid-use.
///
/// Rejecting the ambiguous prefix is what keeps that from becoming a lever.
/// `record_activity` stamps the raw path segment before any handler can reject
/// it, and `serve` may run with no API key — so if a one-character prefix
/// counted for every box it matched, `POST /v1/boxes/a/exec` would hold all of
/// them open, and 62 such requests a tick would pin the whole server.
fn box_named_by<'a>(spelling: &str, boxes: &'a [(String, Option<String>)]) -> Option<&'a str> {
    if spelling.is_empty() {
        return None;
    }
    if let Some((id, _)) = boxes.iter().find(|(id, _)| id == spelling) {
        return Some(id);
    }
    if let Some((id, _)) = boxes
        .iter()
        .find(|(_, name)| name.as_deref() == Some(spelling))
    {
        return Some(id);
    }
    let mut prefixed = boxes.iter().filter(|(id, _)| id.starts_with(spelling));
    match (prefixed.next(), prefixed.next()) {
        (Some((id, _)), None) => Some(id),
        _ => None,
    }
}

/// Boxes with work in flight, which AutoStop must not interrupt.
///
/// A tenant exec counts: `record_activity` stamps once per HTTP request, so a
/// long-running `POST /exec` never re-stamps and the box would look idle.
///
/// A `Main` session does not. It is the box's own init, it lives as long as the
/// box runs, and `run_reap_once` never evicts it — so counting it would pin
/// every started box and AutoStop could never fire at all. An idle box whose
/// init is still running is exactly what AutoStop exists to stop; an
/// *interactive* main session is kept alive by its data frames re-stamping the
/// clock instead.
fn busy_box_ids(
    executions: &HashMap<String, Arc<ActiveExecution>>,
) -> std::collections::HashSet<String> {
    executions
        .values()
        .filter(|execution| execution.kind() != SessionKind::Main && !execution.is_done())
        .map(|execution| execution.box_id.clone())
        .collect()
}

/// One lifecycle pass: stop idle boxes, delete boxes that have been at rest
/// long enough. Runs on the same tick as the orphan-exec reaper.
async fn run_lifecycle_once(state: &AppState, now: Instant) {
    let boxes = match tokio::time::timeout(LIFECYCLE_OP_TIMEOUT, state.runtime.list_info()).await {
        Ok(Ok(boxes)) => boxes,
        Ok(Err(error)) => {
            tracing::warn!(%error, "lifecycle sweep could not list boxes");
            return;
        }
        Err(_) => {
            tracing::warn!("lifecycle sweep timed out listing boxes");
            return;
        }
    };

    let busy = busy_box_ids(&*state.executions.read().await);

    // The live set every recorded spelling is resolved against. A client may
    // address a box as its canonical id, its name, or an unambiguous id prefix,
    // and the middleware stamps whichever was written — so `box_named_by`
    // resolves a spelling to the box it names, rather than trying to list a
    // box's spellings, which is impossible for prefixes. Resolving a prefix
    // needs the whole set, since ambiguity is a property of it.
    let live: Vec<(String, Option<String>)> = boxes
        .iter()
        .map(|info| (info.id.to_string(), info.name.clone()))
        .collect();
    state.retain_known_boxes(&live).await;

    let now_utc = chrono::Utc::now();
    for info in boxes {
        let box_id = info.id.to_string();
        // The policy lives here, not on `BoxInfo`: neither deadline is handed
        // to the runtime, so neither comes back from it.
        let (policy, sync_exec) = {
            let lifecycle = state.lifecycle.read().await;
            let Some(entry) = lifecycle.get(&box_id) else {
                continue;
            };
            (entry.policy, Arc::clone(&entry.sync_exec))
        };
        if policy.is_empty() {
            continue;
        }
        if busy
            .iter()
            .any(|spelling| box_named_by(spelling, &live) == Some(box_id.as_str()))
        {
            continue;
        }

        let idle = idle_or_seed(&state.last_activity, &box_id, &live, now).await;
        let Some(idle) = sync_exec.lock().unwrap().idle_time(idle, now) else {
            continue;
        };
        // The delete deadline uses `last_updated`: for a box at rest that
        // transition *is* the stop, which is the anchor AutoDelete wants.
        let since_stop = (now_utc - info.last_updated)
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);

        match decide_lifecycle(
            info.status,
            policy.auto_stop,
            policy.auto_delete,
            idle,
            since_stop,
        ) {
            LifecycleAction::Leave => {}
            LifecycleAction::Stop => {
                match tokio::time::timeout(LIFECYCLE_OP_TIMEOUT, state.runtime.get(&box_id)).await {
                    Ok(Ok(Some(bx))) => {
                        // The lookup awaited I/O; an exec may have started or
                        // finished since the first idle check.
                        let deadline = std::time::Duration::from_secs(u64::from(policy.auto_stop));
                        if sync_exec
                            .lock()
                            .unwrap()
                            .idle_time(idle, now)
                            .is_none_or(|idle| idle < deadline)
                        {
                            continue;
                        }
                        tracing::info!(
                            box_id = %box_id,
                            idle_secs = idle.as_secs(),
                            auto_stop = policy.auto_stop,
                            "AutoStop deadline reached, stopping box"
                        );
                        match tokio::time::timeout(LIFECYCLE_OP_TIMEOUT, bx.stop()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(box_id = %box_id, %error, "AutoStop failed to stop box");
                            }
                            Err(_) => {
                                tracing::warn!(box_id = %box_id, "AutoStop timed out stopping box");
                            }
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(box_id = %box_id, %error, "AutoStop could not fetch box")
                    }
                    Err(_) => {
                        tracing::warn!(box_id = %box_id, "AutoStop timed out fetching box")
                    }
                }
            }
            LifecycleAction::Delete => {
                tracing::info!(
                    box_id = %box_id,
                    at_rest_secs = since_stop.as_secs(),
                    auto_delete = policy.auto_delete,
                    "AutoDelete deadline reached, removing box"
                );
                // Evict the cached handle first, as `remove_box` does: a removed
                // box is never fetched again, so nothing else would drop it.
                state.boxes.write().await.remove(&box_id);
                match tokio::time::timeout(
                    LIFECYCLE_OP_TIMEOUT,
                    state.runtime.remove(&box_id, false),
                )
                .await
                {
                    Ok(Ok(())) => state.forget_box(&box_id).await,
                    Ok(Err(error)) => {
                        tracing::warn!(box_id = %box_id, %error, "AutoDelete failed to remove box");
                    }
                    Err(_) => {
                        tracing::warn!(box_id = %box_id, "AutoDelete timed out removing box");
                    }
                }
            }
        }
    }
}

async fn reaper_loop(state: Arc<AppState>) {
    let reconnect_grace = resolve_duration("BOXLITE_RECONNECT_GRACE", DEFAULT_RECONNECT_GRACE);
    let shutdown_grace = resolve_duration("BOXLITE_SHUTDOWN_GRACE", DEFAULT_SHUTDOWN_GRACE);
    let max_lifetime =
        resolve_duration("BOXLITE_MAX_SESSION_LIFETIME", DEFAULT_MAX_SESSION_LIFETIME);

    let mut ticker = tokio::time::interval(REAPER_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        run_reap_once(&state, now, reconnect_grace, shutdown_grace, max_lifetime).await;
        run_lifecycle_once(&state, now).await;
    }
}

async fn run_reap_once(
    state: &AppState,
    now: Instant,
    reconnect_grace: std::time::Duration,
    shutdown_grace: std::time::Duration,
    max_lifetime: std::time::Duration,
) {
    state.recovered_terminals.write().await.retain(|_, slot| {
        slot.get().is_none_or(|terminal| {
            now.saturating_duration_since(terminal.recorded_at) <= COMPLETED_RETENTION_GRACE
        })
    });
    let candidates: Vec<(String, Arc<ActiveExecution>)> = {
        let map = state.executions.read().await;
        map.iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };

    for (id, active) in candidates {
        // Done check first — a completed exec is always handled by the
        // retention path, even if it exceeds the lifetime cap. This
        // avoids starving done-eviction when try_kill_and_evict keeps
        // failing for an already-exited process.
        if active.is_done() {
            if !active.should_retain(now) {
                // Compare-and-remove, for the same reason as `try_kill_and_evict`:
                // a restarted box re-registers its main session under the same
                // container id, and this snapshot may already be stale.
                evict_if_same(state, &id, &active).await;
            }
            continue;
        }

        // A main session is never an orphan and never stale: it is the box's
        // init, so killing it powers the VM off and destroys the box. A client
        // walking away from `docker attach` does not stop the container, and
        // neither may this; nor may the lifetime cap, which exists to bound
        // *exec* sessions, not the workload they run beside.
        //
        // Every branch below signals or kills, so Main stops here. The
        // done-eviction above still applies to it — a main session whose init
        // has exited really is finished, and evicting a dead entry kills
        // nothing.
        if active.kind() == SessionKind::Main {
            continue;
        }

        if now.duration_since(active.created_at()) > max_lifetime {
            active.mark_reaping_kill().await;
            tracing::warn!(exec_id = %id, "session lifetime cap reached, killing");
            try_kill_and_evict(state, &id, &active).await;
            continue;
        }
        // Retry kill for entries already marked doomed by a prior tick
        // or a failed DELETE handler.
        if active.is_reaping_kill().await {
            try_kill_and_evict(state, &id, &active).await;
            continue;
        }
        if active.try_escalate_hup(now, reconnect_grace).await {
            let sig_result =
                tokio::time::timeout(REAPER_SIGNAL_TIMEOUT, active.execution().signal(1)).await;
            if matches!(sig_result, Ok(Ok(()))) {
                active.finish_escalation().await;
            } else {
                tracing::warn!(exec_id = %id, "SIGHUP delivery failed or timed out, killing");
                active.escalation_failed_mark_doomed().await;
                try_kill_and_evict(state, &id, &active).await;
            }
        } else if active.try_escalate_term(now, shutdown_grace).await {
            let sig_result =
                tokio::time::timeout(REAPER_SIGNAL_TIMEOUT, active.execution().signal(15)).await;
            if matches!(sig_result, Ok(Ok(()))) {
                active.finish_escalation().await;
            } else {
                tracing::warn!(exec_id = %id, "SIGTERM delivery failed or timed out, killing");
                active.escalation_failed_mark_doomed().await;
                try_kill_and_evict(state, &id, &active).await;
            }
        } else if active.try_escalate_kill(now, shutdown_grace).await {
            tracing::warn!(exec_id = %id, "orphan exec did not exit after SIGTERM, killing");
            try_kill_and_evict(state, &id, &active).await;
        }
    }
}

/// Kill and remove from the map. Only evicts on kill success; on failure
/// the entry stays with `reaping_kill=true` so the next reaper tick retries.
async fn try_kill_and_evict(state: &AppState, id: &str, active: &Arc<ActiveExecution>) {
    let result = tokio::time::timeout(REAPER_SIGNAL_TIMEOUT, active.execution().kill()).await;
    match result {
        Ok(Ok(())) => {
            evict_if_same(state, id, active).await;
        }
        Ok(Err(e)) => {
            tracing::warn!(exec_id = %id, err = %e, "kill failed, will retry next tick");
        }
        Err(_) => {
            tracing::warn!(exec_id = %id, "kill timed out, will retry next tick");
        }
    }
}

/// Remove `id` only if it still maps to the session we decided to reap.
///
/// The reaper works from a snapshot taken under an earlier read lock and awaits
/// in between (a kill can block for `REAPER_SIGNAL_TIMEOUT`), so by the time it
/// evicts, the key may have been rebound. That is not hypothetical for the main
/// session: its id *is* the container id, which is fixed at box creation, so a
/// box that restarts re-registers a brand-new session under the very same key.
/// A bare `remove(id)` would then delete the live session out from under its
/// client — and the client could not recover, because the guest refuses a second
/// `Attach` on a session that already has one.
async fn evict_if_same(state: &AppState, id: &str, doomed: &Arc<ActiveExecution>) {
    let mut map = state.executions.write().await;
    if let Some(current) = map.get(id)
        && Arc::ptr_eq(current, doomed)
    {
        map.remove(id);
    }
}

// ============================================================================
// Conversions
// ============================================================================

fn box_info_to_response(info: &BoxInfo) -> BoxResponse {
    BoxResponse {
        box_id: info.id.to_string(),
        name: info.name.clone(),
        status: info.status.as_str().to_string(),
        created_at: info.created_at.to_rfc3339(),
        updated_at: info.last_updated.to_rfc3339(),
        pid: info.pid,
        image: info.image.clone(),
        cpus: info.cpus,
        memory_mib: info.memory_mib,
        disk_size_gb: info.disk_size_gb,
        privileged: info.privileged,
        labels: info.labels.clone(),
        auto_stop: info.auto_stop,
        auto_delete: info.auto_delete,
        auto_resume: info.auto_resume,
        exit_code: info.exit_code,
        network: info.network.as_ref().map(NetworkInfoResponse::from),
        network_rate_limit: info.network_rate_limit,
    }
}

fn volume_info_to_response(info: &boxlite::runtime::types::VolumeInfo) -> types::VolumeResponse {
    let created_at = info
        .created_at
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    types::VolumeResponse {
        id: info.id.clone(),
        name: info.name.clone(),
        state: "ready".to_string(),
        created_at: created_at.clone(),
        updated_at: created_at,
        size_bytes: info.size_bytes,
    }
}

fn mount_requests_to_options(
    legacy: Option<&[types::VolumeSpecRequest]>,
    typed: Option<&[types::MountSpecRequest]>,
) -> Result<(Vec<VolumeSpec>, Vec<MountSpec>), boxlite::BoxliteError> {
    use boxlite::BoxliteError;

    let legacy = legacy.unwrap_or_default();
    let typed = typed.unwrap_or_default();
    if !legacy.is_empty() && !typed.is_empty() {
        return Err(BoxliteError::InvalidArgument(
            "volumes and mounts must not both be non-empty; use typed mounts for new requests"
                .to_string(),
        ));
    }

    let mut volumes = Vec::with_capacity(legacy.len());
    for volume in legacy {
        match (&volume.managed_volume, &volume.host_path) {
            (Some(managed_volume), None) => {
                volumes.push(VolumeSpec::managed_volume(
                    managed_volume,
                    &volume.guest_path,
                ));
                volumes.last_mut().expect("just pushed").read_only = volume.read_only;
            }
            (None, Some(_)) => {
                return Err(BoxliteError::Unsupported(
                    "host bind mounts are unsupported at the REST boundary; create a volume \
                     and mount it by id or name instead"
                        .to_string(),
                ));
            }
            (Some(_), Some(_)) => {
                return Err(BoxliteError::InvalidArgument(format!(
                    "volume mount {:?} sets both managed_volume and host_path; use exactly one",
                    volume.guest_path
                )));
            }
            (None, None) => {
                return Err(BoxliteError::InvalidArgument(format!(
                    "volume mount {:?} needs managed_volume or host_path",
                    volume.guest_path
                )));
            }
        }
    }

    let mut mounts = Vec::with_capacity(typed.len());
    for mount in typed {
        let mount = MountSpec {
            mount_type: match mount.mount_type {
                types::MountTypeRequest::Bind => boxlite::runtime::options::MountType::Bind,
                types::MountTypeRequest::Volume => boxlite::runtime::options::MountType::Volume,
            },
            source: Some(mount.source.clone()),
            target: mount.target.clone(),
            read_only: mount.read_only,
            sub_path: mount.sub_path.clone(),
        };
        mount.validate()?;
        if mount.mount_type == boxlite::runtime::options::MountType::Bind {
            return Err(BoxliteError::Unsupported(
                "host bind mounts are unsupported at the REST boundary; create a volume \
                 and mount it by id or name instead"
                    .to_string(),
            ));
        }
        mounts.push(mount);
    }

    Ok((volumes, mounts))
}

fn build_box_options(req: &CreateBoxRequest) -> Result<BoxOptions, boxlite::BoxliteError> {
    let (volumes, mounts) =
        mount_requests_to_options(req.volumes.as_deref(), req.mounts.as_deref())?;
    let rootfs = if let Some(ref path) = req.rootfs_path {
        RootfsSpec::RootfsPath(path.clone())
    } else {
        RootfsSpec::Image(req.image.clone().unwrap_or_else(|| "alpine:latest".into()))
    };

    let env: Vec<(String, String)> = req
        .env
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let (network, inbound_network) = match &req.network {
        Some(network) => {
            if network.uses_legacy_fields()
                && (network.outbound.is_some() || network.inbound.is_some())
            {
                return Err(boxlite::BoxliteError::InvalidArgument(
                    "network must use either nested outbound/inbound fields or legacy flat fields, not both"
                        .into(),
                ));
            }

            let (mode, allow_net) = match &network.outbound {
                Some(outbound) => (
                    outbound.mode.parse::<NetworkMode>()?,
                    outbound.allow_net.clone(),
                ),
                None => (
                    network
                        .legacy
                        .mode
                        .as_deref()
                        .unwrap_or("enabled")
                        .parse::<NetworkMode>()?,
                    network.legacy.allow_net.clone().unwrap_or_default(),
                ),
            };
            let (inbound_mode, inbound_allow_net) = match &network.inbound {
                Some(inbound) => (
                    inbound.mode.parse::<NetworkMode>()?,
                    inbound.allow_net.clone(),
                ),
                None => (NetworkMode::Disabled, Vec::new()),
            };
            (
                NetworkSpec::try_from(OutboundNetworkConfig {
                    mode,
                    allow_net,
                    deny_net: None,
                })?,
                NetworkSpec::try_from(InboundNetworkConfig {
                    mode: inbound_mode,
                    allow_net: inbound_allow_net,
                })?,
            )
        }
        None => (NetworkSpec::default(), NetworkSpec::disabled()),
    };

    // SecurityOptions is deliberately NOT client-configurable over
    // REST: sandbox security is the operator's policy. The server
    // always uses `AdvancedBoxOptions::default()` for new boxes, so
    // the default-flip (jailer + seccomp on for Linux/macOS) applies
    // uniformly. Operators who want a different policy run the
    // server with a different default; clients cannot relax it.

    // An empty name or value can never substitute anything. Reject at the
    // boundary so this server agrees with the Cloud API's IsNotEmpty and the
    // runner's per-element `dive` required validation on what a secret is.
    if let Some(secrets) = &req.secrets
        && secrets
            .iter()
            .any(|s| s.name.is_empty() || s.value.is_empty())
    {
        return Err(boxlite::BoxliteError::InvalidArgument(
            "secret name and value must be non-empty".into(),
        ));
    }

    // Map secrets onto the core `Secret` type and apply the placeholder
    // default. The local runtime does not synthesize `<BOXLITE_SECRET:{name}>`
    // for an empty placeholder (unlike the Go SDK), so defaulting here is what
    // keeps a placeholder-less secret from silently injecting an empty env var
    // — the same failure class POL-303 fixes on Cloud.
    let secrets: Vec<boxlite::runtime::options::Secret> = req
        .secrets
        .as_ref()
        .map(|ss| {
            ss.iter()
                .map(|s| boxlite::runtime::options::Secret {
                    name: s.name.clone(),
                    value: s.value.clone(),
                    hosts: s.hosts.clone(),
                    placeholder: s
                        .placeholder
                        .clone()
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| format!("<BOXLITE_SECRET:{}>", s.name)),
                    headers: Some(s.headers.clone()),
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(BoxOptions {
        rootfs,
        cpus: req.cpus,
        memory_mib: req.memory_mib,
        disk_size_gb: req.disk_size_gb,
        working_dir: req.working_dir.clone(),
        env,
        volumes,
        mounts,
        secrets,
        network,
        deny_net: req
            .network
            .as_ref()
            .and_then(|network| network.outbound.as_ref()?.deny_net.clone()),
        inbound_network,
        entrypoint: req.entrypoint.clone(),
        cmd: req.cmd.clone(),
        user: req.user.clone(),
        tty: req.tty.unwrap_or(false),
        advanced: {
            let mut advanced = boxlite::AdvancedBoxOptions::default();
            let capabilities = req.advanced.capabilities.as_ref().map(|capabilities| {
                boxlite::ContainerCapabilities {
                    add: capabilities.add.clone(),
                    drop: capabilities.drop.clone(),
                }
            });
            advanced.set_capabilities(capabilities)?;
            advanced.set_privileged(req.advanced.privileged);
            if let Some(limit) = &req.advanced.network_rate_limit {
                advanced.network_rate_limit = limit.parse()?;
            }
            advanced
        },
        // Neither deadline is forwarded; `serve` holds both and sweeps them.
        //
        // `auto_stop` cannot be forwarded at all: the local runtime this server
        // drives refuses a non-zero value outright
        // (`reject_local_unsupported_options`, runtime/rt_impl.rs:1743), so a
        // create carrying one would 400 before anything could enforce it.
        //
        // `auto_delete` would be accepted but reinterpreted: `removes_on_stop()`
        // is `effective_auto_delete() > 0`, so the engine would delete the box
        // the moment it stopped rather than after the delay, and force it
        // non-detached. `create_box` records both in `AppState`.
        auto_stop: None,
        auto_delete: Some(0),
        auto_resume: req.auto_resume,
        // Boxes made over the wire outlive the request that made them.
        detach: req.detach.unwrap_or(true),
        ..Default::default()
    })
}

fn build_box_command(req: &ExecRequest) -> Result<BoxCommand, boxlite::BoxliteError> {
    let mut cmd = BoxCommand::new(&req.command).args(req.args.iter().map(String::as_str));

    if let Some(ref env_map) = req.env {
        for (k, v) in env_map {
            cmd = cmd.env(k, v);
        }
    }
    if let Some(ref wd) = req.working_dir {
        cmd = cmd.working_dir(wd);
    }
    if req.tty {
        cmd = cmd.tty(true);
    }
    if let Some(user) = &req.user {
        cmd = cmd.user(user);
    }
    if let Some(secs) = req.timeout_seconds {
        cmd = cmd.timeout_seconds(secs)?;
    }
    Ok(cmd)
}

// ============================================================================
// Error Helpers
// ============================================================================

/// Build a JSON error response with the canonical wire envelope.
///
/// `error_type` and `code` are caller-supplied because some sites
/// (auth middleware, handler timeout, schema-validation rejection) emit
/// errors that don't correspond to a `BoxliteError` variant. For
/// `BoxliteError` paths use [`error_from_boxlite`] instead — it dispatches
/// to the single source of truth in `BoxliteError::http()`.
fn error_response(
    status: StatusCode,
    message: impl Into<String>,
    error_type: &str,
    code: &str,
) -> Response {
    let body = ErrorBody {
        error: ErrorDetail {
            message: message.into(),
            error_type: error_type.to_string(),
            code: code.to_string(),
            request_id: None,
        },
    };
    (status, Json(body)).into_response()
}

/// Map a `BoxliteError` to its canonical HTTP response. Delegates the
/// (status, type, code) decision to `BoxliteError::http()` so the mapping
/// is exhaustive at compile time — adding a new variant becomes a build
/// error in `errors.rs`, never a silent 500.
fn error_from_boxlite(err: &boxlite::BoxliteError) -> Response {
    let (code, etype, ecode) = err.http();
    let status = StatusCode::from_u16(code)
        .expect("BoxliteError::http() must return a valid HTTP status code");
    error_response(status, err.to_string(), etype, ecode)
}

/// Panic handler for [`CatchPanicLayer`]. Turns a handler panic into a
/// `500 InternalError internal` response with our wire envelope —
/// otherwise axum's default returns an empty `500 Internal Server Error`
/// with no body, breaking the client's status-table 500-vs-Network
/// distinction.
fn handle_panic(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let detail = err
        .downcast_ref::<&'static str>()
        .map(|s| s.to_string())
        .or_else(|| err.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic in handler".to_string());
    tracing::error!(panic = %detail, "handler panicked");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("internal error: {}", detail),
        "InternalError",
        "internal",
    )
}

/// Pure auth decision (unit-tested). `true` = allow. `expected == None` ⇒
/// permissive (no key configured). `GET /v1/config` is always public
/// (pre-auth capability discovery). Otherwise the presented bearer must
/// match `expected` (constant-time).
fn auth_allows(expected: Option<&str>, path: &str, bearer: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    if path == "/v1/config" {
        return true;
    }
    match bearer {
        Some(tok) => constant_time_eq(tok.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

/// Whether a request path is user activity on a box, and if so which box.
///
/// Box-scoped paths count by default. Defaulting to "counts" means a newly
/// added box operation cannot silently become invisible to the idle clock and
/// get its box stopped mid-flight.
///
/// The exclusions are the paths a poller hits on a timer, which must never be
/// able to hold a box open forever:
///
/// - `/metrics`, scraped on a schedule;
/// - a bare `GET`/`HEAD` on the box, which reads metadata rather than using the
///   box — a client watching `status` once a second would otherwise reset the
///   idle window before every sweep and AutoStop would never fire;
/// - `GET`/`HEAD`/`DELETE` on `/ssh`, which observe or disable SSH without
///   starting the box; `/ssh/enable` also never starts it or counts as activity.
///   `POST /ssh` configures it and does count;
/// - `DELETE`, which is removing the box, not using it.
///
/// `/stop` is excluded because it cannot matter: AutoStop ignores a box that is
/// already stopped, and AutoDelete measures from `last_updated`, not this clock.
fn activity_box_id<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    let rest = path.strip_prefix("/v1/boxes/")?;
    let (box_id, tail) = match rest.split_once('/') {
        Some((box_id, tail)) => (box_id, tail),
        None => (rest, ""),
    };
    if box_id.is_empty() || matches!(tail, "metrics" | "stop" | "ssh/enable") {
        return None;
    }
    // A read of the box resource itself is metadata, not use.
    if tail.is_empty() && matches!(*method, Method::GET | Method::HEAD | Method::DELETE) {
        return None;
    }
    // SSH observations and disable must not hold a box open; configure does.
    if tail == "ssh" && matches!(*method, Method::GET | Method::HEAD | Method::DELETE) {
        return None;
    }
    if matches!(tail, "executions" | "mounts" | "mounts/by-target")
        && matches!(*method, Method::GET | Method::HEAD)
    {
        return None;
    }
    Some(box_id)
}

/// Stamp the idle clock for the box a request names, before it runs.
async fn record_activity(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if let Some(segment) = activity_box_id(req.method(), req.uri().path()) {
        // Decoded before it is stamped: the request path is raw, while the
        // sweep resolves it through `box_named_by`, against names that arrive
        // decoded. Any
        // escaped spelling would file the box's activity under a key the sweep
        // never queries, and the box would be AutoStopped while in continuous
        // use. A client may escape an unreserved character in a perfectly legal
        // name (`my%2Dbox` for `my-box`), so this does not rest on the contract's
        // `name` pattern being unenforced here — which it is.
        let box_id = percent_encoding::percent_decode_str(segment).decode_utf8_lossy();
        state.record_box_activity(&box_id).await;
    }
    next.run(req).await
}

/// Whether `host` can only be reached from this machine. Anything that is not
/// a loopback IP or `localhost` (including `0.0.0.0`, `::` and other
/// hostnames) counts as network-reachable.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Refuse to expose the unauthenticated API beyond loopback: without a key,
/// every caller gets full box control (exec, files, secrets).
fn check_bind_auth(host: &str, api_key: Option<&str>) -> anyhow::Result<()> {
    if api_key.is_none() && !is_loopback_host(host) {
        return Err(unauthenticated_bind_error(host));
    }
    Ok(())
}

/// Same rule against the address the listener actually bound. `localhost`
/// passes [`check_bind_auth`] by name, but the resolver may map it elsewhere.
fn check_bound_addr(addr: std::net::SocketAddr, api_key: Option<&str>) -> anyhow::Result<()> {
    if api_key.is_none() && !addr.ip().is_loopback() {
        return Err(unauthenticated_bind_error(addr));
    }
    Ok(())
}

fn unauthenticated_bind_error(target: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to bind `boxlite serve` to non-loopback address {target} without an API key; \
         set --api-key (or BOXLITE_SERVE_API_KEY), or bind to 127.0.0.1"
    )
}

/// Auth middleware: thin axum adapter over [`auth_allows`]. 401 in the
/// standard error shape when denied.
async fn require_api_key(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let bearer = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        });
    let path = req.uri().path();
    if auth_allows(state.api_key.as_deref(), path, bearer)
        || web_console::is_console_path(path)
        || state.browser_sessions.admits(req.headers())
    {
        next.run(req).await
    } else {
        error_response(
            StatusCode::UNAUTHORIZED,
            "invalid or missing API key",
            "AuthError",
            "unauthenticated",
        )
    }
}

/// Length-checked constant-time byte compare — avoids a timing oracle on the
/// configured token without pulling in a crate.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Box Handle Cache Helper
// ============================================================================

/// Whether an operation that would wake this box is allowed to proceed.
///
/// The flag governs *resuming* — bringing back a box that ran and was stopped,
/// which is what AutoStop leaves behind. Only `Stopped` is that state.
///
/// Every other state is left alone deliberately. `Running`/`Paused` are already
/// up, so no wake is involved. A `Configured` box has never run, and its first
/// boot is not a resume: gating it would break `run --url`, which attaches
/// before it starts the box, so `run --no-auto-resume` would refuse itself.
/// `Failed` and `Stopping` are not states a caller asked to come back from.
fn autoresume_allows(status: BoxStatus, auto_resume: bool) -> bool {
    status != BoxStatus::Stopped || auto_resume
}

/// Resolve a box for an operation that drives the guest, refusing to wake it
/// implicitly when the caller disabled AutoResume.
///
/// Only the operations that would actually boot the box use this — exec, files,
/// attach. `start`/`stop`, snapshots, clone and export resolve through
/// `get_or_fetch_box`: they either are the explicit lifecycle call or work off
/// disk, and gating them would answer a metadata read with advice to start a box
/// the caller never asked to run. Metrics boots too but never resumes, so it has
/// its own resolver: see `get_box_for_metrics`.
#[allow(clippy::result_large_err)]
async fn get_or_resume_box(state: &AppState, box_id: &str) -> Result<Arc<LiteBox>, Response> {
    // `info()` reads persisted state and does not boot anything, so asking it
    // first cannot itself perform the wake we may be about to refuse.
    let info = match state.runtime.get_info(box_id).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                format!("box not found: {box_id}"),
                "NotFoundError",
                "not_found",
            ));
        }
        Err(e) => return Err(error_from_boxlite(&e)),
    };

    if !autoresume_allows(info.status, info.auto_resume) {
        return Err(error_response(
            StatusCode::CONFLICT,
            format!(
                "box {box_id} is {:?} and has AutoResume disabled; start it explicitly first",
                info.status
            ),
            "ConflictError",
            "conflict",
        ));
    }
    if !info.status.is_active() {
        state.forget_recovered(info.id.as_ref()).await;
    }

    get_or_fetch_box(state, box_id).await
}

/// Resolve a box for a metrics scrape without waking a non-running box.
///
/// Metrics scrapes are read-only and never stamp the idle clock. Any status
/// other than `Running` is refused with `409 Conflict` rather than booting or
/// resuming the VM.
#[allow(clippy::result_large_err)]
async fn get_box_for_metrics(state: &AppState, box_id: &str) -> Result<Arc<LiteBox>, Response> {
    // `get_info` reads persisted state and boots nothing, so asking it first
    // cannot itself perform a wake.
    let info = match state.runtime.get_info(box_id).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                format!("box not found: {box_id}"),
                "NotFoundError",
                "not_found",
            ));
        }
        Err(e) => return Err(error_from_boxlite(&e)),
    };

    if metrics_requires_running(info.status) {
        let status = info.status;
        return Err(error_response(
            StatusCode::CONFLICT,
            format!(
                "box {box_id} is {status:?}; a metrics scrape does not start a box, \
                 start it explicitly first"
            ),
            "ConflictError",
            "conflict",
        ));
    }

    get_or_fetch_box(state, box_id).await
}

/// Metrics scrapes only target running boxes and must never start stopped or paused ones.
fn metrics_requires_running(status: BoxStatus) -> bool {
    status != BoxStatus::Running
}

#[allow(clippy::result_large_err)]
async fn get_or_fetch_box(state: &AppState, box_id: &str) -> Result<Arc<LiteBox>, Response> {
    // Check cache first.
    //
    // A cached handle is only good while its box is up. A box can now stop
    // *itself* — its main command exits and the guest powers the VM off — and
    // such a handle is spent: it holds the dead VM and can never boot another.
    // The runtime's own cache is invalidated by the exit watcher, but this one is
    // ours, and nothing was clearing it. Serving from it would answer every later
    // `/exec`, `/files` and `/attach` on that box with a corpse, forever.
    //
    // So a non-Running box gets a fresh handle, which *can* boot it. That is the
    // auto-restart the cloud depends on: its reaper stops idle boxes and the next
    // SDK call is expected to bring them back.
    let cached = state.boxes.read().await.get(box_id).cloned();
    if let Some(cached) = cached {
        match cached.info().await {
            Ok(info) if info.status.is_active() => return Ok(Arc::clone(&cached)),
            Ok(_) => {}
            Err(e) => return Err(error_from_boxlite(&e)),
        }
        let mut boxes = state.boxes.write().await;
        if boxes
            .get(box_id)
            .is_some_and(|current| Arc::ptr_eq(current, &cached))
        {
            boxes.remove(box_id);
        }
    }

    // Fetch from runtime
    match state.runtime.get(box_id).await {
        Ok(Some(b)) => {
            let id = b
                .info()
                .await
                .map_err(|e| error_from_boxlite(&e))?
                .id
                .to_string();
            let arc = Arc::new(b);
            state.boxes.write().await.insert(id, Arc::clone(&arc));
            Ok(arc)
        }
        Ok(None) => Err(error_response(
            StatusCode::NOT_FOUND,
            format!("box not found: {box_id}"),
            "NotFoundError",
            "not_found",
        )),
        Err(e) => Err(error_from_boxlite(&e)),
    }
}

// ============================================================================
// Main Session (container init)
// ============================================================================

/// Find a box's already-open main session in the registry.
///
/// Linear, because the registry is keyed by execution id and the main
/// session's id (the container id) is exactly what the caller doesn't
/// know — see [`SessionKind`]. The registry holds one entry per live
/// session on this server, so the scan is bounded by that, and it only
/// runs on attach.
fn find_main_session(
    executions: &HashMap<String, Arc<ActiveExecution>>,
    box_id: &str,
) -> Option<Arc<ActiveExecution>> {
    executions
        .values()
        // `is_done()` matters here in a way it never did for execs. A main
        // session's id is the container id, which is fixed at box creation and
        // is therefore the *same across reboots* — so a finished session from
        // the previous run would still match this box, and an attach after a
        // restart would be handed the old VM's dead stream, its stale backlog
        // and its stale exit code. An exec cannot collide that way: it gets a
        // fresh id every time.
        .find(|active| {
            active.box_id() == box_id && active.kind() == SessionKind::Main && !active.is_done()
        })
        .cloned()
}

/// Return the box's main session, calling `open` to create it only if the
/// box does not have one yet.
///
/// `open` runs at most once per box while the session is registered: the
/// guest binds init's stdout/stderr to the *first* `Attach` RPC and
/// answers later ones with `already_exists` (guest `ExecState::attach`),
/// so a second `LiteBox::attach()` would hand back a permanently silent
/// `Execution` — and, whichever one won the registry, leave a client
/// attached to a dead stream. The caller therefore holds the registry
/// write lock across this whole function, which is what makes the
/// check-then-open atomic against a concurrent first attach.
async fn register_main_session<F, Fut>(
    executions: &mut HashMap<String, Arc<ActiveExecution>>,
    box_id: &str,
    open: F,
) -> Result<Arc<ActiveExecution>, boxlite::BoxliteError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Execution, boxlite::BoxliteError>>,
{
    if let Some(active) = find_main_session(executions, box_id) {
        return Ok(active);
    }

    let mut execution = open().await?;
    let stdin = execution.stdin();
    let exec_id = execution.id().clone();
    let active = ActiveExecution::new(box_id.to_string(), SessionKind::Main, execution, stdin);
    executions.insert(exec_id, Arc::clone(&active));
    Ok(active)
}

/// Get the box's main session for `GET /boxes/{box_id}/attach`, opening it
/// on the first attach.
///
/// A cold box is now booted *inside* the registry write lock, which the earlier
/// design deliberately avoided. It has to be: the client must be attached before
/// the main command runs (create → attach → start), so the attach is no longer
/// separable from the boot, and the check-then-open has to stay atomic — the
/// guest refuses a second Attach on one session, so a racing client would end up
/// holding a permanently silent `Execution`. The cost is stated plainly at the
/// call site and it is not small: a cold boot pulls the image, which is
/// unbounded, and everything else queues behind it.
///
/// It deliberately does NOT call `start()` first. `start()` on a *Stopped* box
/// runs the restart pipeline, and the box's init is the user's main command —
/// so attaching to a finished job would silently run the job again. `attach()`
/// already does the right thing for every status by itself: it boots a
/// `Configured` box (which has never run) and refuses a `Stopped` one.
#[allow(clippy::result_large_err)]
async fn get_or_attach_main_session(
    state: &AppState,
    box_id: &str,
) -> Result<Arc<ActiveExecution>, Response> {
    let litebox = get_or_resume_box(state, box_id).await?;
    let canonical = litebox.id().as_ref();
    if let Some(active) = find_main_session(&*state.executions.read().await, canonical) {
        return Ok(active);
    }

    // Attaching boots the box (creating its container) and subscribes to the main
    // command's session, but does *not* run init — `POST /start` does. So a client
    // mid `run --url` is registered here, on the stream, before it starts the box:
    // docker's create → attach → start, split across the two calls it makes.
    //
    // This runs under the registry write lock, and booting a cold box pulls its
    // image, which is unbounded, so every other `/exec`, `/attach` and the reaper
    // wait behind it. The lock buys the atomic check-then-open that stops two
    // clients opening two guest streams for one session — the guest refuses a
    // second Attach, so the loser would get a permanently silent Execution. A
    // per-box open lock would scope that to the same box; worth doing, not here.
    let mut executions = state.executions.write().await;
    register_main_session(&mut executions, canonical, || async {
        litebox.attach(boxlite::AttachOptions::main()).await
    })
    .await
    .map_err(|e| error_from_boxlite(&e))
}

// ============================================================================
// Router
// ============================================================================

fn build_router(state: Arc<AppState>) -> Router {
    use handlers::{
        advanced, boxes, config, executions, files, images, me, metrics, mounts, network,
        snapshots, ssh, volumes,
    };

    Router::new()
        .route(
            "/v1/boxes/{box_id}/mounts",
            post(mounts::add).get(mounts::list),
        )
        .route(
            "/v1/boxes/{box_id}/mounts/by-target",
            get(mounts::get).delete(mounts::remove),
        )
        .route_layer(middleware::from_fn(mounts::require_enabled))
        // Web console: the page, its files, and browser sign-in
        .route("/", get(web_console::index))
        .route("/favicon.ico", get(web_console::favicon))
        .route(
            "/ui/session",
            get(web_console::session_status)
                .post(web_console::sign_in)
                .delete(web_console::sign_out),
        )
        .route("/ui/{*file}", get(web_console::asset))
        // Identity (no tenant prefix)
        .route("/v1/me", get(me::get_me))
        .route("/v1/config", get(config::get_config))
        // Runtime metrics
        .route("/v1/metrics", get(metrics::runtime_metrics))
        // Named volumes
        .route(
            "/v1/volumes",
            post(volumes::create_volume).get(volumes::list_volumes),
        )
        .route(
            "/v1/volumes/{id}",
            get(volumes::get_volume).delete(volumes::remove_volume),
        )
        // Images (usage first — static path before param path)
        .route("/v1/images", get(images::list_images))
        .route("/v1/images/usage", get(images::image_usage))
        .route(
            "/v1/images/{name}",
            get(images::get_image).delete(images::remove_image),
        )
        .route(
            "/v1/images/{name}/aliases",
            post(images::create_image_alias),
        )
        .route(
            "/v1/images/{name}/aliases/{alias}",
            axum::routing::delete(images::delete_image_alias),
        )
        // Box CRUD (import first — static path before param path)
        .route("/v1/boxes/import", post(advanced::import_box))
        .route("/v1/boxes", post(boxes::create_box).get(boxes::list_boxes))
        .route(
            "/v1/boxes/{box_id}",
            get(boxes::get_box)
                .delete(boxes::remove_box)
                .head(boxes::head_box),
        )
        // Box lifecycle
        .route(
            "/v1/boxes/{box_id}/network/inbound",
            put(network::set_inbound),
        )
        .route(
            "/v1/boxes/{box_id}/network/outbound",
            put(network::set_outbound),
        )
        .route("/v1/boxes/{box_id}/start", post(boxes::start_box))
        .route("/v1/boxes/{box_id}/stop", post(boxes::stop_box))
        .route("/v1/boxes/{box_id}/resize", post(boxes::resize_box))
        // Guest SSH control. Only configuration may start the box.
        .route("/v1/boxes/{box_id}/ssh/enable", post(ssh::enable_ssh))
        .route(
            "/v1/boxes/{box_id}/ssh",
            post(ssh::configure_ssh)
                .get(ssh::status_ssh)
                .delete(ssh::disable_ssh),
        )
        // Box metrics
        .route("/v1/boxes/{box_id}/metrics", get(metrics::box_metrics))
        // Main command session (container init) — docker's
        // `POST /containers/{id}/attach`, distinct from exec-attach below.
        .route("/v1/boxes/{box_id}/attach", get(executions::attach_box))
        // Execution
        .route("/v1/boxes/{box_id}/exec", post(executions::start_execution))
        .route(
            "/v1/boxes/{box_id}/executions",
            get(executions::list_executions),
        )
        .route(
            "/v1/boxes/{box_id}/executions/{exec_id}",
            get(executions::get_execution).delete(executions::kill_execution),
        )
        .route(
            "/v1/boxes/{box_id}/executions/{exec_id}/attach",
            get(executions::attach_execution),
        )
        .route(
            "/v1/boxes/{box_id}/executions/{exec_id}/signal",
            post(executions::send_signal),
        )
        .route(
            "/v1/boxes/{box_id}/executions/{exec_id}/resize",
            post(executions::resize_tty),
        )
        // Files
        .route(
            "/v1/boxes/{box_id}/files",
            put(files::upload_files).get(files::download_files),
        )
        // Snapshots
        .route(
            "/v1/boxes/{box_id}/snapshots",
            post(snapshots::create_snapshot).get(snapshots::list_snapshots),
        )
        .route(
            "/v1/boxes/{box_id}/snapshots/{name}",
            get(snapshots::get_snapshot).delete(snapshots::delete_snapshot),
        )
        .route(
            "/v1/boxes/{box_id}/snapshots/{name}/restore",
            post(snapshots::restore_snapshot),
        )
        // Clone & export
        .route("/v1/boxes/{box_id}/clone", post(advanced::clone_box))
        .route("/v1/boxes/{box_id}/export", post(advanced::export_box))
        // Applied before `require_api_key`, which therefore wraps it: an
        // unauthenticated request must not be able to hold someone else's box
        // open by resetting its idle clock.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            record_activity,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ))
        // Middleware stack (outermost first, applied in reverse):
        // 1. SetRequestIdLayer — read X-Request-Id from request, or mint
        //    a UUID. Stored in request extensions for downstream handlers
        //    and tracing spans.
        // 2. PropagateRequestIdLayer — copy the request-id onto the
        //    response headers so clients can correlate to server logs.
        // 3. CatchPanicLayer — handler panic ⇒ 500 with our envelope.
        //    Without this, axum returns an empty 500 which the client
        //    mis-classifies as a proxy/Network error.
        //
        // Skipped (intentionally): TimeoutLayer. boxlite handlers have
        // operation-specific timeouts (signal/kill use 10s, image pulls
        // can legitimately take minutes). A global request timeout would
        // break long-running ops.
        .layer(CatchPanicLayer::custom(handle_panic))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(state)
}

/// The application `execute` serves: the API behind the browser guard, which
/// runs before authentication on every route, WebSocket upgrades included.
fn serve_app(state: Arc<AppState>, guard: browser_guard::BrowserGuard) -> Router {
    build_router(state).layer(middleware::from_fn_with_state(
        Arc::new(guard),
        browser_guard::BrowserGuard::enforce,
    ))
}

// ============================================================================
// Entry Point
// ============================================================================

pub async fn execute(args: ServeArgs, global: &GlobalFlags) -> anyhow::Result<()> {
    check_bind_auth(&args.host, args.api_key.as_deref())?;

    // A server owns an embedded runtime. Client connection settings must not
    // turn it into a proxy merely because a credential profile or REST URL is
    // present in the environment.
    let options = global.resolve_runtime_options()?;
    let runtime = global
        .runtime_builder(options)
        .with_sdk(boxlite::telemetry::Sdk::Serve)
        .build()?;

    let state = Arc::new(AppState {
        runtime,
        boxes: RwLock::new(HashMap::new()),
        executions: RwLock::new(HashMap::new()),
        api_key: args.api_key.clone(),
        lifecycle: RwLock::new(HashMap::new()),
        last_activity: RwLock::new(HashMap::new()),
        recovered_terminals: RwLock::new(HashMap::new()),
        browser_sessions: Default::default(),
    });

    // Phase 5.7: spawn the orphan reaper. Same escalation policy as the
    // Go runner — 5min SIGHUP, +30s SIGTERM, +30s SIGKILL, 24h cap.
    tokio::spawn(reaper_loop(Arc::clone(&state)));

    let guard = browser_guard::BrowserGuard::new(&args.host, &args.allowed_hosts);
    let app = serve_app(state.clone(), guard);
    let listener = tokio::net::TcpListener::bind((args.host.as_str(), args.port)).await?;
    let addr = listener.local_addr()?;
    check_bound_addr(addr, args.api_key.as_deref())?;

    tracing::info!("boxlite serve listening on {}", addr);
    eprintln!("BoxLite REST API server listening on http://{addr}");
    eprintln!("Web console: http://{addr}/");

    // Graceful shutdown on ctrl-c
    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutting down...");
            eprintln!("\nShutting down...");
            let _ = shutdown_state.runtime.shutdown(Some(10)).await;
        })
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    mod agents;
    use super::*;
    use boxlite::runtime::options::NetworkSpec;
    use std::time::Duration;

    mod executions;
    mod mounts;
    mod ssh;

    #[test]
    fn fractional_cpus_survive_serve_request_conversion() {
        for cpus in ["0.125", "1.5", "2", "2.0"] {
            let request: CreateBoxRequest =
                serde_json::from_str(&format!(r#"{{"image":"alpine","cpus":{cpus}}}"#)).unwrap();
            assert_eq!(
                build_box_options(&request).unwrap().cpus,
                Some(cpus.parse().unwrap())
            );
        }
        let error = serde_json::from_str::<CreateBoxRequest>(r#"{"cpu_limit":0.5}"#)
            .err()
            .unwrap();
        assert!(error.to_string().contains("cpu_limit"));
    }

    // --- API-key auth decision (pure; no runtime/network needed) ---

    #[test]
    fn auth_allows_permissive_when_no_key() {
        assert!(auth_allows(None, "/v1/boxes", None));
        assert!(auth_allows(None, "/v1/me", Some("anything")));
    }

    #[test]
    fn auth_allows_config_public_even_with_key() {
        assert!(auth_allows(Some("k"), "/v1/config", None));
    }

    #[test]
    fn auth_allows_requires_exact_bearer_when_key_set() {
        assert!(auth_allows(Some("k"), "/v1/me", Some("k")));
        assert!(!auth_allows(Some("k"), "/v1/me", Some("wrong")));
        assert!(!auth_allows(Some("k"), "/v1/me", None));
        assert!(!auth_allows(Some("k"), "/v1/boxes", Some("")));
    }

    #[test]
    fn default_host_is_loopback() {
        assert!(is_loopback_host(LOCAL_SERVE_HOST));
        assert!(check_bind_auth(LOCAL_SERVE_HOST, None).is_ok());
    }

    #[test]
    fn check_bind_auth_allows_loopback_without_key() {
        for host in [
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "localhost",
            "LOCALHOST",
        ] {
            assert!(check_bind_auth(host, None).is_ok(), "{host}");
        }
    }

    #[test]
    fn check_bind_auth_rejects_network_bind_without_key() {
        for host in ["0.0.0.0", "::", "[::]", "192.168.1.10", "example.com", ""] {
            assert!(check_bind_auth(host, None).is_err(), "{host}");
        }
    }

    #[test]
    fn check_bound_addr_rejects_resolved_network_addr_without_key() {
        for addr in ["127.0.0.1:8100", "[::1]:8100"] {
            assert!(
                check_bound_addr(addr.parse().unwrap(), None).is_ok(),
                "{addr}"
            );
        }
        for addr in ["192.168.1.10:8100", "0.0.0.0:8100", "[::]:8100"] {
            assert!(
                check_bound_addr(addr.parse().unwrap(), None).is_err(),
                "{addr}"
            );
            assert!(
                check_bound_addr(addr.parse().unwrap(), Some("k")).is_ok(),
                "{addr}"
            );
        }
    }

    #[test]
    fn check_bind_auth_allows_network_bind_with_key() {
        assert!(check_bind_auth("0.0.0.0", Some("k")).is_ok());
        assert!(check_bind_auth("::", Some("k")).is_ok());
    }

    #[test]
    fn constant_time_eq_basic() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn build_box_command_rejects_invalid_timeout_seconds() {
        for seconds in [-1.0, f64::NAN, f64::INFINITY] {
            let req = ExecRequest {
                command: "true".to_string(),
                args: Vec::new(),
                stdin: None,
                env: None,
                timeout_seconds: Some(seconds),
                working_dir: None,
                tty: false,
                user: None,
                sync: false,
                max_output_bytes: None,
            };

            let err = build_box_command(&req).expect_err("invalid timeout should fail");
            assert!(
                matches!(err, boxlite::BoxliteError::InvalidArgument(ref msg) if msg.contains("timeout_seconds")),
                "unexpected error for {seconds:?}: {err}"
            );
        }
    }

    #[test]
    fn build_box_command_forwards_user() {
        let build = |user: Option<&str>| {
            build_box_command(&ExecRequest {
                command: "id".to_string(),
                args: Vec::new(),
                stdin: None,
                env: None,
                timeout_seconds: None,
                working_dir: None,
                tty: false,
                user: user.map(str::to_string),
                sync: false,
                max_output_bytes: None,
            })
            .expect("valid request")
        };
        // The per-exec user must survive the wire-to-command translation
        // (#2116); blank strings normalize to the box default in the builder.
        assert!(format!("{:?}", build(Some("1000:1000"))).contains(r#"user: Some("1000:1000")"#));
        assert!(!format!("{:?}", build(None)).contains("user: Some"));
        assert!(!format!("{:?}", build(Some("  "))).contains("user: Some"));
    }

    // ============================================================
    // REST `security` wire contract: server-owned only.
    //
    // The REST surface deliberately exposes no knob for clients to
    // pick a security preset or override `SecurityOptions`. Combined
    // with `#[serde(deny_unknown_fields)]` on `CreateBoxRequest`,
    // any client attempt to send `security` / `security_settings`
    // is rejected at deserialize time (i.e. 400 from the API)
    // rather than silently relaxing the server's policy.
    // ============================================================

    /// `-t` has to survive the wire, or a REST `run -it` silently gets pipes.
    ///
    /// The terminal belongs to the container's init, so it is decided at
    /// *create* and nothing downstream can add it. The client only sends the
    /// field when asked (the server rejects unknown fields), so both shapes
    /// must work: present-and-true, and absent.
    #[test]
    fn build_box_options_carries_tty_from_the_wire() {
        let with_tty: super::types::CreateBoxRequest =
            serde_json::from_str(r#"{"image": "alpine:latest", "tty": true}"#)
                .expect("body with tty must deserialize");
        assert!(
            build_box_options(&with_tty).expect("build").tty,
            "a REST client asking for a terminal must get one"
        );

        let without: super::types::CreateBoxRequest =
            serde_json::from_str(r#"{"image": "alpine:latest"}"#).expect("body must deserialize");
        assert!(
            !build_box_options(&without).expect("build").tty,
            "no tty asked for, none granted"
        );
    }

    #[test]
    fn build_box_options_carries_secrets_from_the_wire() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{"image":"alpine:latest","secrets":[{"name":"openai","value":"sk-test","hosts":["api.openai.com"],"headers":{"Authorization":"Bearer {value}"}}]}"#,
        )
        .expect("body with secrets must deserialize");

        let opts = build_box_options(&req).expect("build with secrets");
        assert_eq!(opts.secrets.len(), 1, "one secret in, one secret out");
        let secret = &opts.secrets[0];
        assert_eq!(secret.name, "openai");
        assert_eq!(secret.value, "sk-test");
        assert_eq!(secret.hosts, vec!["api.openai.com"]);
        // Placeholder omitted on the wire: serve applies the same default the
        // Go SDK does, so a placeholder-less secret still has a dummy guest value.
        assert_eq!(secret.placeholder, "<BOXLITE_SECRET:openai>");
    }

    #[test]
    fn build_box_options_carries_secret_headers_from_the_wire() {
        let body = serde_json::json!({"image":"alpine:latest","secrets":[{
            "name":"bot","value":"token","hosts":["api.example.com"],
            "headers":{"Authorization":"Bot {value}","X-Key":"{value}"}
        }]});
        let req: super::types::CreateBoxRequest = serde_json::from_value(body).unwrap();
        let opts = build_box_options(&req).unwrap();
        let wire = serde_json::to_value(&opts.secrets[0]).unwrap();
        assert_eq!(wire["headers"]["Authorization"], "Bot {value}");
        assert_eq!(wire["headers"]["X-Key"], "{value}");
    }

    #[test]
    fn build_box_options_preserves_explicit_secret_placeholder() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{"image":"alpine:latest","secrets":[{"name":"httpbin","value":"v","placeholder":"<MY_TOKEN>","headers":{"Authorization":"Bearer {value}"}}]}"#,
        )
        .expect("body with explicit placeholder must deserialize");

        let opts = build_box_options(&req).expect("build");
        assert_eq!(
            opts.secrets[0].placeholder, "<MY_TOKEN>",
            "caller placeholder wins"
        );
    }

    #[test]
    fn build_box_options_defaults_an_empty_secret_placeholder() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{"image":"alpine:latest","secrets":[{"name":"openai","value":"v","placeholder":"","headers":{"Authorization":"Bearer {value}"}}]}"#,
        )
        .expect("body with empty placeholder must deserialize");

        let opts = build_box_options(&req).expect("build");
        assert_eq!(
            opts.secrets[0].placeholder, "<BOXLITE_SECRET:openai>",
            "an empty placeholder is as absent as an omitted one"
        );
    }

    #[test]
    fn build_box_options_rejects_an_empty_secret_name_or_value() {
        for secrets in [
            r#"[{"name":"","value":"v","headers":{"Authorization":"Bearer {value}"}}]"#,
            r#"[{"name":"n","value":"","headers":{"Authorization":"Bearer {value}"}}]"#,
        ] {
            let req: super::types::CreateBoxRequest = serde_json::from_str(&format!(
                r#"{{"image":"alpine:latest","secrets":{secrets}}}"#
            ))
            .expect("body with secrets must deserialize");

            let err = build_box_options(&req).expect_err("empty secret fields must be rejected");
            assert!(
                matches!(err, boxlite::BoxliteError::InvalidArgument(ref msg) if msg.contains("non-empty")),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn build_box_options_carries_typed_volume_mount() {
        let req: super::types::CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "mounts": [{
                "type": "volume",
                "source": "workspace",
                "target": "/workspace",
                "read_only": true,
                "sub_path": "team/backend"
            }]
        }))
        .expect("typed volume mount must deserialize");

        let opts = build_box_options(&req).expect("typed volume mount must build");
        assert_eq!(opts.mounts.len(), 1);
        let mount = &opts.mounts[0];
        assert_eq!(
            mount.mount_type,
            boxlite::runtime::options::MountType::Volume
        );
        assert_eq!(mount.source.as_deref(), Some("workspace"));
        assert_eq!(mount.target, "/workspace");
        assert!(mount.read_only);
        assert_eq!(mount.sub_path.as_deref(), Some("team/backend"));
    }

    #[test]
    fn build_box_options_carries_legacy_managed_volume() {
        for read_only in [false, true] {
            let req: super::types::CreateBoxRequest = serde_json::from_value(serde_json::json!({
                "image": "alpine:latest",
                "volumes": [{
                    "managed_volume": "workspace",
                    "guest_path": "/workspace",
                    "read_only": read_only
                }]
            }))
            .expect("legacy managed volume must deserialize");

            let opts = build_box_options(&req).expect("legacy managed volume must build");
            assert!(opts.mounts.is_empty());
            assert_eq!(opts.volumes.len(), 1);
            assert_eq!(opts.volumes[0].managed_volume.as_deref(), Some("workspace"));
            assert_eq!(opts.volumes[0].guest_path, "/workspace");
            assert_eq!(opts.volumes[0].read_only, read_only);
        }
    }

    #[test]
    fn volume_info_to_response_hides_host_metadata() {
        use chrono::TimeZone;

        let created_at = chrono::Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        let info = boxlite::runtime::types::VolumeInfo {
            id: "018f6f36-7d28-7b28-a2fa-4b5c6d7e8f90".into(),
            name: "workspace".into(),
            created_at,
            size_bytes: Some(2048),
        };

        let response = volume_info_to_response(&info);
        let json = serde_json::to_value(&response).unwrap();
        let timestamp = "2026-01-02T03:04:05Z";
        assert_eq!(
            json,
            serde_json::json!({
                "id": info.id,
                "name": "workspace",
                "state": "ready",
                "created_at": timestamp,
                "updated_at": timestamp,
                "size_bytes": 2048,
            })
        );
    }

    #[test]
    fn local_volume_response_satisfies_openapi_contract() {
        let info = boxlite::runtime::types::VolumeInfo {
            id: "018f6f36-7d28-7b28-a2fa-4b5c6d7e8f90".into(),
            name: "workspace".into(),
            created_at: chrono::Utc::now(),
            size_bytes: None,
        };
        let response = serde_json::to_value(volume_info_to_response(&info)).unwrap();
        let spec: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../openapi/box.openapi.yaml"
            ))
            .expect("read openapi spec"),
        )
        .expect("parse openapi spec");

        for schema_name in ["Volume", "VolumeSummary"] {
            let required = spec["components"]["schemas"][schema_name]["required"]
                .as_sequence()
                .unwrap();
            for field in required {
                let field = field.as_str().unwrap();
                assert!(
                    response.get(field).is_some(),
                    "{schema_name} requires `{field}`, but the local response is {response}"
                );
            }
        }
    }

    #[test]
    fn mount_requests_accept_empty_and_reject_invalid_wire_fields() {
        for volumes in [None, Some(serde_json::json!([]))] {
            let body = serde_json::json!({"volumes": volumes});
            let body = match volumes {
                None => serde_json::json!({}),
                _ => body,
            };
            let request: CreateBoxRequest = serde_json::from_value(body).unwrap();
            let (legacy, typed) =
                mount_requests_to_options(request.volumes.as_deref(), request.mounts.as_deref())
                    .unwrap();
            assert!(legacy.is_empty() && typed.is_empty());
        }

        let cases = [
            ("unknown field", serde_json::json!({"unknown": true})),
            (
                "missing type",
                serde_json::json!({"source": "data", "target": "/data"}),
            ),
            (
                "missing source",
                serde_json::json!({"type": "volume", "target": "/data"}),
            ),
            (
                "missing target",
                serde_json::json!({"type": "volume", "source": "data"}),
            ),
            (
                "bind sub_path",
                serde_json::json!({"type": "bind", "source": "/tmp", "target": "/data", "sub_path": "project"}),
            ),
            (
                "non-boolean read_only",
                serde_json::json!({"type": "volume", "source": "data", "target": "/data", "read_only": "true"}),
            ),
        ];
        for (description, raw_mount) in cases {
            let raw = format!(r#"{{"mounts":[{raw_mount}]}}"#);
            let request: Result<CreateBoxRequest, _> = serde_json::from_str(&raw);
            let error = match request {
                Ok(request) => {
                    mount_requests_to_options(request.volumes.as_deref(), request.mounts.as_deref())
                        .expect_err(description)
                }
                Err(error) => boxlite::BoxliteError::InvalidArgument(error.to_string()),
            };
            assert!(
                matches!(
                    error,
                    boxlite::BoxliteError::InvalidArgument(_)
                        | boxlite::BoxliteError::Unsupported(_)
                ),
                "{description}: {error:?}"
            );
        }
    }

    #[test]
    fn build_box_options_rejects_serve_host_binds() {
        let legacy: super::types::CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "volumes": [{"host_path": "/tmp/secrets", "guest_path": "/mnt"}]
        }))
        .expect("legacy bind shape must deserialize so the policy can reject it");
        let typed: super::types::CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "mounts": [{"type": "bind", "source": "/tmp/secrets", "target": "/mnt"}]
        }))
        .expect("typed bind must deserialize so the policy can reject it");

        for req in [legacy, typed] {
            let error = build_box_options(&req)
                .expect_err("a server-side host path must not be mounted over REST");
            assert!(
                matches!(error, boxlite::BoxliteError::Unsupported(ref message)
                if message.contains("host bind mounts")),
                "{error:?}"
            );
            assert!(
                !error.to_string().contains("/tmp/secrets"),
                "a rejected server-side host path must not be echoed: {error}"
            );
        }
    }

    #[test]
    fn build_box_options_rejects_mixed_mount_lists() {
        let req: super::types::CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "volumes": [{"managed_volume": "old", "guest_path": "/old"}],
            "mounts": [{"type": "volume", "source": "new", "target": "/new"}]
        }))
        .expect("mixed lists must deserialize so their combination can be rejected");

        let error = build_box_options(&req)
            .expect_err("legacy and typed mount lists are mutually exclusive");
        assert!(
            matches!(error, boxlite::BoxliteError::InvalidArgument(ref message)
            if message.contains("volumes and mounts")),
            "{error:?}"
        );
    }

    #[test]
    fn build_box_options_treats_empty_mount_lists_as_absent() {
        for volumes in [None, Some(serde_json::json!([]))] {
            for mounts in [None, Some(serde_json::json!([]))] {
                let mut body = serde_json::Map::new();
                if let Some(value) = volumes.as_ref() {
                    body.insert("volumes".into(), value.clone());
                }
                if let Some(value) = mounts.as_ref() {
                    body.insert("mounts".into(), value.clone());
                }
                let request: CreateBoxRequest =
                    serde_json::from_value(serde_json::Value::Object(body)).unwrap();
                let options = build_box_options(&request).unwrap();
                assert!(options.volumes.is_empty() && options.mounts.is_empty());
            }
        }
    }

    #[test]
    fn create_volume_request_rejects_unknown_fields() {
        let error = serde_json::from_str::<super::types::CreateVolumeRequest>(
            r#"{"name":"workspace","host_path":"/tmp/data"}"#,
        )
        .expect_err("volume create has no host_path field");
        assert!(error.to_string().contains("host_path"), "{error}");
    }

    #[test]
    fn build_box_options_carries_container_capabilities_from_the_wire() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{"image":"alpine:latest","advanced":{"capabilities":{"add":["SYS_ADMIN"],"drop":["CAP_NET_RAW"]}}}"#,
        )
        .expect("capability request must deserialize");

        let opts = build_box_options(&req).expect("build capability options");
        let capabilities = opts.advanced.capabilities().expect("capabilities set");
        assert_eq!(capabilities.add, vec!["SYS_ADMIN"]);
        assert_eq!(capabilities.drop, vec!["CAP_NET_RAW"]);
    }

    /// A request that never mentions `advanced`/`capabilities` at all must
    /// resolve to `None` (unspecified), not an explicit empty policy — that
    /// distinction is what a privileged request needs, and what an older
    /// archive importer needs (`archive_version_for_options` keys off it).
    #[test]
    fn build_box_options_leaves_capabilities_unspecified_when_the_wire_omits_them() {
        let req: super::types::CreateBoxRequest =
            serde_json::from_str(r#"{"image":"alpine:latest"}"#)
                .expect("ordinary request must deserialize");

        let opts = build_box_options(&req).expect("build ordinary options");
        assert!(
            opts.advanced.capabilities().is_none(),
            "omitting capabilities on the wire must not become an explicit empty policy"
        );
    }

    #[test]
    fn build_box_options_carries_lifecycle_policy_and_uses_compatible_detach_default() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{"auto_stop": 900, "auto_delete": 3600, "auto_resume": false}"#,
        )
        .expect("lifecycle body must deserialize");
        let opts = build_box_options(&req).expect("build lifecycle options");
        assert_eq!(
            opts.auto_stop, None,
            "the local runtime refuses a non-zero auto_stop outright, so \
             forwarding it would 400 the create"
        );
        assert_eq!(opts.auto_resume, Some(false));
        assert_eq!(
            opts.auto_delete,
            Some(0),
            "the deadline must not reach the runtime, which would read any \
             non-zero value as remove-on-stop and delete the box at its stop"
        );
        assert!(
            opts.detach,
            "withholding the deadline is what keeps a deadlined box detachable"
        );

        let persistent: super::types::CreateBoxRequest =
            serde_json::from_str(r#"{"auto_delete": 0}"#).expect("body must deserialize");
        assert!(
            build_box_options(&persistent).expect("build").detach,
            "persistent boxes keep the serve API's historical detached default"
        );
    }

    fn lifecycle_state() -> AppState {
        let runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
            "http://127.0.0.1:1".to_string(),
        ))
        .expect("rest runtime");
        AppState {
            runtime,
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        }
    }

    /// A `BoxInfo` shaped exactly as the runtime hands one back for a box
    /// created through `serve`: `build_box_options` withheld both deadlines, so
    /// the runtime recorded zeroes for them.
    fn info_as_the_runtime_reports_it(status: &str) -> BoxInfo {
        serde_json::from_value(serde_json::json!({
            "id": "01HJK4TNRPQSXYZ8WM6NCVT9R5",
            "name": "swept",
            "status": status,
            "created_at": "2026-01-01T00:00:00Z",
            "last_updated": "2026-01-01T00:00:00Z",
            "pid": null,
            "image": "alpine:latest",
            "cpus": 1,
            "memory_mib": 512,
            "labels": {},
            "auto_stop": 0,
            "auto_delete": 0,
            "auto_resume": true,
            "health_status": { "state": "None", "failures": 0, "last_check": null },
            "exit_code": null,
        }))
        .expect("box info")
    }

    #[test]
    fn privileged_reuse_response_preserves_known_and_unknown_mode() {
        for privileged in [Some(false), Some(true), None] {
            let mut metadata =
                serde_json::to_value(info_as_the_runtime_reports_it("configured")).unwrap();
            metadata["privileged"] = serde_json::to_value(privileged).unwrap();
            let info = serde_json::from_value(metadata).unwrap();
            let response = serde_json::to_value(box_info_to_response(&info)).unwrap();
            assert_eq!(response["privileged"].as_bool(), privileged);
            if privileged.is_none() {
                assert!(response.get("privileged").is_none());
            }
        }
    }

    /// Every box response must report the deadlines `serve` holds, not the
    /// zeroes it handed the runtime.
    ///
    /// `create_box` patching its own response is not enough: a client reading
    /// the box back — `GET`, the list, or the response to its own `stop` —
    /// would be told no deadline exists on a box the sweep is enforcing one
    /// for, and an SDK would copy that straight into its own `BoxInfo`.
    #[tokio::test]
    async fn a_box_response_reports_the_deadlines_serve_holds() {
        let state = lifecycle_state();
        let info = info_as_the_runtime_reports_it("stopped");
        assert_eq!(
            (info.auto_stop, info.auto_delete),
            (0, 0),
            "the runtime has no deadline to report; the whole point is that serve holds it"
        );

        state
            .set_lifecycle(
                info.id.as_ref(),
                LifecyclePolicy {
                    auto_stop: 900,
                    auto_delete: 604_800,
                },
            )
            .await;

        let resp = state.box_response(&info).await;
        assert_eq!(resp.auto_stop, 900, "AutoStop must survive the round trip");
        assert_eq!(
            resp.auto_delete, 604_800,
            "AutoDelete must survive the round trip"
        );
        assert!(
            resp.auto_resume,
            "auto_resume is forwarded to the runtime, so it is read off the info"
        );
    }

    /// The read-back must carry the policy the runtime holds, both
    /// directions, so a remote `info()` or `inspect` can show it; and only
    /// that, since host bindings mean nothing to a remote caller.
    #[test]
    fn a_box_response_carries_the_network_policy_and_nothing_local() {
        let mut info = info_as_the_runtime_reports_it("running");
        info.network = serde_json::from_value(serde_json::json!({
            "outbound": { "mode": "enabled", "allow_net": ["api.openai.com"] },
            "inbound": { "mode": "enabled" },
            "published_ports": [
                { "guest_port": 80, "host_ip": "127.0.0.1", "host_port": 8080, "protocol": "tcp" }
            ],
        }))
        .ok();

        let network = serde_json::to_value(box_info_to_response(&info))
            .expect("serializable")
            .get("network")
            .cloned()
            .expect("the policy must be on the wire");
        assert_eq!(
            network,
            serde_json::json!({
                "outbound": { "mode": "enabled", "allow_net": ["api.openai.com"] },
                "inbound": { "mode": "enabled", "allow_net": [] },
            })
        );
    }

    /// A runtime that does not know the policy must not be reported as any
    /// particular one: the field is left out, which the client reads as
    /// unknown.
    #[test]
    fn a_box_with_unknown_network_omits_the_field() {
        let mut info = info_as_the_runtime_reports_it("running");
        info.network = None;
        let value = serde_json::to_value(box_info_to_response(&info)).expect("serializable");
        assert!(value.get("network").is_none());
    }

    /// A box `serve` holds no policy for reports no deadline — a clone or an
    /// import must not inherit the source box's.
    #[tokio::test]
    async fn a_box_with_no_stored_policy_reports_no_deadline() {
        let state = lifecycle_state();
        let resp = state
            .box_response(&info_as_the_runtime_reports_it("running"))
            .await;
        assert_eq!((resp.auto_stop, resp.auto_delete), (0, 0));
    }

    /// A metrics scrape must never wake any non-running box, regardless of AutoStop.
    #[test]
    fn metrics_refuses_every_non_running_status() {
        for status in [
            BoxStatus::Unknown,
            BoxStatus::Configured,
            BoxStatus::Stopping,
            BoxStatus::Stopped,
            BoxStatus::Paused,
            BoxStatus::Failed,
        ] {
            assert!(
                metrics_requires_running(status),
                "{status:?} is not running and must be rejected on metrics"
            );
        }

        assert!(
            !metrics_requires_running(BoxStatus::Running),
            "a running box is allowed on metrics"
        );
    }

    /// The engine used to reject an invalid pair for us; now that neither
    /// deadline is forwarded, nothing behind this handler would. The runtime
    /// here points at a dead port on purpose: a 400 must come back without the
    /// request ever reaching `runtime.create`.
    #[tokio::test]
    async fn an_invalid_lifecycle_pair_is_refused_before_the_box_is_created() {
        let req: types::CreateBoxRequest =
            serde_json::from_str(r#"{"auto_stop": 3600, "auto_delete": 60}"#)
                .expect("body must deserialize");

        let response = handlers::boxes::create_box(
            axum::extract::State(Arc::new(lifecycle_state())),
            axum::Json(req),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "auto_delete <= auto_stop is forbidden by the contract"
        );
    }

    #[tokio::test]
    async fn only_a_tenant_exec_marks_a_box_busy() {
        // Main is the box's own init: it lives as long as the box and
        // `run_reap_once` never evicts it, so counting it would pin every
        // started box and AutoStop could never fire. A tenant exec must count,
        // or a long `POST /exec` looks idle and is killed mid-run.
        let (main_exec, _main_ch) = stub_execution("cid-main");
        let (tenant, _tenant_ch) = stub_execution("cid-exec");

        let mut executions: HashMap<String, Arc<ActiveExecution>> = HashMap::new();
        executions.insert(
            "main".to_string(),
            ActiveExecution::new("box-main".to_string(), SessionKind::Main, main_exec, None),
        );
        executions.insert(
            "exec".to_string(),
            ActiveExecution::new("box-exec".to_string(), SessionKind::Exec, tenant, None),
        );

        let busy = busy_box_ids(&executions);

        assert!(busy.contains("box-exec"), "a live tenant exec is work");
        assert!(
            !busy.contains("box-main"),
            "counting Main would make AutoStop unreachable for every started box"
        );

        // `ActiveExecution::new` spawns a pump and a wait task per session, and
        // they stay parked for as long as the stub's channels are open — which
        // has to be past `busy_box_ids`, since a completed execution is not
        // busy. Closing the channels lets `wait()` return; waiting on the
        // resulting `done` signal is what makes those tasks finish before the
        // test does, rather than being left running for nextest to find.
        // Subscribed before the drop on purpose: a `watch` receiver takes the
        // current value as already seen, so one created after the session
        // finished would wait for a second change that never comes.
        let mut dones: Vec<_> = executions.values().map(|active| active.done_rx()).collect();
        drop((_main_ch, _tenant_ch));
        for done in &mut dones {
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(5), done.changed())
                    .await
                    .is_ok(),
                "a session whose channels are closed must finish"
            );
        }
    }

    /// Every spelling the runtime resolves must count as use — including an id
    /// prefix, which is the one that cannot be enumerated.
    ///
    /// `BoxManager::lookup_box` accepts an exact id, a name, or any
    /// unambiguous `id.starts_with(..)` prefix, and `RestBox` puts the caller's
    /// spelling straight into the path. A sweep that listed a box's spellings
    /// would have to produce every prefix — there are as many as the id is long
    /// — so it matches instead. Getting this wrong AutoStops a box that
    /// `boxlite --url … exec 01HJK4` is actively driving.
    #[test]
    fn a_spelling_resolves_the_way_the_runtime_resolves_it() {
        let id = "01HJK4TNRPQSXYZ8WM6NCVT9R5";
        let other = "01HJK9ZZZZZZZZZZZZZZZZZZZZ";
        let one = [(id.to_string(), Some("web".to_string()))];
        let two = [
            (id.to_string(), Some("web".to_string())),
            (other.to_string(), None),
        ];

        assert_eq!(box_named_by(id, &one), Some(id), "exact id");
        assert_eq!(box_named_by("web", &one), Some(id), "exact name");
        assert_eq!(box_named_by("01HJK4", &two), Some(id), "unique prefix");

        assert_eq!(box_named_by("", &one), None, "an empty spelling names none");
        assert_eq!(box_named_by("nope", &one), None, "names no box");
        assert_eq!(
            box_named_by("01HJK4TNRPQSXYZ8WM6NCVT9R5X", &one),
            None,
            "longer than the id is not a prefix of it"
        );

        // The one that matters: `BoxManager::lookup_box` errors on a prefix that
        // matches more than one box, so it must resolve to nothing here too.
        // Counting it would let one unauthenticated request stamp every box it
        // matched — `record_activity` stamps before any handler can reject it.
        assert_eq!(
            box_named_by("01HJK", &two),
            None,
            "an ambiguous prefix names no box"
        );
        assert_eq!(
            box_named_by("0", &two),
            None,
            "nor does a one-character one"
        );
    }

    /// A box driven by an id prefix must not look idle.
    ///
    /// The end-to-end companion to the truth table above: this is the spelling
    /// the sweep's old alias list could not represent at all.
    #[tokio::test]
    async fn a_box_driven_by_an_id_prefix_is_not_idle_under_its_full_id() {
        let map: RwLock<HashMap<String, Instant>> = RwLock::new(HashMap::new());
        let now = Instant::now();
        map.write().await.insert("01HJK4".to_string(), now);

        let idle = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            idle_or_seed(
                &map,
                "01HJK4TNRPQSXYZ8WM6NCVT9R5",
                &[("01HJK4TNRPQSXYZ8WM6NCVT9R5".to_string(), None)],
                now + std::time::Duration::from_secs(30),
            ),
        )
        .await
        .expect("reading must not deadlock");

        assert_eq!(
            idle,
            std::time::Duration::from_secs(30),
            "a prefix-addressed request is use of the box it resolves to"
        );
    }

    /// ...and pruning must not throw that stamp away either.
    #[tokio::test]
    async fn pruning_keeps_a_stamp_made_under_an_id_prefix() {
        let state = lifecycle_state();
        state.record_box_activity("01HJK4").await;

        state
            .retain_known_boxes(&[("01HJK4TNRPQSXYZ8WM6NCVT9R5".to_string(), None)])
            .await;

        assert!(
            state.last_activity.read().await.contains_key("01HJK4"),
            "pruning dropped a stamp that names a live box"
        );
    }

    #[tokio::test]
    async fn a_box_driven_by_name_is_not_idle_under_its_id() {
        // The middleware stamps the raw URL segment, and the contract lets that
        // be a name. Reading only the canonical id loses every request made by
        // name, and AutoStop then stops a box in continuous use.
        let map: RwLock<HashMap<String, Instant>> = RwLock::new(HashMap::new());
        let now = Instant::now();
        map.write().await.insert("web".to_string(), now);

        let idle = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            idle_or_seed(
                &map,
                "bx-abc123",
                &[("bx-abc123".to_string(), Some("web".to_string()))],
                now + std::time::Duration::from_secs(30),
            ),
        )
        .await
        .expect("reading must not deadlock");

        assert_eq!(idle, std::time::Duration::from_secs(30));
    }

    #[tokio::test]
    async fn the_idle_clock_drops_spellings_that_name_no_box() {
        // `record_activity` stamps before any handler can reject an unknown id,
        // and serve may run with no API key, so this is unauthenticated input.
        let state = lifecycle_state();
        state.record_box_activity("real").await;
        state.record_box_activity("never-existed").await;

        state
            .retain_known_boxes(&[("real".to_string(), None)])
            .await;

        let clocks = state.last_activity.read().await;
        assert!(clocks.contains_key("real"));
        assert!(
            !clocks.contains_key("never-existed"),
            "an id no box answers to must not hold a clock forever"
        );
    }

    #[tokio::test]
    async fn pruning_never_drops_a_deadline() {
        // `lifecycle` is written by create_box after its box may already be
        // missing from a caller's list_info snapshot. Pruning it against that
        // snapshot would drop the deadline permanently and silently.
        let state = lifecycle_state();
        state
            .set_lifecycle(
                "fresh",
                LifecyclePolicy {
                    auto_stop: 60,
                    auto_delete: 0,
                },
            )
            .await;

        state.retain_known_boxes(&[]).await;

        assert_eq!(state.lifecycle_of("fresh").await.auto_stop, 60);
    }

    // --- AutoResume gate ---

    /// The whole truth table, so inverting or dropping the rule fails here.
    #[test]
    fn autoresume_gates_only_a_stopped_box() {
        // `Stopped` is what AutoStop leaves behind, so it is the one state a
        // caller can be resumed *from*.
        assert!(autoresume_allows(BoxStatus::Stopped, true));
        assert!(
            !autoresume_allows(BoxStatus::Stopped, false),
            "a stopped box must refuse an implicit wake"
        );

        // Everything else is allowed whatever the flag says. Running/Paused are
        // already up. `Configured` has never run, and its first boot is not a
        // resume: gating it would make `run --url --no-auto-resume` refuse
        // itself, since `run` attaches before it starts the box.
        for status in [
            BoxStatus::Running,
            BoxStatus::Paused,
            BoxStatus::Configured,
            BoxStatus::Failed,
            BoxStatus::Stopping,
            BoxStatus::Unknown,
        ] {
            for auto_resume in [true, false] {
                assert!(
                    autoresume_allows(status, auto_resume),
                    "{status:?} with auto_resume={auto_resume} is not a resume"
                );
            }
        }
    }

    // --- Lifecycle sweep ---

    #[test]
    fn a_box_is_stopped_only_after_a_full_idle_window() {
        use std::time::Duration;
        let below = decide_lifecycle(
            BoxStatus::Running,
            60,
            0,
            Duration::from_secs(59),
            Duration::ZERO,
        );
        assert_eq!(below, LifecycleAction::Leave);

        // `>=`, so the boundary tick acts rather than waiting another 30s.
        let at = decide_lifecycle(
            BoxStatus::Running,
            60,
            0,
            Duration::from_secs(60),
            Duration::ZERO,
        );
        assert_eq!(at, LifecycleAction::Stop);
    }

    #[test]
    fn a_zero_window_disables_its_deadline() {
        use std::time::Duration;
        let huge = Duration::from_secs(86_400);
        assert_eq!(
            decide_lifecycle(BoxStatus::Running, 0, 0, huge, huge),
            LifecycleAction::Leave
        );
        assert_eq!(
            decide_lifecycle(BoxStatus::Stopped, 0, 0, huge, huge),
            LifecycleAction::Leave
        );
    }

    #[test]
    fn a_box_at_rest_is_deleted_on_its_own_deadline() {
        use std::time::Duration;
        // Anchored on the stop, not on last use: idle is zero here because the
        // box was busy right up to the moment it stopped, and it must still go.
        for status in [BoxStatus::Stopped, BoxStatus::Failed] {
            assert_eq!(
                decide_lifecycle(status, 0, 60, Duration::ZERO, Duration::from_secs(60)),
                LifecycleAction::Delete,
                "status {status:?}"
            );
        }
    }

    #[test]
    fn a_running_box_is_never_deleted_by_the_delete_deadline() {
        use std::time::Duration;
        // AutoDelete waits for the box to come to rest; a long-lived running
        // box must not be removed out from under its user.
        assert_eq!(
            decide_lifecycle(
                BoxStatus::Running,
                0,
                60,
                Duration::ZERO,
                Duration::from_secs(86_400)
            ),
            LifecycleAction::Leave
        );
    }

    #[test]
    fn box_scoped_paths_count_as_activity_except_the_pollers() {
        let post = Method::POST;
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/exec"), Some("abc"));
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/files"), Some("abc"));
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/attach"), Some("abc"));
        // `/start` counts: it is the one operation whose whole purpose is to
        // make a box usable again, so it must reset the window.
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/start"), Some("abc"));
        // A read of a sub-resource is still use of the box.
        assert_eq!(
            activity_box_id(&Method::GET, "/v1/boxes/abc/files"),
            Some("abc")
        );

        // SSH configure is use of the guest; status and disable only observe
        // it, so a poller cannot hold a box open through them.
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/ssh"), Some("abc"));
        assert_eq!(activity_box_id(&Method::GET, "/v1/boxes/abc/ssh"), None);
        assert_eq!(activity_box_id(&Method::DELETE, "/v1/boxes/abc/ssh"), None);
        assert_eq!(activity_box_id(&Method::HEAD, "/v1/boxes/abc/ssh"), None);

        for path in ["/v1/boxes/abc/mounts", "/v1/boxes/abc/mounts/by-target"] {
            assert_eq!(activity_box_id(&Method::GET, path), None);
            assert_eq!(activity_box_id(&Method::HEAD, path), None);
        }
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/mounts"), Some("abc"));

        // Pollers must never hold a box open. A client watching `status` once a
        // second would otherwise reset the window before every sweep.
        assert_eq!(activity_box_id(&Method::GET, "/v1/boxes/abc"), None);
        assert_eq!(activity_box_id(&Method::HEAD, "/v1/boxes/abc"), None);
        assert_eq!(activity_box_id(&Method::DELETE, "/v1/boxes/abc"), None);
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/metrics"), None);
        assert_eq!(activity_box_id(&post, "/v1/boxes/abc/stop"), None);
        assert_eq!(activity_box_id(&post, "/v1/metrics"), None);
        assert_eq!(activity_box_id(&post, "/v1/boxes"), None);
    }

    #[tokio::test]
    async fn an_unseen_box_starts_its_window_now_rather_than_looking_idle() {
        // A box this `serve` has never seen reads as freshly used, not as idle
        // since boot — otherwise the first tick after a restart stops every
        // long-running box whose window is shorter than its uptime.
        //
        // Timeout-wrapped because the seeding path deadlocks rather than
        // returning a wrong answer if the read guard is held across the write
        // lock, and a hanging test stalls CI instead of failing it.
        let map: RwLock<HashMap<String, Instant>> = RwLock::new(HashMap::new());
        let now = Instant::now();
        let budget = std::time::Duration::from_secs(3);

        let first = tokio::time::timeout(
            budget,
            idle_or_seed(&map, "b", &[("b".to_string(), None)], now),
        )
        .await
        .expect("seeding must not deadlock");
        assert_eq!(first, std::time::Duration::ZERO);

        let later = now + std::time::Duration::from_secs(600);
        let second = tokio::time::timeout(
            budget,
            idle_or_seed(&map, "b", &[("b".to_string(), None)], later),
        )
        .await
        .expect("reading a seeded box must not deadlock");
        assert_eq!(second, std::time::Duration::from_secs(600));
    }

    #[test]
    fn build_box_options_omitted_inbound_defaults_to_disabled() {
        // A request without inbound has it disabled, whether `network` is absent,
        // uses the legacy flat shape (which predates the split), or nests
        // only outbound.
        for network in [
            None,
            Some(r#"{"mode": "enabled"}"#),
            Some(r#"{"outbound": {"mode": "enabled"}}"#),
        ] {
            let body = match network {
                Some(network) => format!(r#"{{"image": "alpine:latest", "network": {network}}}"#),
                None => r#"{"image": "alpine:latest"}"#.to_string(),
            };
            let req: super::types::CreateBoxRequest =
                serde_json::from_str(&body).expect("body must deserialize");
            let opts = build_box_options(&req).expect("build");
            assert!(
                matches!(opts.inbound_network, NetworkSpec::Disabled),
                "network {network:?} must default inbound to disabled"
            );
        }
    }

    #[test]
    fn outbound_creation_preserves_deny_list_presence() {
        let request = |value: &str| {
            serde_json::from_str::<super::types::CreateBoxRequest>(&format!(
                r#"{{"image":"alpine","network":{{"outbound":{{"mode":"enabled"{value}}}}}}}"#
            ))
        };
        let options = |value| build_box_options(&request(value).unwrap()).unwrap();
        assert_eq!(options("").deny_net, None);
        assert_eq!(options(r#","deny_net":[]"#).deny_net, Some(vec![]));
        assert_eq!(
            options(r#","deny_net":["[2001:db8::1]:443"]"#).deny_net,
            Some(vec!["[2001:db8::1]:443".to_string()])
        );
        assert!(request(r#","deny_net":null"#).is_err());
        assert!(
            serde_json::from_str::<super::types::CreateBoxRequest>(
                r#"{"image":"alpine","network":{"inbound":{"mode":"enabled","deny_net":[]}}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn outbound_response_retains_disabled_denies_and_empty_markers() {
        for denies in [serde_json::json!([]), serde_json::json!(["a.test"])] {
            let mut info = info_as_the_runtime_reports_it("running");
            info.network = Some(
                serde_json::from_value(serde_json::json!({
                    "outbound":{"mode":"disabled","allow_net":[],"deny_net":denies},
                    "inbound":{"mode":"disabled"}
                }))
                .unwrap(),
            );
            let value = serde_json::to_value(box_info_to_response(&info)).unwrap();
            assert_eq!(value["network"]["outbound"]["deny_net"], denies);
            assert!(value["network"]["inbound"].get("deny_net").is_none());
        }
    }

    #[test]
    fn build_box_options_accepts_nested_network_spec() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{
                "image": "alpine:latest",
                "network": {
                    "outbound": {
                        "mode": "enabled",
                        "allow_net": ["api.openai.com"]
                    },
                    "inbound": {
                        "mode": "disabled"
                    }
                }
            }"#,
        )
        .expect("nested network body must deserialize");
        let opts = build_box_options(&req).expect("build");
        match opts.network {
            NetworkSpec::Enabled { allow_net } => {
                assert_eq!(allow_net, vec!["api.openai.com"]);
            }
            NetworkSpec::Disabled => panic!("network should be enabled"),
        }
        assert!(matches!(opts.inbound_network, NetworkSpec::Disabled));
    }

    #[test]
    fn build_box_options_rejects_mixed_legacy_and_nested_network_spec() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{
                "image": "alpine:latest",
                "network": {
                    "mode": "enabled",
                    "outbound": {
                        "mode": "enabled",
                        "allow_net": ["api.openai.com"]
                    }
                }
            }"#,
        )
        .expect("mixed network body still deserializes for compatibility validation");
        let err = build_box_options(&req).expect_err("mixed network body must fail");
        assert!(
            matches!(err, boxlite::BoxliteError::InvalidArgument(ref msg) if msg.contains("either nested")),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_box_options_rejects_empty_legacy_allow_net_mixed_with_nested_network_spec() {
        let req: super::types::CreateBoxRequest = serde_json::from_str(
            r#"{
                "image": "alpine:latest",
                "network": {
                    "allow_net": [],
                    "outbound": {
                        "mode": "enabled"
                    }
                }
            }"#,
        )
        .expect("mixed network body still deserializes for compatibility validation");
        let err = build_box_options(&req).expect_err("mixed network body must fail");
        assert!(
            matches!(err, boxlite::BoxliteError::InvalidArgument(ref msg) if msg.contains("either nested")),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_box_options_guest_privilege_preserves_host_security() {
        for privileged in [false, true] {
            let req: CreateBoxRequest = serde_json::from_value(serde_json::json!({
                "image": "docker:27.5.1-dind",
                "advanced": {"privileged": privileged}
            }))
            .unwrap();
            let mut options = build_box_options(&req).unwrap();
            assert_eq!(options.advanced.security, Default::default());
            options.sanitize().unwrap();
            assert_eq!(options.advanced.privileged, privileged);
            assert!(options.advanced.capabilities().is_none());
        }
    }

    #[test]
    fn serve_guest_privilege_rejects_explicit_capability_overrides() {
        for capabilities in [
            serde_json::json!({}),
            serde_json::json!({"drop": ["NET_RAW"]}),
        ] {
            let req: CreateBoxRequest = serde_json::from_value(serde_json::json!({
                "image": "docker:27.5.1-dind",
                "advanced": {"privileged": true, "capabilities": capabilities}
            }))
            .unwrap();
            let mut options = build_box_options(&req).unwrap();
            assert!(matches!(
                options.sanitize(),
                Err(boxlite::BoxliteError::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn build_box_options_empty_body_lands_on_server_default_security() {
        // Bog-standard REST body. Server resolves security from its
        // own default; on Linux/macOS that's jailer-on (the standard
        // preset, post-flip).
        let json = r#"{"image": "alpine:latest"}"#;
        let req: super::types::CreateBoxRequest =
            serde_json::from_str(json).expect("body must deserialize");
        let opts = build_box_options(&req).expect("build_box_options");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(
            opts.advanced.security.jailer_enabled,
            "server default must be sandbox-on after the flip"
        );
    }

    #[test]
    fn create_box_request_rejects_client_supplied_security_preset() {
        // A malicious or careless client sends `security: "development"`
        // hoping to disable the jailer. `deny_unknown_fields` turns
        // that into a hard deserialize error, which the REST layer
        // surfaces as a 400 — there is no quiet fall-through.
        let json = r#"{"image": "alpine:latest", "security": "development"}"#;
        let msg = match serde_json::from_str::<super::types::CreateBoxRequest>(json) {
            Ok(_) => panic!("`security` must be rejected at deserialize"),
            Err(e) => e.to_string(),
        };
        assert!(
            msg.contains("unknown field") && msg.contains("security"),
            "expected deny-unknown-fields rejection mentioning `security`; got {msg}"
        );
    }

    #[test]
    fn create_box_request_rejects_client_supplied_security_settings() {
        // Same shape as the previous test but with a `security_settings`
        // struct. Also blocked at deserialize.
        let json = r#"{
            "image": "alpine:latest",
            "security_settings": {
                "jailer_enabled":  false,
                "seccomp_enabled": false,
                "uid": null,
                "gid": null,
                "new_pid_ns": false,
                "new_net_ns": false,
                "chroot_base": "/srv/boxlite",
                "chroot_enabled": false,
                "close_fds": false,
                "sanitize_env": false,
                "env_allowlist": [],
                "resource_limits": {},
                "sandbox_profile": null,
                "network_enabled": true
            }
        }"#;
        let msg = match serde_json::from_str::<super::types::CreateBoxRequest>(json) {
            Ok(_) => panic!("`security_settings` must be rejected at deserialize"),
            Err(e) => e.to_string(),
        };
        assert!(
            msg.contains("unknown field") && msg.contains("security_settings"),
            "expected deny-unknown-fields rejection mentioning `security_settings`; got {msg}"
        );
    }

    fn uploaded_v3_archive(box_options: serde_json::Value) -> Vec<u8> {
        let backing_path = b"/server/path/must-not-be-read";
        let mut disk = vec![0_u8; 1024];
        disk[0..4].copy_from_slice(&0x5146_49fbu32.to_be_bytes());
        disk[4..8].copy_from_slice(&3_u32.to_be_bytes());
        disk[8..16].copy_from_slice(&512_u64.to_be_bytes());
        disk[16..20].copy_from_slice(&(backing_path.len() as u32).to_be_bytes());
        disk[512..512 + backing_path.len()].copy_from_slice(backing_path);

        let manifest = serde_json::json!({
            "version": 3,
            "box_name": null,
            "image": "alpine:latest",
            "box_options": box_options,
            "guest_disk_checksum": "",
            "container_disk_checksum": "",
            "exported_at": "2026-07-26T00:00:00Z"
        });
        let manifest = serde_json::to_vec(&manifest).expect("serialize manifest");
        let mut archive = tar::Builder::new(Vec::new());

        for (name, bytes) in [
            ("manifest.json", manifest.as_slice()),
            ("disk.qcow2", disk.as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o600);
            header.set_size(bytes.len() as u64);
            header.set_cksum();
            archive
                .append_data(&mut header, name, bytes)
                .expect("append archive entry");
        }

        archive.finish().expect("finish archive");
        archive.into_inner().expect("archive bytes")
    }

    async fn upload_v3_archive(
        state: Arc<AppState>,
        box_options: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = handlers::advanced::import_box(
            State(state),
            axum::extract::Query(types::ImportQuery { name: None }),
            axum::body::Bytes::from(uploaded_v3_archive(box_options)),
        )
        .await;
        let status = response.status();
        let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let body = serde_json::from_slice(&response_body).expect("JSON response");
        (status, body)
    }

    async fn assert_uploaded_archive_rejected_before_provisioning(
        box_options: serde_json::Value,
        expected_message: &str,
    ) {
        let home = tempfile::tempdir().expect("runtime home");
        let runtime = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.path().join("boxlite"),
            ..Default::default()
        })
        .expect("local runtime");
        let state = Arc::new(AppState {
            runtime: runtime.clone(),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (control_status, control_error) =
            upload_v3_archive(state.clone(), serde_json::json!({})).await;
        assert_eq!(control_status, StatusCode::CONFLICT);
        assert_eq!(control_error["error"]["type"], "InvalidStateError");
        assert_eq!(control_error["error"]["code"], "invalid_state");
        assert!(
            control_error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("backing file reference")),
            "control upload must reach disk validation: {control_error}"
        );

        let (status, error) = upload_v3_archive(state, box_options).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["type"], "UnsupportedError");
        assert_eq!(error["error"]["code"], "unsupported");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(expected_message))
        );
        assert!(
            runtime.list_info().await.expect("list boxes").is_empty(),
            "rejected upload must not provision a box"
        );
        runtime.shutdown(Some(1)).await.expect("shutdown runtime");
    }

    #[tokio::test]
    async fn serve_import_rejects_nested_virtualization_archive_before_provisioning() {
        assert_uploaded_archive_rejected_before_provisioning(
            serde_json::json!({"advanced": {"nested_virtualization": true}}),
            "nested virtualization",
        )
        .await;
    }

    #[tokio::test]
    async fn serve_import_rejects_host_volume_archive_before_provisioning() {
        assert_uploaded_archive_rejected_before_provisioning(
            serde_json::json!({
                "volumes": [{
                    "host_path": "/",
                    "guest_path": "/host",
                    "read_only": false
                }]
            }),
            "volume mounts",
        )
        .await;
    }

    /// The managed-volume shape is refused by the same gate, and reaches it
    /// through the same deserialization — an archive naming someone else's
    /// volume must not provision a box either.
    #[tokio::test]
    async fn serve_import_rejects_managed_volume_archive_before_provisioning() {
        assert_uploaded_archive_rejected_before_provisioning(
            serde_json::json!({
                "volumes": [{
                    "managed_volume": "someone-elses-data",
                    "guest_path": "/data",
                    "read_only": false
                }]
            }),
            "volume mounts",
        )
        .await;
    }

    /// Build an `ActiveExecution` backed by a stub `Execution` whose
    /// stdout/stderr/result channels we control from the test.
    fn make_test_active() -> (
        Arc<ActiveExecution>,
        tokio::sync::mpsc::UnboundedSender<String>, // stdout driver
        tokio::sync::mpsc::UnboundedSender<String>, // stderr driver
        tokio::sync::mpsc::UnboundedSender<boxlite::ExecResult>, // result driver
    ) {
        let (exec, stdout_tx, stderr_tx, _stdin_rx, result_tx) =
            boxlite::Execution::stub("test-exec");
        let active = ActiveExecution::new("test-box".to_string(), SessionKind::Exec, exec, None);
        (active, stdout_tx, stderr_tx, result_tx)
    }

    // ---------------------------------------------------------------
    // Main session (container init) — `GET /boxes/{id}/attach`
    // ---------------------------------------------------------------

    /// Channel handles that keep a stub `Execution` alive. Dropping them
    /// closes the result channel, which the wait task reads as "process
    /// exited"; a main session under test must stay running.
    #[allow(dead_code)]
    struct StubChannels(
        tokio::sync::mpsc::UnboundedSender<String>,
        tokio::sync::mpsc::UnboundedSender<String>,
        tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        tokio::sync::mpsc::UnboundedSender<boxlite::ExecResult>,
    );

    fn stub_execution(id: &str) -> (Execution, StubChannels) {
        let (exec, stdout_tx, stderr_tx, stdin_rx, result_tx) = boxlite::Execution::stub(id);
        (
            exec,
            StubChannels(stdout_tx, stderr_tx, stdin_rx, result_tx),
        )
    }

    // A second `GET /boxes/{id}/attach` must reuse the registered main
    // session, never open a second one. The guest binds init's stdout to
    // the first Attach RPC and rejects later ones, so a second
    // `LiteBox::attach()` would return an Execution that never streams —
    // and would hand a second client a live attach slot. The registry
    // entry is the record that the session is already open, so the second
    // call must find it and get refused by `mark_connected()` (the 409).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_attach_reuses_main_session_and_never_reopens_it() {
        let mut executions: HashMap<String, Arc<ActiveExecution>> = HashMap::new();
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // A tenant exec on the same box must not be mistaken for the main
        // session — it is addressed by its own id and has its own slot.
        let (tenant, _tenant_channels) = stub_execution("exec-1");
        executions.insert(
            "exec-1".to_string(),
            ActiveExecution::new("box1".to_string(), SessionKind::Exec, tenant, None),
        );

        let (init, _init_channels) = stub_execution("container-1");
        let mut init = Some(init);
        let first = register_main_session(&mut executions, "box1", || {
            opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let init = init.take().expect("opener runs once");
            async move { Ok(init) }
        })
        .await
        .expect("first attach opens the main session");

        // Second attach: the opener here would produce a *different*
        // session. If it ever runs, we have opened a second guest stream.
        let (decoy, _decoy_channels) = stub_execution("container-DECOY");
        let mut decoy = Some(decoy);
        let second = register_main_session(&mut executions, "box1", || {
            opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let decoy = decoy.take().expect("opener runs once");
            async move { Ok(decoy) }
        })
        .await
        .expect("second attach resolves the main session");

        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second attach must reuse the registered main session, not open another one",
        );
        assert!(
            Arc::ptr_eq(&first, &second),
            "both attaches must resolve to the same ActiveExecution",
        );
        assert_eq!(
            second.execution().id(),
            "container-1",
            "the main session keeps the container id it was opened with",
        );
        assert!(
            executions.contains_key("container-1"),
            "the main session is registered under its container id, alongside tenant execs: {:?}",
            executions.keys().collect::<Vec<_>>(),
        );

        // The single-attach claim is what turns the reused entry into a
        // 409 for the second client, exactly as for an exec session.
        assert!(first.mark_connected().await, "first client claims the slot");
        assert!(
            !second.mark_connected().await,
            "a second client on an attached main session must be refused (409)",
        );
    }

    // The main session is found by box id — the container id is not
    // knowable to the caller. Exec sessions and other boxes' sessions must
    // never answer that lookup.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn find_main_session_matches_only_the_boxs_init_session() {
        let mut executions: HashMap<String, Arc<ActiveExecution>> = HashMap::new();

        let (exec, _exec_channels) = stub_execution("exec-1");
        executions.insert(
            "exec-1".to_string(),
            ActiveExecution::new("box1".to_string(), SessionKind::Exec, exec, None),
        );
        let (other_init, _other_channels) = stub_execution("container-2");
        executions.insert(
            "container-2".to_string(),
            ActiveExecution::new("box2".to_string(), SessionKind::Main, other_init, None),
        );

        assert!(
            find_main_session(&executions, "box1").is_none(),
            "box1 has only an exec session — attaching must open its main session, not adopt the exec",
        );

        let (init, _init_channels) = stub_execution("container-1");
        executions.insert(
            "container-1".to_string(),
            ActiveExecution::new("box1".to_string(), SessionKind::Main, init, None),
        );

        let found = find_main_session(&executions, "box1").expect("box1 main session");
        assert_eq!(
            found.execution().id(),
            "container-1",
            "must not return box2's main session",
        );
    }

    const STUB_BOX_ID: &str = "01HJK4TNRPQSXYZ8WM6NCVT9R5";
    /// The same box's user-defined name. The wire contract lets a client address
    /// a box by either, so both spellings belong in these tests.
    const STUB_BOX_NAME: &str = "swept-box";

    /// A running stub upstream, plus counters for the writes it is asked to make.
    struct StubUpstream {
        url: String,
        task: tokio::task::JoinHandle<()>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        deletes: Arc<std::sync::atomic::AtomicUsize>,
        execs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StubUpstream {
        fn stops(&self) -> usize {
            self.stops.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn deletes(&self) -> usize {
            self.deletes.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// How many times the guest was actually asked to run something.
        ///
        /// A gate that let a request through is only distinguishable from one
        /// the request never reached by whether the runtime call happened.
        fn execs(&self) -> usize {
            self.execs.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// An upstream that answers the box reads with one canned box, so a handler
    /// can be driven end to end without a VM.
    ///
    /// The box it reports is shaped like one created through `serve`: both
    /// deadlines are zero, because `build_box_options` withheld them from the
    /// runtime. `auto_resume` is a parameter because the resolvers disagree
    /// about it — one consults it, one consults the held AutoStop deadline —
    /// and that disagreement is what lets a test tell them apart.
    async fn stub_upstream(status: &'static str, auto_resume: bool) -> StubUpstream {
        stub_upstream_with_pending_exec(status, auto_resume, None).await
    }

    async fn stub_upstream_with_pending_exec(
        status: &'static str,
        auto_resume: bool,
        exec_started: Option<Arc<tokio::sync::Notify>>,
    ) -> StubUpstream {
        fn canned_box(status: &str, auto_resume: bool) -> serde_json::Value {
            serde_json::json!({
                "box_id": STUB_BOX_ID,
                "name": STUB_BOX_NAME,
                "status": status,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "pid": null,
                "image": "alpine:latest",
                "cpus": 1,
                "memory_mib": 512,
                "auto_stop": 0,
                "auto_delete": 0,
                "auto_resume": auto_resume,
            })
        }

        let deletes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let execs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/v1/boxes/{id}/exec",
                axum::routing::post({
                    let execs = Arc::clone(&execs);
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let execs = Arc::clone(&execs);
                        let exec_started = exec_started.clone();
                        async move {
                            if id == STUB_BOX_ID || id == STUB_BOX_NAME {
                                execs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                if let Some(started) = exec_started {
                                    started.notify_one();
                                    std::future::pending::<()>().await;
                                }
                            }
                            // The reply shape does not matter: the counter is the
                            // whole point, and every caller here is proving only
                            // that the request got this far.
                            StatusCode::INTERNAL_SERVER_ERROR.into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1/boxes",
                axum::routing::get(move || async move {
                    Json(serde_json::json!({ "boxes": [canned_box(status, auto_resume)] }))
                })
                // Creation reports the box back with both deadlines at zero,
                // exactly as the real runtime does once `build_box_options` has
                // withheld them — so a test can tell a stored policy from an
                // echoed one.
                .post(move |_body: Json<serde_json::Value>| async move {
                    (StatusCode::CREATED, Json(canned_box(status, auto_resume)))
                }),
            )
            .route(
                "/v1/boxes/{id}/stop",
                axum::routing::post({
                    let stops = Arc::clone(&stops);
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let stops = Arc::clone(&stops);
                        async move {
                            // Gated on the id like the sibling delete, so the
                            // counter says which box was stopped and not merely
                            // that something was.
                            if id == STUB_BOX_ID || id == STUB_BOX_NAME {
                                stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                Json(canned_box("stopped", auto_resume)).into_response()
                            } else {
                                StatusCode::NOT_FOUND.into_response()
                            }
                        }
                    }
                }),
            )
            .route(
                "/v1/boxes/{id}",
                axum::routing::get(
                    // Answers to either spelling with the same box, reporting its
                    // canonical id — which is what the real runtime does, since
                    // it resolves a name before returning info. A stub that
                    // echoed the requested spelling back as `box_id` would hide
                    // exactly the id-vs-name bugs these tests exist to catch.
                    move |axum::extract::Path(id): axum::extract::Path<String>| async move {
                        if id == STUB_BOX_ID || id == STUB_BOX_NAME {
                            Json(canned_box(status, auto_resume)).into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    },
                )
                .delete({
                    let deletes = Arc::clone(&deletes);
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let deletes = Arc::clone(&deletes);
                        async move {
                            if id == STUB_BOX_ID || id == STUB_BOX_NAME {
                                deletes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                StatusCode::NO_CONTENT.into_response()
                            } else {
                                StatusCode::NOT_FOUND.into_response()
                            }
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        StubUpstream {
            url: format!("http://127.0.0.1:{port}"),
            task,
            stops,
            deletes,
            execs,
        }
    }

    /// Serve the guarded app, as `execute` does for a loopback bind, and send
    /// one raw HTTP/1.1 request carrying `headers`. Returns the status code.
    /// Raw bytes, because HTTP clients fill `Host` in from the URL.
    async fn guarded_status(method: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let guard = browser_guard::BrowserGuard::new(LOCAL_SERVE_HOST, &[]);
        let app = serve_app(Arc::new(lifecycle_state()), guard);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut request = format!("{method} {path} HTTP/1.1\r\n");
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("connection"))
        {
            request.push_str("Connection: close\r\n");
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        // Only the status line: an accepted upgrade keeps the socket open, and
        // a handler stuck behind the request would never finish the response.
        let mut status_line = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), async {
            let mut byte = [0u8; 1];
            while !status_line.ends_with(b"\r\n") {
                if stream.read(&mut byte).await.unwrap() == 0 {
                    break;
                }
                status_line.push(byte[0]);
            }
        })
        .await;
        server.abort();
        if read.is_err() {
            return 0; // no answer: the request got past the guard
        }

        let status_line = String::from_utf8_lossy(&status_line);
        status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no HTTP status in {status_line:?}"))
    }

    /// A DNS-rebinding page reaches the loopback socket but still names its
    /// own domain in `Host`; the served app must refuse it.
    #[tokio::test]
    async fn serve_refuses_a_rebound_host() {
        let status = guarded_status("GET", "/v1/config", &[("Host", "evil.example:8100")]).await;
        assert_eq!(status, 403);
    }

    /// Browsers apply no CORS to WebSocket upgrades, so a cross-site page can
    /// open the attach socket unless the server checks `Origin` itself.
    #[tokio::test]
    async fn serve_refuses_a_cross_site_websocket_upgrade() {
        let status = guarded_status(
            "GET",
            "/v1/boxes/some-box/attach",
            &[
                ("Host", "127.0.0.1:8100"),
                ("Origin", "http://evil.example"),
                ("Upgrade", "websocket"),
                ("Connection", "Upgrade"),
                ("Sec-WebSocket-Version", "13"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ],
        )
        .await;
        assert_eq!(status, 403);
    }

    /// A cross-site form POST needs no preflight, so the browser sends it; the
    /// server must refuse it by `Origin` before it can stop a box.
    #[tokio::test]
    async fn serve_refuses_a_cross_site_post() {
        let status = guarded_status(
            "POST",
            "/v1/boxes/some-box/stop",
            &[
                ("Host", "127.0.0.1:8100"),
                ("Origin", "http://evil.example"),
                ("Content-Length", "0"),
            ],
        )
        .await;
        assert_eq!(status, 403);
    }

    /// SDK and CLI requests carry a loopback `Host` and no `Origin`; the guard
    /// must leave them alone.
    #[tokio::test]
    async fn serve_admits_a_loopback_client_without_origin() {
        let status = guarded_status("GET", "/v1/config", &[("Host", "127.0.0.1:8100")]).await;
        assert_eq!(status, 200);
    }

    /// Serve the guarded app with `--api-key s3cret` and return its base URL.
    async fn serve_with_key() -> (String, tokio::task::JoinHandle<()>) {
        let mut state = lifecycle_state();
        state.api_key = Some("s3cret".to_string());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let guard = browser_guard::BrowserGuard::new(LOCAL_SERVE_HOST, &[]);
        let app = serve_app(Arc::new(state), guard);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    /// A browser cannot put the API key on a WebSocket upgrade, so it signs in
    /// once and the cookie it receives stands in for the key on every route.
    #[tokio::test]
    async fn console_sign_in_issues_a_cookie_that_authorizes_the_api() {
        let (url, server) = serve_with_key().await;
        let client = reqwest::Client::new();

        let anonymous = client.get(format!("{url}/v1/me")).send().await.unwrap();
        assert_eq!(anonymous.status(), 401);

        let wrong = client
            .post(format!("{url}/ui/session"))
            .json(&serde_json::json!({"token": "guess"}))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong.status(), 401);
        assert!(wrong.headers().get("set-cookie").is_none());

        let signed_in = client
            .post(format!("{url}/ui/session"))
            .json(&serde_json::json!({"token": "s3cret"}))
            .send()
            .await
            .unwrap();
        assert_eq!(signed_in.status(), 204);
        let set_cookie = signed_in.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
        let cookie = set_cookie.split(';').next().unwrap().to_string();

        let with_cookie = client
            .get(format!("{url}/v1/me"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_ne!(
            with_cookie.status(),
            401,
            "the session cookie must authorize the API"
        );

        let status: serde_json::Value = client
            .get(format!("{url}/ui/session"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["key_required"], true);
        assert_eq!(status["signed_in"], true);

        client
            .delete(format!("{url}/ui/session"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        let after_sign_out = client
            .get(format!("{url}/v1/me"))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(after_sign_out.status(), 401);
        server.abort();
    }

    /// The page and its files hold no data, so they load before sign-in;
    /// they carry a same-origin content security policy.
    #[tokio::test]
    async fn console_page_loads_without_a_key() {
        let (url, server) = serve_with_key().await;
        let page = reqwest::get(format!("{url}/")).await.unwrap();
        assert_eq!(page.status(), 200);
        assert!(
            page.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("default-src 'self'")
        );
        assert!(page.text().await.unwrap().contains("/ui/app.js"));
        let script = reqwest::get(format!("{url}/ui/app.js")).await.unwrap();
        assert_eq!(script.status(), 200);
        server.abort();
    }

    #[tokio::test]
    async fn console_favicons_load_before_sign_in() {
        let (url, server) = serve_with_key().await;
        let ico = reqwest::get(format!("{url}/favicon.ico")).await.unwrap();
        assert_eq!(ico.status(), StatusCode::OK);
        assert_eq!(ico.headers()["content-type"], "image/x-icon");
        assert!(ico.bytes().await.unwrap().starts_with(&[0, 0, 1, 0]));

        let svg = reqwest::get(format!("{url}/ui/favicon.svg")).await.unwrap();
        assert_eq!(svg.status(), StatusCode::OK);
        assert_eq!(svg.headers()["content-type"], "image/svg+xml");

        let html = reqwest::get(&url).await.unwrap().text().await.unwrap();
        let fallback = html.find(r#"href="/favicon.ico" sizes="32x32""#).unwrap();
        assert!(fallback < html.find(r#"href="/ui/favicon.svg""#).unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn outbound_rejects_conditions_before_box_lookup() {
        let (url, task) = serve_router(Arc::new(lifecycle_state())).await;
        for name in ["If-Match", "X-Boxlite-Outbound-Revision"] {
            for value in ["", "*", "old", "old, new"] {
                let response = reqwest::Client::new()
                    .put(format!("{url}/v1/boxes/missing/network/outbound"))
                    .header(name, value)
                    .json(&serde_json::json!({"mode":"enabled"}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name} {value}");
            }
        }
        task.abort();
    }

    /// Serve `state` on an ephemeral port and return its base URL.
    async fn serve_router(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a real VM and alpine image"]
    async fn upload_duplicate_entries_return_conflict() {
        let home = tempfile::tempdir().unwrap();
        let runtime = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.path().join("boxlite"),
            ..Default::default()
        })
        .unwrap();
        let litebox = runtime
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        litebox.start().await.unwrap();
        let id = litebox.id().to_string();
        let state = Arc::new(AppState {
            runtime: runtime.clone(),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let mut archive = tar::Builder::new(Vec::new());
        for bytes in [b"first".as_slice(), b"second".as_slice()] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, "x.txt", bytes).unwrap();
        }
        let response = handlers::files::upload_files(
            State(state),
            axum::extract::Path(id.clone()),
            axum::extract::Query(
                serde_json::from_value(serde_json::json!({
                    "path": "/root/", "overwrite": false
                }))
                .unwrap(),
            ),
            axum::body::Body::from(archive.into_inner().unwrap()),
        )
        .await;
        let status = response.status();
        if status != StatusCode::CONFLICT {
            runtime.remove(&id, true).await.unwrap();
            assert_eq!(status, StatusCode::CONFLICT);
        }
        let output = home.path().join("x.txt");
        litebox
            .copy_out("/root/x.txt", &output, Default::default())
            .await
            .unwrap();
        let bytes = std::fs::read(output).unwrap();
        runtime.remove(&id, true).await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(bytes, b"first");
    }

    /// `rt.images()` on a REST runtime pointed at `serve` reaches the cache of
    /// the runtime `serve` runs, each call on its own route.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn images_over_http_reach_the_local_cache() {
        let home = tempfile::tempdir().expect("runtime home");
        let local = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.path().join("boxlite"),
            ..Default::default()
        })
        .expect("local runtime");
        let state = Arc::new(AppState {
            runtime: local.clone(),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (url, server) = serve_router(state).await;
        let remote =
            BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(url)).expect("rest runtime");
        let images = remote.images().expect("image handle");

        assert!(images.list().await.expect("list").is_empty());

        // The name crosses as one encoded segment; the cache's refusal names it.
        let missing = images.get("quay.io/acme/app").await.unwrap_err();
        assert!(
            matches!(missing, boxlite::BoxliteError::NotFound(_)),
            "{missing}"
        );
        assert!(
            missing.to_string().contains("quay.io/acme/app"),
            "{missing}"
        );
        let gone = images.remove("quay.io/acme/app").await.unwrap_err();
        assert!(matches!(gone, boxlite::BoxliteError::NotFound(_)), "{gone}");

        // Read as an image name, "usage" would be refused as an invalid
        // argument; on its own route the cache answers that it has no usage.
        let usage = images.usage().await.unwrap_err();
        assert!(
            matches!(usage, boxlite::BoxliteError::Unsupported(_)),
            "{usage}"
        );

        // The cache keeps no catalog of aliases, so creation is refused on its route
        // rather than read as some other request.
        let digest = format!("sha256:{}", "a".repeat(64));
        let moved = images
            .create_alias("quay.io/acme/app", "stable", &digest)
            .await
            .unwrap_err();
        assert!(
            matches!(moved, boxlite::BoxliteError::Unsupported(_)),
            "{moved}"
        );

        server.abort();
        local.shutdown(Some(1)).await.expect("shutdown runtime");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn volume_crud_http_contract_uses_canonical_ids() {
        let home = tempfile::tempdir().expect("runtime home");
        let local = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.path().join("boxlite"),
            ..Default::default()
        })
        .expect("local runtime");
        let state = Arc::new(AppState {
            runtime: local.clone(),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(state).await;
        let client = reqwest::Client::new();

        let created: serde_json::Value = client
            .post(format!("{base}/v1/volumes"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(created["name"].as_str().unwrap(), id);
        assert_eq!(created["state"].as_str().unwrap(), "ready");
        assert_eq!(created["size_bytes"], serde_json::Value::Null);
        assert!(created.get("host_path").is_none());

        let named: serde_json::Value = client
            .post(format!("{base}/v1/volumes"))
            .json(&serde_json::json!({"name": "workspace"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let named_id = named["id"].as_str().unwrap().to_owned();
        assert_eq!(named["name"], "workspace");
        assert_ne!(named_id, "workspace");
        assert_eq!(named["updated_at"], named["created_at"]);

        let duplicate = client
            .post(format!("{base}/v1/volumes"))
            .json(&serde_json::json!({"name": "workspace"}))
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate.status(), reqwest::StatusCode::CONFLICT);

        let uuid_name = client
            .post(format!("{base}/v1/volumes"))
            .json(&serde_json::json!({"name": id}))
            .send()
            .await
            .unwrap();
        assert_eq!(uuid_name.status(), reqwest::StatusCode::BAD_REQUEST);

        let fetched: serde_json::Value = client
            .get(format!("{base}/v1/volumes/{named_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(fetched["id"], named["id"]);
        assert_eq!(fetched["name"], "workspace");
        let by_name = client
            .get(format!("{base}/v1/volumes/workspace"))
            .send()
            .await
            .unwrap();
        assert_eq!(by_name.status(), reqwest::StatusCode::BAD_REQUEST);

        let listed: serde_json::Value = client
            .get(format!("{base}/v1/volumes"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let listed_ids = listed["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|volume| volume["id"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            listed_ids,
            std::collections::HashSet::from([id.as_str(), named_id.as_str()])
        );

        for volume_id in [&id, &named_id] {
            let removed = client
                .delete(format!("{base}/v1/volumes/{volume_id}"))
                .send()
                .await
                .unwrap();
            assert_eq!(removed.status(), reqwest::StatusCode::NO_CONTENT);
        }
        let missing = client
            .delete(format!("{base}/v1/volumes/{id}?force=false"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        let missing_forced = client
            .delete(format!("{base}/v1/volumes/{id}?force=true"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_forced.status(), reqwest::StatusCode::NO_CONTENT);

        server.abort();
        local.shutdown(Some(1)).await.expect("shutdown runtime");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rest_mounts_reach_local_runtime_and_register_volume_holders() {
        let home = tempfile::tempdir().expect("runtime home");
        let local = BoxliteRuntime::new_for_test(boxlite::BoxliteOptions {
            home_dir: home.path().join("boxlite"),
            ..Default::default()
        })
        .expect("local runtime");
        let state = Arc::new(AppState {
            runtime: local.clone(),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(state).await;
        let remote = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(base.clone()))
            .expect("rest runtime");
        let client = reqwest::Client::new();
        let volumes = remote.volumes().expect("volume handle");
        let typed_volume = volumes.create(Some("typed")).await.expect("typed volume");
        let legacy_volume = volumes.create(Some("legacy")).await.expect("legacy volume");
        std::fs::create_dir_all(
            home.path()
                .join("boxlite/volumes")
                .join(&typed_volume.id)
                .join("_data/team/backend"),
        )
        .expect("typed mount subdirectory");

        let typed = BoxOptions {
            mounts: vec![MountSpec {
                read_only: true,
                sub_path: Some("team/backend".into()),
                ..MountSpec::volume_mount("typed", "/workspace")
            }],
            ..Default::default()
        };
        let legacy = BoxOptions {
            volumes: vec![VolumeSpec {
                read_only: true,
                ..VolumeSpec::managed_volume("legacy", "/workspace")
            }],
            ..Default::default()
        };
        let missing_subdirectory = BoxOptions {
            mounts: vec![MountSpec {
                sub_path: Some("missing".into()),
                ..MountSpec::volume_mount("typed", "/workspace")
            }],
            ..Default::default()
        };
        let error = remote
            .create(missing_subdirectory, Some("missing-sub-path".into()))
            .await
            .err()
            .expect("a missing typed-mount subdirectory must cross the REST boundary");
        assert!(
            matches!(error, boxlite::BoxliteError::NotFound(_)),
            "{error:?}"
        );
        let not_created = client
            .get(format!("{base}/v1/boxes/missing-sub-path"))
            .send()
            .await
            .unwrap();
        assert_eq!(not_created.status(), reqwest::StatusCode::NOT_FOUND);

        for (name, volume, options) in [
            ("typed-box", &typed_volume, typed),
            ("legacy-box", &legacy_volume, legacy),
        ] {
            let litebox = remote
                .create(options, Some(name.to_string()))
                .await
                .expect("REST create must preserve the volume mount");
            let held = client
                .delete(format!("{base}/v1/volumes/{}?force=true", volume.id))
                .send()
                .await
                .unwrap();
            assert_eq!(held.status(), reqwest::StatusCode::CONFLICT);

            let removed = client
                .delete(format!("{base}/v1/boxes/{}", litebox.id()))
                .send()
                .await
                .unwrap();
            assert_eq!(removed.status(), reqwest::StatusCode::NO_CONTENT);
            let remaining = client
                .get(format!("{base}/v1/volumes/{}", volume.id))
                .send()
                .await
                .unwrap();
            assert_eq!(remaining.status(), reqwest::StatusCode::OK);
        }

        server.abort();
        local.shutdown(Some(1)).await.expect("shutdown runtime");
    }

    /// Reading a box back over HTTP must report the deadlines `serve` holds.
    ///
    /// `box_response` being correct is not enough — the defect this guards is a
    /// handler that does not call it. Rust lets these handlers reach
    /// `box_info_to_response` directly from their parent module, so rewiring one
    /// back to it compiles clean; only driving the real route catches it.
    ///
    /// Both read shapes are driven: the single value and the list's loop. The
    /// remaining sites (`start`, `stop`, `clone`, `import`) build their response
    /// from the same single value, but only after an operation a stub upstream
    /// cannot stand in for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reading_a_box_over_http_reports_the_deadlines_serve_holds() {
        let upstream = stub_upstream("stopped", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 900,
                    auto_delete: 604_800,
                },
            )
            .await;
        let (base, server) = serve_router(Arc::clone(&state)).await;
        let client = reqwest::Client::new();

        let one: serde_json::Value = client
            .get(format!("{base}/v1/boxes/{STUB_BOX_ID}"))
            .send()
            .await
            .expect("request must reach the server")
            .json()
            .await
            .expect("a box body");
        assert_eq!(
            one["auto_stop"], 900,
            "GET must report the AutoStop deadline serve is sweeping, not the runtime's zero"
        );
        assert_eq!(
            one["auto_delete"], 604_800,
            "GET must report the AutoDelete deadline serve is sweeping, not the runtime's zero"
        );

        let listed: serde_json::Value = client
            .get(format!("{base}/v1/boxes"))
            .send()
            .await
            .expect("request must reach the server")
            .json()
            .await
            .expect("a list body");
        assert_eq!(
            listed["boxes"][0]["auto_stop"], 900,
            "the list must report the same deadlines the single read does"
        );
        assert_eq!(listed["boxes"][0]["auto_delete"], 604_800);

        server.abort();
        upstream.task.abort();
    }

    /// Removing a box by name must forget the deadline filed under its id.
    ///
    /// `retain_known_boxes` prunes the idle clock but deliberately never touches
    /// the deadline map, so an entry missed here is missed for the life of the
    /// process. Driven by name specifically: forgetting the spelling the request
    /// used is what leaves the id-keyed entry behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_box_by_name_forgets_the_deadline_filed_under_its_id() {
        let upstream = stub_upstream("stopped", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 900,
                    auto_delete: 604_800,
                },
            )
            .await;
        let (base, server) = serve_router(Arc::clone(&state)).await;

        let response = reqwest::Client::new()
            .delete(format!("{base}/v1/boxes/{STUB_BOX_NAME}"))
            .send()
            .await
            .expect("request must reach the server");
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "the box must actually have been removed, or the forget is untested"
        );

        assert_eq!(
            upstream.deletes(),
            1,
            "the box must have been removed upstream, not just forgotten locally"
        );
        assert!(
            !state.lifecycle.read().await.contains_key(STUB_BOX_ID),
            "the deadline outlived the box it belonged to"
        );
        server.abort();
        upstream.task.abort();
    }

    /// The sweep itself must reach the runtime, not just decide correctly.
    ///
    /// `decide_lifecycle`, the busy set, the aliasing and the idle seeding are
    /// each covered in isolation; this is the loop that wires them to
    /// `list_info` and `remove`. Without it, every part could be right while
    /// nothing is ever actually swept.
    ///
    /// This drives the AutoDelete arm; `the_sweep_stops_a_box_idle_past_its_
    /// window` drives the Stop arm. `last_updated` on the canned box is long
    /// past, so the deadline below is comfortably elapsed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_sweep_removes_a_box_whose_delete_deadline_has_passed() {
        let upstream = stub_upstream("stopped", true).await;
        let state = AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        };
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 0,
                    auto_delete: 60,
                },
            )
            .await;

        run_lifecycle_once(&state, Instant::now()).await;

        assert_eq!(
            upstream.deletes(),
            1,
            "a box at rest past its AutoDelete window must actually be removed"
        );
        assert!(
            !state.lifecycle.read().await.contains_key(STUB_BOX_ID),
            "a removed box must not keep its deadline"
        );
        upstream.task.abort();
    }

    /// Creating a box over the wire must actually file its deadlines.
    ///
    /// `create_box`'s `set_lifecycle` is the only production write to the
    /// lifecycle map — every other caller is a test seeding it by hand. Delete
    /// that one line and the whole feature goes inert while the suite stays
    /// green: no box acquires a deadline, every read reports zero, and the sweep
    /// never acts. Nothing else here can catch that, so this drives the real
    /// route and checks both the response and the map behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn creating_a_box_over_http_files_the_deadlines_it_asked_for() {
        let upstream = stub_upstream("running", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(Arc::clone(&state)).await;

        let created: serde_json::Value = reqwest::Client::new()
            .post(format!("{base}/v1/boxes"))
            .json(&serde_json::json!({
                "image": "alpine:latest",
                "auto_stop": 900,
                "auto_delete": 604_800,
            }))
            .send()
            .await
            .expect("request must reach the server")
            .json()
            .await
            .expect("a box body");

        assert_eq!(
            created["auto_stop"], 900,
            "the create response must echo the policy, not the runtime's zero"
        );
        assert_eq!(created["auto_delete"], 604_800);
        assert_eq!(
            state
                .lifecycle
                .read()
                .await
                .get(STUB_BOX_ID)
                .map(|entry| entry.policy),
            Some(LifecyclePolicy {
                auto_stop: 900,
                auto_delete: 604_800,
            }),
            "the sweep reads this map; a policy that never lands here is never enforced"
        );

        server.abort();
        upstream.task.abort();
    }

    /// A box addressed by a name that needs escaping must still count as used.
    ///
    /// The idle clock is written from the raw request path and read from the
    /// decoded `BoxInfo.name`, so without decoding at the write site the two
    /// spellings never meet and a box in continuous use is swept as idle. The
    /// contract's `name` pattern forbids a name that needs escaping, but `serve`
    /// does not enforce it, so such a name reaches this code.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activity_on_an_escaped_name_lands_under_the_name_the_sweep_reads() {
        let upstream = stub_upstream("running", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(Arc::clone(&state)).await;

        let _ = reqwest::Client::new()
            .post(format!("{base}/v1/boxes/my%20box/exec"))
            .json(&serde_json::json!({"command": "echo"}))
            .send()
            .await
            .expect("request must reach the server");

        // A legal name, escaped anyway. Percent-encoding an unreserved character
        // is allowed, so this case does not depend on the contract's `name`
        // pattern going unenforced — it would still arrive if that gap closed.
        let _ = reqwest::Client::new()
            .post(format!("{base}/v1/boxes/swept%2Dbox/exec"))
            .json(&serde_json::json!({"command": "echo"}))
            .send()
            .await
            .expect("request must reach the server");

        let clocks = state.last_activity.read().await;
        assert!(
            clocks.contains_key("my box"),
            "the stamp must be filed under the decoded name the sweep looks for, \
             not the escaped spelling: {:?}",
            clocks.keys().collect::<Vec<_>>()
        );
        assert!(
            clocks.contains_key(STUB_BOX_NAME),
            "an escaped unreserved character must decode too: {:?}",
            clocks.keys().collect::<Vec<_>>()
        );

        drop(clocks);
        server.abort();
        upstream.task.abort();
    }

    /// AutoResume must be enforced by the routes, not merely decided correctly.
    ///
    /// `autoresume_allows` is exhaustively unit-tested, but that says nothing
    /// about whether any handler consults it: `get_or_resume_box` and
    /// `get_or_fetch_box` have identical signatures, so rewiring a route to the
    /// ungated one compiles clean and every predicate test stays green. Only
    /// driving the route catches it. The body is asserted too, because a 409
    /// alone would not distinguish this gate from the metrics one.
    ///
    /// All four call sites are driven, because each handler resolves for itself
    /// and rewiring any one of them alone is invisible to the others' tests:
    /// `exec`, both halves of `files` (upload and download are separate
    /// handlers on one route), and `attach`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_box_with_autoresume_off_refuses_the_routes_that_would_wake_it() {
        let upstream = stub_upstream("stopped", false).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(Arc::clone(&state)).await;
        let client = reqwest::Client::new();

        let exec = client
            .post(format!("{base}/v1/boxes/{STUB_BOX_ID}/exec"))
            .json(&serde_json::json!({"command": "echo"}))
            .send()
            .await
            .expect("request must reach the server");
        assert_eq!(
            exec.status().as_u16(),
            409,
            "exec must not implicitly wake a box whose caller disabled AutoResume"
        );
        let body = exec.text().await.expect("an error body");
        assert!(
            body.contains("has AutoResume disabled"),
            "the refusal must be the AutoResume gate, not another 409: {body}"
        );

        let download = client
            .get(format!("{base}/v1/boxes/{STUB_BOX_ID}/files?path=/tmp"))
            .send()
            .await
            .expect("request must reach the server");
        assert_eq!(
            download.status().as_u16(),
            409,
            "reading files must be gated too; it drives the guest just as exec does"
        );
        assert!(
            download
                .text()
                .await
                .expect("an error body")
                .contains("has AutoResume disabled"),
            "the refusal must be the AutoResume gate, not another 409"
        );

        let upload = client
            .put(format!("{base}/v1/boxes/{STUB_BOX_ID}/files?path=/tmp/x"))
            .body(Vec::new())
            .send()
            .await
            .expect("request must reach the server");
        assert_eq!(
            upload.status().as_u16(),
            409,
            "writing files is a separate handler and resolves for itself"
        );
        assert!(
            upload
                .text()
                .await
                .expect("an error body")
                .contains("has AutoResume disabled"),
            "the refusal must be the AutoResume gate, not another 409"
        );

        // Attach goes through a fourth resolver, and its `WebSocketUpgrade`
        // extractor rejects a plain GET before the handler runs — so the refusal
        // is only observable through a real handshake.
        let ws_url = base.replacen("http://", "ws://", 1);
        let refused =
            tokio_tungstenite::connect_async(format!("{ws_url}/v1/boxes/{STUB_BOX_ID}/attach"))
                .await
                .expect_err("the handshake must be refused, not completed");
        match refused {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(
                    response.status().as_u16(),
                    409,
                    "attach must not implicitly wake the box either"
                );
                // tungstenite fills this from whatever it had already buffered
                // past the response headers, so in principle a split write
                // would leave it empty. Asserted unconditionally anyway: the
                // body does arrive over loopback, and tolerating an empty one
                // would quietly reduce this to a status-only check the day it
                // stopped. A flake here is worth more than a silent downgrade.
                let body = String::from_utf8_lossy(response.body().as_deref().unwrap_or_default())
                    .into_owned();
                assert!(
                    body.contains("has AutoResume disabled"),
                    "the refusal must be the AutoResume gate, not the already-attached 409: {body}"
                );
            }
            other => panic!("expected an HTTP refusal, got {other:?}"),
        }

        server.abort();
        upstream.task.abort();
    }

    /// ...and must not refuse when the caller left AutoResume on.
    ///
    /// Without this the test above passes just as well against a route that
    /// answers 409 unconditionally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_box_with_autoresume_on_is_not_refused() {
        let upstream = stub_upstream("stopped", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        let (base, server) = serve_router(Arc::clone(&state)).await;

        let exec = reqwest::Client::new()
            .post(format!("{base}/v1/boxes/{STUB_BOX_ID}/exec"))
            .json(&serde_json::json!({"command": "echo"}))
            .send()
            .await
            .expect("request must reach the server");
        assert_ne!(
            exec.status().as_u16(),
            409,
            "AutoResume was enabled; the wake must not have been refused"
        );
        // A non-409 alone would also be satisfied by a request that never
        // reached the gate at all. What proves it was let *through* is that the
        // runtime went on to ask the guest to run something.
        assert_eq!(
            upstream.execs(),
            1,
            "the request must have reached the guest, not merely avoided a 409"
        );

        server.abort();
        upstream.task.abort();
    }

    /// The Stop arm, likewise driven end to end.
    ///
    /// This one goes through `runtime.get` and `LiteBox::stop` rather than a
    /// bare delete, so it covers the longer of the two paths out of
    /// `decide_lifecycle`. The box has never been seen by this server, so
    /// `idle_or_seed` would normally seed it at zero and spare it — the clock is
    /// pre-stamped far enough back to put it past its window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_sweep_stops_a_box_idle_past_its_window() {
        let upstream = stub_upstream("running", true).await;
        let state = AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        };
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 60,
                    auto_delete: 0,
                },
            )
            .await;
        let now = Instant::now();
        state
            .last_activity
            .write()
            .await
            .insert(STUB_BOX_ID.to_string(), now - Duration::from_secs(600));

        run_lifecycle_once(&state, now).await;

        assert_eq!(
            upstream.stops(),
            1,
            "a running box idle past its AutoStop window must actually be stopped"
        );
        upstream.task.abort();
    }

    /// ...and must leave a box alone that is still inside its window.
    ///
    /// Without this the test above passes just as well against a sweep that
    /// stops unconditionally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_sweep_leaves_a_box_still_inside_its_idle_window() {
        let upstream = stub_upstream("running", true).await;
        let state = AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        };
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 600,
                    auto_delete: 0,
                },
            )
            .await;
        let now = Instant::now();
        state
            .last_activity
            .write()
            .await
            .insert(STUB_BOX_ID.to_string(), now - Duration::from_secs(60));

        run_lifecycle_once(&state, now).await;

        assert_eq!(
            upstream.stops(),
            0,
            "the sweep stopped a box that had been used inside its window"
        );
        upstream.task.abort();
    }

    /// ...and must leave a box alone whose delete deadline has not passed.
    ///
    /// Without this the delete test passes just as well against a sweep that
    /// removes unconditionally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_sweep_leaves_a_box_whose_deadline_has_not_passed() {
        let upstream = stub_upstream("stopped", true).await;
        let state = AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        };
        // The canned box's `last_updated` is a fixed date in the past, so its
        // time at rest grows as the calendar does. A century-long window
        // out-reaches that for the life of this test.
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 0,
                    auto_delete: 60 * 60 * 24 * 365 * 100,
                },
            )
            .await;

        run_lifecycle_once(&state, Instant::now()).await;

        assert_eq!(
            upstream.deletes(),
            0,
            "the sweep removed a box that was still inside its AutoDelete window"
        );
        assert!(
            state.lifecycle.read().await.contains_key(STUB_BOX_ID),
            "a box that was not removed must keep its deadline"
        );
        upstream.task.abort();
    }

    /// A metrics scrape must be refused rather than wake a box the sweep would
    /// stop again — checked through the real route, not the predicate.
    ///
    /// The stub box has `auto_resume: true`, so the AutoResume resolver would
    /// let this through; only the metrics resolver refuses it. That is exactly
    /// the rewiring that would silently restore the thrash loop.
    ///
    /// Both spellings are driven. The deadline is filed under the box's id, but
    /// the path segment may be a user-defined name — so a lookup keyed off the
    /// segment reads no deadline for the name and wakes the box, and only the
    /// name half of this test can see that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scraping_metrics_will_not_wake_a_box_the_sweep_would_stop() {
        let upstream = stub_upstream("stopped", true).await;
        let state = Arc::new(AppState {
            runtime: BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(upstream.url.clone()))
                .expect("rest runtime"),
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });
        state
            .set_lifecycle(
                STUB_BOX_ID,
                LifecyclePolicy {
                    auto_stop: 900,
                    auto_delete: 604_800,
                },
            )
            .await;
        let (base, server) = serve_router(Arc::clone(&state)).await;

        for spelling in [STUB_BOX_ID, STUB_BOX_NAME] {
            let response = reqwest::Client::new()
                .get(format!("{base}/v1/boxes/{spelling}/metrics"))
                .send()
                .await
                .expect("request must reach the server");
            assert_eq!(
                response.status().as_u16(),
                409,
                "a scrape addressed by {spelling:?} must be refused, not answered by booting the box"
            );
            let body = response.text().await.expect("an error body");
            assert!(
                body.contains("a metrics scrape does not start a box"),
                "the refusal must be the metrics rule, not the AutoResume gate: {body}"
            );

            assert!(
                !state.last_activity.read().await.contains_key(spelling),
                "a scrape must not stamp the idle clock either"
            );
        }
        server.abort();
        upstream.task.abort();
    }

    /// An unauthenticated request must not stamp a box's idle clock.
    ///
    /// This rests entirely on layer order: axum applies `.layer()` calls in
    /// reverse, so `require_api_key` is added last to end up outermost and
    /// short-circuit before `record_activity` runs. Swapping the two adjacent
    /// calls inverts it silently, and any caller could then hold someone else's
    /// box open past its AutoStop window.
    #[tokio::test]
    async fn a_rejected_request_does_not_stamp_the_idle_clock() {
        let runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
            "http://127.0.0.1:1".to_string(),
        ))
        .expect("rest runtime");
        let state = Arc::new(AppState {
            runtime,
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: Some("expected-key".to_string()),
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = axum::serve(listener, build_router(state)).await;
            })
        };

        let unauthorized = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/v1/boxes/victim/exec"))
            .json(&serde_json::json!({"command": "echo"}))
            .send()
            .await
            .expect("request must reach the server");
        assert_eq!(unauthorized.status().as_u16(), 401);

        assert!(
            !state.last_activity.read().await.contains_key("victim"),
            "a 401'd request must not have reset the box's idle window"
        );
        server.abort();
    }

    // The container-attach route must be registered at the path the client
    // builds (`RestBox::attach` → `/v1/boxes/{id}/attach`). A method it
    // does not serve proves the path matched (405); an adjacent path that
    // was never registered proves the opposite (404). Neither reaches a
    // handler, so no box or VM is touched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_routes_are_registered_and_policy_json_is_validated() {
        // A REST-backed runtime keeps AppState cheap: no local runtime
        // dirs, no embedded-runtime extraction. Routing is decided before
        // any handler runs, so the runtime is never called.
        let runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
            "http://127.0.0.1:1".to_string(),
        ))
        .expect("rest runtime");
        let state = Arc::new(AppState {
            runtime,
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let http = reqwest::Client::new();
        for direction in ["inbound", "outbound"] {
            let invalid = http
                .put(format!(
                    "http://127.0.0.1:{port}/v1/boxes/box1/network/{direction}"
                ))
                .json(&serde_json::json!({"mode": "invalid"}))
                .send()
                .await
                .unwrap();
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value = invalid.json().await.unwrap();
            assert_eq!(body["error"]["code"], "invalid_argument");
        }
        let attached = http
            .post(format!("http://127.0.0.1:{port}/v1/boxes/box1/attach"))
            .send()
            .await
            .expect("POST /attach");
        assert_eq!(
            attached.status().as_u16(),
            405,
            "GET /v1/boxes/{{box_id}}/attach must be registered (405 = path matched, method did not)",
        );

        // A `/ports` discovery route existed earlier on this branch and was
        // withdrawn: the REST surface reports bindings on the box resource.
        let withdrawn_ports = http
            .get(format!("http://127.0.0.1:{port}/v1/boxes/box1/ports"))
            .send()
            .await
            .expect("GET withdrawn /ports route");
        assert_eq!(
            withdrawn_ports.status().as_u16(),
            404,
            "the withdrawn /ports discovery route must not come back",
        );

        let unrouted = http
            .get(format!("http://127.0.0.1:{port}/v1/boxes/box1/attach/nope"))
            .send()
            .await
            .expect("GET unregistered path");
        assert_eq!(
            unrouted.status().as_u16(),
            404,
            "control: an unregistered path must 404, so the 405 above is meaningful",
        );

        server.abort();
    }

    // ---------------------------------------------------------------
    // Finding 1: late subscriber misses pre-attach output
    // ---------------------------------------------------------------
    //
    // ActiveExecution pumps stdout through a tokio::sync::broadcast
    // sender. broadcast::subscribe() only delivers messages sent AFTER
    // the subscribe call. A client that calls GET /attach after output
    // has already been produced loses that output.
    //
    // This exercises the real ActiveExecution: we push lines through
    // the stub, let the pump broadcast them, then subscribe and check
    // whether the late subscriber sees the earlier lines.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_attach_subscriber_must_see_prior_output() {
        let (active, stdout_tx, _stderr_tx, _result_tx) = make_test_active();

        // Push 5 lines through the stub's stdout channel. The pump
        // task inside ActiveExecution::new reads these and broadcasts
        // them.
        for i in 1..=5 {
            stdout_tx.send(format!("line-{i}\n")).unwrap();
        }
        // Give the pump task a tick to broadcast all 5 chunks.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // NOW subscribe — this is what run_attach_session does when a
        // client connects to /attach after the exec already produced
        // output.
        let mut rx = active.stdout_bus().subscribe();

        // Push one more line AFTER the subscribe so we can prove the
        // channel is alive.
        stdout_tx.send("line-6\n".to_string()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let mut received = Vec::new();
        while let Ok(Ok(data)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            received.push(String::from_utf8(data).unwrap());
        }

        // MUST FAIL on unfixed code: received has only ["line-6\n"].
        // The 5 pre-subscribe lines are lost because broadcast has no
        // backlog replay.
        assert!(
            received.len() >= 6,
            "late subscriber must see pre-subscribe output; \
             got {} line(s): {:?}  (expected >= 6, including the 5 pre-attach lines)",
            received.len(),
            received,
        );
    }

    // ---------------------------------------------------------------
    // Finding 2: final stdout chunk lost on fast process exit
    // ---------------------------------------------------------------
    //
    // The architecture has TWO independent spawned tasks:
    //   (A) stdout pump: reads ExecStdout stream → broadcasts via stdout_bus
    //   (B) wait task: calls execution.wait() → stores exit_code → fires done_tx
    //
    // If (B) fires done_tx BEFORE (A) has broadcast the last chunk,
    // the WS writer's try_recv() drain misses it.
    //
    // Rather than racing the scheduler, we test the structural defect
    // directly: done_tx can fire while the pump's broadcast channel
    // still has unconsumed source items in the ExecStdout mpsc.
    // A correct implementation would barrier the pump's completion
    // before firing done_tx.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn done_signal_must_wait_for_pump_completion() {
        let (active, stdout_tx, stderr_tx, result_tx) = make_test_active();

        // Subscribe BEFORE any data is pushed — the subscriber will
        // receive all broadcast chunks. No sleep-based polling.
        let mut rx = active.stdout_bus().subscribe();
        let mut done_rx = active.done_rx();

        // Push output, then signal exit immediately. The pump task
        // must read from ExecStdout and broadcast BEFORE done fires.
        stdout_tx.send("final-line\n".to_string()).unwrap();
        drop(stdout_tx);
        drop(stderr_tx);
        result_tx
            .send(boxlite::ExecResult {
                exit_code: 0,
                error_message: None,
            })
            .unwrap();

        // Wait for the done signal.
        let _ = tokio::time::timeout(Duration::from_secs(2), done_rx.changed()).await;

        // After done fires, the pump barrier guarantees all output has
        // been broadcast. Drain with try_recv — no sleep needed.
        let mut all = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            all.push(String::from_utf8(bytes).unwrap());
        }

        assert!(
            all.iter().any(|s| s.contains("final-line")),
            "after done_rx fires, all output must have been broadcast; \
             got: {:?}",
            all,
        );
    }

    // ---------------------------------------------------------------
    // Finding 3: reaper immediately evicts completed execs
    // ---------------------------------------------------------------
    //
    // run_reap_once removes is_done() execs on the very next tick.
    // The Go runner retains them for 5 minutes. A client that polls
    // GET /executions/{id} shortly after exit gets 404.
    //
    // We can't construct a full AppState without BoxliteRuntime, so
    // we build the executions map directly and call run_reap_once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reaper_retains_completed_exec_for_grace_period() {
        let (active, stdout_tx, stderr_tx, result_tx) = make_test_active();

        // Signal exit so is_done() flips true. Drop BOTH stream senders
        // so the pump tasks exit and the wait task's barrier completes.
        drop(stdout_tx);
        drop(stderr_tx);
        result_tx
            .send(boxlite::ExecResult {
                exit_code: 42,
                error_message: None,
            })
            .unwrap();
        for _ in 0..20 {
            if active.is_done() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(active.is_done(), "precondition: exec must be done");

        // The exec was just created so created_at is recent — the
        // production should_retain() must return true.
        let now = Instant::now();
        assert!(
            active.should_retain(now),
            "recently-completed exec must be retained (grace period = {:?})",
            COMPLETED_RETENTION_GRACE,
        );

        // Conversely, a time far in the future should NOT retain.
        let far_future = now + COMPLETED_RETENTION_GRACE + Duration::from_secs(1);
        assert!(
            !active.should_retain(far_future),
            "exec past the retention grace must not be retained",
        );
    }

    /// A finished main session must not be handed to a restarted box.
    ///
    /// Unlike an exec — which gets a fresh id every time — the main session's id
    /// is the container id, fixed at box creation and therefore identical across
    /// reboots. So the previous run's dead session still matches this box, and
    /// without an `is_done()` filter a post-restart attach would be given the
    /// old VM's stream, its stale backlog and its stale exit code, while the new
    /// boot's init session was never registered at all.
    #[tokio::test]
    async fn find_main_session_skips_a_finished_one_so_a_restart_gets_a_new_session() {
        let (exec, channels) = stub_execution("cid-main");
        let finished = ActiveExecution::new("box1".to_string(), SessionKind::Main, exec, None);

        let mut executions = HashMap::new();
        executions.insert("cid-main".to_string(), Arc::clone(&finished));

        assert!(
            find_main_session(&executions, "box1").is_some(),
            "precondition: a live main session is found"
        );

        // End it, exactly as init exiting would: send the result and drop the
        // stream senders so the pumps finish.
        let StubChannels(stdout_tx, stderr_tx, _stdin_rx, result_tx) = channels;
        drop(stdout_tx);
        drop(stderr_tx);
        result_tx
            .send(boxlite::ExecResult {
                exit_code: 0,
                error_message: None,
            })
            .unwrap();
        for _ in 0..40 {
            if finished.is_done() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(finished.is_done(), "precondition: the main session ended");

        assert!(
            find_main_session(&executions, "box1").is_none(),
            "a finished main session must not be reused — the restarted box needs a new one"
        );
    }

    /// The reaper must never reap the box's main session.
    ///
    /// That session is the container's init, so killing it powers the VM off
    /// and takes the whole box with it. Registering it in `state.executions` is
    /// what makes `/boxes/{id}/attach` work — but that map is the one the
    /// reaper walks, which put the user's box on the orphan-escalation path
    /// (SIGHUP → SIGTERM → SIGKILL → evict) the moment their client
    /// disconnected, and under the 24h lifetime cap even while still attached.
    /// Detaching from `docker attach` does not stop a container; nor may this.
    #[tokio::test]
    async fn reaper_never_reaps_the_boxs_main_session() {
        let runtime = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
            "http://127.0.0.1:1".to_string(),
        ))
        .expect("rest runtime");
        let state = AppState {
            runtime,
            boxes: RwLock::new(HashMap::new()),
            executions: RwLock::new(HashMap::new()),
            api_key: None,
            lifecycle: RwLock::new(HashMap::new()),
            last_activity: RwLock::new(HashMap::new()),
            recovered_terminals: RwLock::new(HashMap::new()),
            browser_sessions: Default::default(),
        };

        // The box's main command, and an ordinary exec running beside it.
        let (init, _init_channels) = stub_execution("cid-main");
        let main = Arc::new(ActiveExecution::new(
            "box1".to_string(),
            SessionKind::Main,
            init,
            None,
        ));
        let (tenant_exec, _tenant_channels) = stub_execution("exec-1");
        let tenant = Arc::new(ActiveExecution::new(
            "box1".to_string(),
            SessionKind::Exec,
            tenant_exec,
            None,
        ));
        {
            let mut map = state.executions.write().await;
            map.insert("cid-main".to_string(), Arc::clone(&main));
            map.insert("exec-1".to_string(), Arc::clone(&tenant));
        }

        // Neither was ever attached, and we reap from far enough in the future
        // that the lifetime cap has long since passed — the harshest state the
        // reaper knows.
        let doomsday = Instant::now() + Duration::from_secs(48 * 60 * 60);
        run_reap_once(
            &state,
            doomsday,
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(60),
        )
        .await;

        let surviving = state.executions.read().await;
        assert!(
            surviving.contains_key("cid-main"),
            "the box's main session must survive the reaper — reaping it kills init and destroys the box"
        );
        assert!(
            !main.is_reaping_kill().await,
            "the main session must never even be marked for kill"
        );

        // Control: the exec beside it *is* reaped under the same tick, so this
        // proves the Main guard rather than a reaper that happens to be inert.
        assert!(
            !surviving.contains_key("exec-1"),
            "an orphaned exec past the lifetime cap must still be killed and evicted"
        );
    }
    #[test]
    fn build_box_options_applies_public_network_rate_limit() {
        use boxlite::runtime::advanced_options::NetworkRateLimit;

        let req: CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "advanced": {"network_rate_limit": {"tx_kbps": 100000, "rx_kbps": 200000}}
        }))
        .unwrap();
        let options = build_box_options(&req).expect("public caps must build");
        assert_eq!(
            options.advanced.network_rate_limit,
            NetworkRateLimit {
                tx_kbps: Some(100_000),
                rx_kbps: Some(200_000),
            }
        );

        // `0` and `null` both spell "no cap" on a local server.
        let req: CreateBoxRequest = serde_json::from_value(serde_json::json!({
            "image": "alpine:latest",
            "advanced": {"network_rate_limit": {"tx_kbps": 0, "rx_kbps": null}}
        }))
        .unwrap();
        let options = build_box_options(&req).expect("zero caps must build");
        assert!(options.advanced.network_rate_limit.is_unlimited());
    }

    /// Every platform-only limit is refused under both spellings, zero or not,
    /// and the message names the field without echoing its value.
    #[test]
    fn build_box_options_refuses_internal_network_rate_limit_fields() {
        for field in [
            "tx_burst_bytes",
            "rx_burst_bytes",
            "tx_pps",
            "rx_pps",
            "max_active_connections",
            "max_new_cps",
            "cps_burst",
            "txBurstBytes",
            "rxBurstBytes",
            "txPps",
            "rxPps",
            "maxActiveConnections",
            "maxNewCps",
            "cpsBurst",
        ] {
            for value in [serde_json::json!(0), serde_json::json!(5_242_880)] {
                let req: CreateBoxRequest = serde_json::from_value(serde_json::json!({
                    "image": "alpine:latest",
                    "advanced": {"network_rate_limit": {field: value}}
                }))
                .expect("the body deserializes; refusal happens in build_box_options");
                let err = build_box_options(&req)
                    .err()
                    .unwrap_or_else(|| panic!("{field}={value} must be refused"));
                assert!(
                    matches!(&err, boxlite::BoxliteError::InvalidArgument(msg) if msg.contains(field)),
                    "{field}: {err:?}"
                );
                assert!(
                    !err.to_string().contains("5242880"),
                    "{field}: the refused value must not be echoed: {err}"
                );
            }
        }
    }

    #[test]
    fn box_info_to_response_reports_only_positive_network_caps() {
        let mut info = info_as_the_runtime_reports_it("running");
        let unlimited = serde_json::to_value(box_info_to_response(&info)).unwrap();
        assert!(unlimited.get("network_rate_limit").is_none(), "{unlimited}");

        info.network_rate_limit = Some(boxlite::runtime::advanced_options::NetworkRateLimit {
            tx_kbps: Some(100_000),
            rx_kbps: None,
        });
        let limited = serde_json::to_value(box_info_to_response(&info)).unwrap();
        assert_eq!(
            limited["network_rate_limit"],
            serde_json::json!({"tx_kbps": 100_000})
        );
    }
}
