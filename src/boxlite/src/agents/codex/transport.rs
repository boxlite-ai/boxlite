//! One authenticated JSON-RPC connection. The reader stays live while a Send
//! waits for admission, so deltas can precede the turn/start response.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, protocol::WebSocketConfig,
};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use super::{AgentEvent, invalid, protocol};
use crate::agents::items::invalid_page_token;
use crate::litebox::{BoxCommand, NetworkHandle, TunnelOptions};
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend};
use crate::{BoxliteError, BoxliteResult};

const PORT: u16 = 47098;
const TIMEOUT: Duration = Duration::from_secs(30);
/// A history read may be slow without retiring the connection others share.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// A whole-thread read has no size bound of its own, so it gets longer.
const WHOLE_READ_TIMEOUT: Duration = Duration::from_secs(30);
const LIMIT: usize = 64;
const RECENT_COMPLETIONS: usize = 64;
const MAX_MESSAGE_BYTES: usize = 64 << 20;

type Reply = oneshot::Sender<BoxliteResult<Value>>;
struct Request {
    method: &'static str,
    params: Value,
    reply: Reply,
}

pub(super) struct Client {
    driver: tokio::task::AbortHandle,
    requests: mpsc::Sender<Request>,
    events: broadcast::WeakSender<AgentEvent>,
    activity: Arc<Mutex<Activity>>,
}

// Admission belongs to the socket, not the task awaiting the reply. Dropping
// a Send future after dispatch must not let a second Send steer the first.
#[derive(Default)]
struct Activity {
    thread: Option<String>,
    active: Option<String>,
    completed: VecDeque<String>,
    settings: Settings,
}

/// The model and effort of a thread, as far as they are known.
pub(super) type Settings = (Option<String>, Option<String>);

impl Activity {
    fn configure(&mut self, (model, reasoning): Settings) {
        let (now, effort) = &mut self.settings;
        *now = model.or(now.take());
        *effort = reasoning.or(effort.take());
    }

    fn started(&mut self, id: &str) {
        if !self.completed.iter().any(|done| done == id) {
            self.active = Some(id.to_owned());
        }
    }

    fn finished(&mut self, id: &str) {
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
        // Late start replies and resume snapshots can trail completion events.
        // Keep a bounded window without letting duplicate events evict other IDs.
        if self.completed.iter().any(|done| done == id) {
            return;
        }
        if self.completed.len() == RECENT_COMPLETIONS {
            self.completed.pop_front();
        }
        self.completed.push_back(id.to_owned());
    }
}

impl Client {
    pub(super) async fn connect(
        backend: &dyn BoxBackend,
        network: Arc<dyn BoxNetworkBackend>,
    ) -> BoxliteResult<Self> {
        let lease = super::permit()?;
        timeout(TIMEOUT, async {
            let command = BoxCommand::new("sh").args([
                "-c",
                concat!(
                    include_str!("../home.sh"),
                    "\n",
                    r#"cat "${CODEX_HOME:-${HOME:?missing HOME}/.codex}/boxlite.token""#
                ),
            ]);
            let mut execution = backend.exec(command).await?;
            let mut output = execution
                .stdout()
                .ok_or_else(|| invalid("missing token file"))?;
            let token = output.next().await.unwrap_or_default();
            let token = token.trim();
            if token.len() != 64
                || !token.bytes().all(|b| b.is_ascii_hexdigit())
                || output.next().await.is_some()
                || execution.wait().await?.exit_code != 0
            {
                return Err(invalid("missing or invalid service token"));
            }
            let target = SocketAddr::from((Ipv4Addr::LOCALHOST, PORT));
            let socket = NetworkHandle::new(network, &Default::default())
                .tunnel(target, TunnelOptions::default())
                .await?
                .connect()
                .await?;
            Self::handshake(socket, token, lease).await
        })
        .await
        .map_err(|_| invalid("connection timed out"))?
    }

    pub(super) async fn handshake<S>(
        socket: S,
        token: &str,
        lease: tokio::sync::SemaphorePermit<'static>,
    ) -> BoxliteResult<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let mut request = format!("ws://127.0.0.1:{PORT}/")
            .into_client_request()
            .map_err(|_| invalid("invalid service address"))?;
        let mut auth = format!("Bearer {token}")
            .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
            .map_err(|_| invalid("invalid service token"))?;
        auth.set_sensitive(true);
        request.headers_mut().insert("authorization", auth);
        let config = WebSocketConfig {
            max_message_size: Some(MAX_MESSAGE_BYTES),
            max_frame_size: Some(MAX_MESSAGE_BYTES),
            ..Default::default()
        };
        let (socket, _) = client_async_with_config(request, socket, Some(config))
            .await
            .map_err(|_| invalid("authenticated WebSocket upgrade failed"))?;
        let (requests, rx) = mpsc::channel(LIMIT);
        let (events, _) = broadcast::channel(256);
        let activity = Arc::default();
        let subscribers = events.downgrade();
        let driver = tokio::spawn(drive(socket, rx, events, Arc::clone(&activity), lease));
        let client = Self {
            driver: driver.abort_handle(),
            requests,
            events: subscribers,
            activity,
        };
        client.call("initialize", json!({"clientInfo":{"name":"boxlite","title":"BoxLite","version":env!("CARGO_PKG_VERSION")}})).await?;
        Ok(client)
    }

    pub(super) fn closed(&self) -> bool {
        self.requests.is_closed()
    }

    pub(super) fn bind(&self, thread: &str) {
        self.activity.lock().thread = Some(thread.to_owned());
    }

    pub(super) fn settings(&self) -> Settings {
        self.activity.lock().settings.clone()
    }

    pub(super) fn configure(&self, settings: Settings) {
        self.activity.lock().configure(settings);
    }

    pub(super) fn active(&self) -> Option<String> {
        self.activity.lock().active.clone()
    }

    pub(super) fn started(&self, id: &str) {
        self.activity.lock().started(id);
    }

    pub(super) fn reconcile_finished_turn(&self, id: &str) {
        let mut activity = self.activity.lock();
        // Reading unrelated history must not displace live completion events.
        if activity.active.as_deref() == Some(id) {
            activity.finished(id);
        }
    }

    pub(super) fn subscribed(&self) -> bool {
        self.events
            .upgrade()
            .is_some_and(|events| events.receiver_count() > 0)
    }

    pub(super) fn subscribe(&self) -> BoxliteResult<broadcast::Receiver<AgentEvent>> {
        self.events
            .upgrade()
            .map(|tx| tx.subscribe())
            .ok_or_else(disconnected)
    }

    /// Call a read-only method. A timeout fails this call alone: nothing it
    /// did needs settling, so the connection and its event streams stay open.
    pub(super) async fn read(&self, method: &'static str, params: Value) -> BoxliteResult<Value> {
        self.read_within(READ_TIMEOUT, method, params).await
    }

    /// Read a thread with all its turns, for one Codex cannot page.
    pub(super) async fn read_whole_thread(&self, thread: &str) -> BoxliteResult<Value> {
        let params = json!({"threadId":thread,"includeTurns":true});
        self.read_within(WHOLE_READ_TIMEOUT, "thread/read", params)
            .await
    }

    async fn read_within(
        &self,
        limit: Duration,
        method: &'static str,
        params: Value,
    ) -> BoxliteResult<Value> {
        match timeout(limit, self.submit(method, params)?).await {
            Ok(reply) => reply.map_err(|_| disconnected())?,
            Err(_) => Err(invalid(&format!("{method}: timed out"))),
        }
    }

    fn submit(
        &self,
        method: &'static str,
        params: Value,
    ) -> BoxliteResult<oneshot::Receiver<BoxliteResult<Value>>> {
        let (reply, rx) = oneshot::channel();
        self.requests
            .try_send(Request {
                method,
                params,
                reply,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => exhausted(),
                mpsc::error::TrySendError::Closed(_) => disconnected(),
            })?;
        Ok(rx)
    }

    pub(super) async fn call(&self, method: &'static str, params: Value) -> BoxliteResult<Value> {
        match timeout(TIMEOUT, self.submit(method, params)?).await {
            Ok(reply) => reply.map_err(|_| disconnected())?,
            Err(_) => {
                // Retire the socket before another Get can reuse it. A dispatched
                // request may have executed, so never replay it here.
                self.driver.abort();
                self.requests.closed().await;
                Err(invalid("request timed out, outcome unknown"))
            }
        }
    }
}

fn disconnected() -> BoxliteError {
    invalid("connection lost, outstanding requests may have executed")
}
fn exhausted() -> BoxliteError {
    BoxliteError::ResourceExhausted("too many pending Codex requests".into())
}

async fn drive<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: WebSocketStream<S>,
    mut requests: mpsc::Receiver<Request>,
    events: broadcast::Sender<AgentEvent>,
    activity: Arc<Mutex<Activity>>,
    _lease: tokio::sync::SemaphorePermit<'static>,
) {
    let mut pending: HashMap<u64, (&str, Reply)> = HashMap::new();
    let mut sequence = 0_u64;
    // The caller may disappear after dispatch. Only the matching reply resolves
    // admission. On expiry retire the socket, never replay the request.
    let admission = sleep(TIMEOUT);
    tokio::pin!(admission);
    let mut awaiting_start = false;
    let mut starting = Settings::default();
    loop {
        let outgoing = tokio::select! {
            _ = &mut admission, if awaiting_start => break,
            next = requests.recv() => {
                let Some(Request { method, params, reply }) = next else { break };
                if reply.is_closed() { continue; }
                pending.retain(|_, (name, tx)| *name == "turn/start" || !tx.is_closed());
                if method == "turn/start" && (activity.lock().active.is_some() || awaiting_start) {
                    let _ = reply.send(Err(invalid("previous turn still active or admission unknown")));
                    continue;
                }
                if pending.len() >= LIMIT {
                    let _ = reply.send(Err(exhausted()));
                    continue;
                }
                if method == "turn/start" {
                    awaiting_start = true;
                    let asked = |field: &str| params[field].as_str().map(str::to_owned);
                    starting = (asked("model"), asked("effort"));
                    admission.as_mut().reset(Instant::now() + TIMEOUT);
                }
                sequence += 1;
                pending.insert(sequence, (method, reply));
                json!({"id":sequence,"method":method,"params":params})
            }
            incoming = socket.next() => {
                let Some(Ok(frame)) = incoming else { break };
                let text = match frame {
                    Message::Text(text) => text,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => break,
                };
                let Ok(msg) = serde_json::from_str::<Value>(&text) else { break };
                if msg.get("method").is_some() {
                    if let Some(id) = msg.get("id") {
                        // No interactive approvals or client tools on this connection.
                        json!({"id":id,"error":{"code":-32601,"message":"Unsupported client request"}})
                    } else {
                        if let Some(event) = protocol::event(&msg) {
                            let mut state = activity.lock();
                            if state.thread.as_deref() != protocol::thread_id(&event.agent_id) { continue; }
                            if let Some(id) = event.turn_id.as_deref() {
                                match event.kind.as_str() {
                                    "turn/started" => state.started(id),
                                    "turn/completed" => state.finished(id),
                                    _ => {}
                                }
                            }
                            let _ = events.send(event);
                        }
                        continue;
                    }
                } else {
                    let Some(id) = msg["id"].as_u64() else { break };
                    let Some((method, reply)) = pending.remove(&id) else { continue };
                    if method == "turn/start" {
                        awaiting_start = false;
                    }
                    let result = response(method, msg);
                    if method == "turn/start" && let Ok(value) = &result {
                        activity.lock().configure(std::mem::take(&mut starting));
                        let turn = &value["turn"];
                        if turn["status"] == "inProgress" && let Some(id) = turn["id"].as_str() {
                            activity.lock().started(id);
                        }
                    }
                    let initialize = method == "initialize" && result.is_ok();
                    let _ = reply.send(result);
                    if !initialize { continue; }
                    json!({"method":"initialized"})
                }
            }
        };
        // Backpressure on a later write must not extend the admission window.
        let deadline = if awaiting_start {
            admission.deadline()
        } else {
            Instant::now() + TIMEOUT
        };
        if !matches!(
            timeout_at(deadline, socket.send(Message::Text(outgoing.to_string()))).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
}

fn response(method: &str, mut message: Value) -> BoxliteResult<Value> {
    if let Some(result) = message.get_mut("result") {
        return Ok(result.take());
    }
    // Codex refuses paged history for a legacy thread or one not indexed yet.
    // Callers fall back on `Unsupported`; a lost connection is a different error.
    if matches!(method, "thread/turns/list" | "thread/items/list") {
        return super::unsupported(super::ADAPTER, "paged history for this thread");
    }
    let error = &message["error"];
    let reason = error["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if (method == "thread/read" && reason.starts_with("thread not loaded: "))
        || matches!(method, "thread/read" | "thread/resume")
            && [
                "thread not found",
                "no rollout found",
                "unknown thread",
                "thread does not exist",
            ]
            .iter()
            .any(|s| reason.contains(s))
    {
        return Err(BoxliteError::NotFound(
            "Codex thread not found in this Box".into(),
        ));
    }
    if method == "thread/list" && reason.starts_with("invalid cursor") {
        return Err(invalid_page_token());
    }
    let detail = if reason.contains("unauthorized")
        || reason.contains("api key")
        || reason.contains("not logged in")
    {
        "authentication failed. Configure a provider key or log in to Codex in this Box"
    } else if reason.contains("quota") || reason.contains("usage limit") {
        "provider quota exhausted"
    } else if reason.contains("writer") {
        "thread already has an active writer"
    } else {
        "request rejected"
    };
    Err(invalid(&format!("{method}: {detail}")))
}
