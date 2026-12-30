//! OpenCode 2.2 adapter: the managed OpenCode service of the Box.
//!
//! ```text
//! host (this crate)                        Box
//! Server::attach ──exec──► sh: refuse remote access or a live service at another
//!                          address; else drop a stale registration, configure
//!                          0.0.0.0:47096 when different, print the password
//!                ──tunnel► GET  /api/info                  (version must be 2.2.2)
//!                ──exec──► opencode service start          (only when nothing runs)
//! Session::send  ──tunnel► POST /api/session/{id}/model    (only to change it, while idle)
//!                          POST /api/session/{id}/prompt   {id, delivery: "queue"}
//! Session::models ─tunnel► GET  /api/model
//! Session::turn  ──tunnel► GET  inbox, history newest-first,
//!                          then pending requests while the turn runs
//! Session::get_state ────► GET  inbox, history back to the last idle marker,
//!                          then pending requests of the running inputs
//! Session::items  ──tunnel► GET  history newest-first (see `history.rs`)
//! Server::list   ──tunnel► GET  /api/session, root sessions only
//! Session::events ─tunnel► GET  /api/event (SSE: all sessions, live only)
//! ```
//!
//! OpenCode owns sessions, history, execution and recovery: its managed service
//! resumes interrupted turns when it boots, at least once. BoxLite keeps no
//! transcript: it mints the native session and input IDs before each request,
//! so a lost response can be retried and reconciled, and every read goes to
//! the server.

mod history;
mod http;
mod models;
#[cfg(test)]
pub(super) mod tests;

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, LazyLock, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Map, Value, json};

use super::AgentBackend;
use super::{
    AgentCapabilities, AgentConfig, AgentControlOptions, AgentCreateOptions, AgentEvent,
    AgentEventStream, AgentEventsOptions, AgentItemPage, AgentModel, AgentOutcome,
    AgentPageOptions, AgentRequest, AgentRequestKind, AgentResponse, AgentResult, AgentSendMode,
    AgentSendOptions, AgentState, AgentStatus, AgentSteeringReceipt, AgentSteeringStatus,
    AgentTurnState, AgentTurnStatus,
};
use crate::litebox::BoxCommand;
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend};
use crate::{BoxID, BoxliteError, BoxliteResult};
use history::HistoryWalk;
pub(super) use history::ListRequest;
use http::Client;

/// Implementation name accepted by `agents.create`.
pub(super) const IMPLEMENTATION: &str = "opencode";
/// Adapter name used in errors for unsupported operations and options.
pub(super) const ADAPTER: &str = "OpenCode 2.2";
/// The only native version this adapter was verified against.
const SUPPORTED_VERSION: &str = "2.2.2";
/// Port of the managed service inside the Box. Tunnels dial the guest
/// address, so the service listens on all interfaces.
const PORT: u16 = 47096;
/// The registered address of that service.
const SERVICE_URL: &str = "http://0.0.0.0:47096";
/// Bound for the setup commands run in the Box.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound for `opencode service start`, which waits until the service answers.
const START_TIMEOUT: Duration = Duration::from_secs(150);
/// How long a started service may take to answer through the tunnel.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// History page size, and how many pages `turn` reads before giving up.
const HISTORY_PAGE: usize = 50;
const HISTORY_MAX_PAGES: usize = 20;
/// How often one state read may start over because its inbox changed.
const STATE_ATTEMPTS: usize = 3;
/// Subagent sessions one event stream follows, and one read of pending
/// requests looks up. The server in the Box chooses their IDs, so both sets
/// stay bounded.
const MAX_FOLLOWED_SUBAGENTS: usize = 1000;
/// Longest native ID accepted; OpenCode mints 30-byte IDs.
const MAX_NATIVE_ID_BYTES: usize = 64;

/// Locks that exist while a caller holds them, by what they guard.
type SharedLocks<K> = std::sync::Mutex<HashMap<K, Weak<tokio::sync::Mutex<()>>>>;

/// One setup at a time per Box. The runtime lock admits one host process per
/// BoxLite home, so these locks order every setup a Box sees.
static SETUPS: LazyLock<SharedLocks<BoxID>> = LazyLock::new(Default::default);

/// The Box's OpenCode server, reachable over a Box tunnel.
#[derive(Debug)]
pub(super) struct Server {
    box_id: BoxID,
    client: Client,
}

impl Server {
    /// Reach the Box's managed OpenCode service, starting it when none runs.
    /// BoxLite never stops or signals a service: one it cannot use is reported.
    ///
    /// `bin_dir`, a folder holding an installed `opencode`, goes first on the
    /// commands' `PATH`. The service re-runs its own executable, so it then
    /// runs that copy too.
    pub(super) async fn attach(
        box_backend: Arc<dyn BoxBackend>,
        network: Arc<dyn BoxNetworkBackend>,
        bin_dir: Option<&str>,
    ) -> BoxliteResult<Arc<Self>> {
        let lock = shared_lock(&SETUPS, box_backend.id());
        let _setup = lock.lock().await;
        let shell = Shell { bin_dir };
        let (state, password) = setup(box_backend.as_ref(), &shell).await?;
        let server = Self::new(box_backend.id(), network, &password);
        match server.version().await {
            Ok(version) => check_version(&version)?,
            // 401: whatever holds the port does not know the service password.
            Err(BoxliteError::InvalidState(detail)) => {
                return Err(BoxliteError::InvalidState(format!(
                    "port {PORT} in the Box is held by another server: {detail}"
                )));
            }
            // Starting over a live service would replace it and end its turns.
            Err(error) if state == ServiceState::Live => {
                return Err(BoxliteError::InvalidState(format!(
                    "the OpenCode service in the Box is not responding: {error}"
                )));
            }
            Err(_) => server.start(box_backend.as_ref(), &shell).await?,
        }
        Ok(Arc::new(server))
    }

    pub(super) fn new(box_id: &BoxID, network: Arc<dyn BoxNetworkBackend>, password: &str) -> Self {
        Self {
            box_id: box_id.clone(),
            client: Client::new(network, PORT, password),
        }
    }

    /// Start the service with OpenCode's own launcher, which spawns it
    /// detached and returns once it answers, then wait for the tunnel.
    async fn start(&self, box_backend: &dyn BoxBackend, shell: &Shell<'_>) -> BoxliteResult<()> {
        let command = shell
            .command("opencode service start 2>&1")
            .timeout(START_TIMEOUT);
        let (exit_code, output) = run(box_backend, command).await?;
        if exit_code != 0 {
            return Err(BoxliteError::Execution(format!(
                "opencode service start failed (exit code {exit_code}); the Box must provide OpenCode {SUPPORTED_VERSION}:\n{}",
                last_lines(&output, 20)
            )));
        }
        // The launcher reuses any healthy registered service, which can be a
        // user service registered after the setup check.
        let url = last_lines(&output, 1);
        if url != SERVICE_URL {
            return Err(BoxliteError::InvalidState(format!(
                "opencode service start reported {url:?}, not {SERVICE_URL}"
            )));
        }
        check_version(&self.wait_ready().await?)
    }

    async fn wait_ready(&self) -> BoxliteResult<String> {
        let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        loop {
            match self.version().await {
                Ok(version) => return Ok(version),
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    return Err(BoxliteError::Execution(format!(
                        "the OpenCode service did not answer within {READY_TIMEOUT:?}: {error}"
                    )));
                }
                Err(_) => tokio::time::sleep(READY_POLL_INTERVAL).await,
            }
        }
    }

    async fn version(&self) -> BoxliteResult<String> {
        let info = self.client.get("/api/info").await?;
        info["version"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| BoxliteError::Internal("OpenCode /api/info has no version".into()))
    }

    pub(super) async fn create_session(
        self: &Arc<Self>,
        request: SessionRequest,
    ) -> BoxliteResult<Session> {
        let info = self
            .client
            .post_idempotent("/api/session", &request.body)
            .await
            .map_err(|error| {
                uncertain(
                    error,
                    format!("creating agent {}", request.id),
                    format!(
                        "agents.get({:?}) reads it if OpenCode admitted it",
                        request.id
                    ),
                )
            })?;
        Session::new(Arc::clone(self), &info["data"])
    }

    pub(super) async fn get_session(self: &Arc<Self>, session_id: &str) -> BoxliteResult<Session> {
        let info = self
            .client
            .get(&format!("/api/session/{session_id}"))
            .await?;
        Session::new(Arc::clone(self), &info["data"])
    }
}

/// One native OpenCode session, the conversation behind an `Agent`.
#[derive(Debug)]
pub(super) struct Session {
    server: Arc<Server>,
    id: String,
    directory: Option<String>,
    config: AgentConfig,
}

impl Session {
    pub(super) fn new(server: Arc<Server>, info: &Value) -> BoxliteResult<Self> {
        let id = info["id"]
            .as_str()
            .filter(|id| is_session_id(id))
            .ok_or_else(|| {
                BoxliteError::Internal(format!("OpenCode returned a session without an ID: {info}"))
            })?;
        let selection = models::Selection::of(info);
        Ok(Self {
            server,
            id: id.to_owned(),
            directory: info["location"]["directory"].as_str().map(str::to_owned),
            config: AgentConfig {
                model: selection.as_ref().map(models::Selection::model),
                reasoning: selection.as_ref().map(models::Selection::reasoning),
                ..AgentConfig::default()
            },
        })
    }
}

#[async_trait]
impl AgentBackend for Session {
    fn adapter(&self) -> &str {
        ADAPTER
    }

    fn implementation(&self) -> &str {
        IMPLEMENTATION
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn config(&self) -> AgentConfig {
        self.config.clone()
    }

    fn capabilities(&self) -> AgentCapabilities {
        capabilities()
    }

    /// OpenCode closes a session by deleting it and its child sessions, including
    /// their history. The shared OpenCode service and other sessions stay up.
    async fn close(&self, options: &AgentControlOptions) -> BoxliteResult<()> {
        check_control_options("agent.close", options)?;
        self.server
            .client
            .delete(&format!("/api/session/{}", self.id))
            .await
    }

    /// OpenCode steers the session at its next delivery boundary. `turn_id`
    /// associates the receipt with the caller's turn; OpenCode may deliver the
    /// input after that turn ends. Admission does not confirm delivery.
    async fn steer(
        &self,
        turn_id: &str,
        text: &str,
        options: &AgentControlOptions,
    ) -> BoxliteResult<AgentSteeringReceipt> {
        check_control_options("turn.steer", options)?;
        let id = mint_id("msg_");
        let body = json!({ "id": id, "text": text, "delivery": "steer" });
        self.server
            .client
            .post_idempotent(&format!("/api/session/{}/prompt", self.id), &body)
            .await
            .map_err(|error| {
                uncertain(
                    error,
                    format!("admitting steering input {id}"),
                    format!("agent.get_turn({id:?}) reads it if OpenCode admitted it"),
                )
            })?;
        Ok(AgentSteeringReceipt {
            id,
            turn_id: turn_id.to_owned(),
            status: AgentSteeringStatus::Accepted,
        })
    }

    /// Take back a turn that still waits, stop one that runs, and leave an
    /// ended one alone. OpenCode's own interrupt names no turn: it stops
    /// whatever the session runs when the request arrives, so a turn that
    /// starts just before that can still be stopped instead.
    async fn interrupt(&self, turn_id: &str, options: &AgentControlOptions) -> BoxliteResult<()> {
        check_control_options("turn.interrupt", options)?;
        if !is_message_id(turn_id) {
            return Err(self.missing_turn(turn_id));
        }
        if self.is_queued(turn_id).await? && self.cancel_queued(turn_id).await? {
            return Ok(());
        }
        if !self.may_be_running(turn_id).await? {
            return Ok(());
        }
        self.server
            .client
            .post(&format!("/api/session/{}/interrupt", self.id), &json!({}))
            .await?;
        Ok(())
    }

    /// OpenCode settles a pending request in its owning session. Permission
    /// approval applies once. Forms accept native field answers in `data`,
    /// or `text` for a single string field. The reply resumes the existing turn.
    async fn respond(
        &self,
        request_id: &str,
        response: AgentResponse,
        options: &AgentControlOptions,
    ) -> BoxliteResult<AgentTurnState> {
        check_control_options("agent.respond", options)?;
        let kind =
            RequestKind::from_id(request_id).ok_or_else(|| self.missing_request(request_id))?;
        let lookup = self.pending_request(kind, request_id);
        let (request, turn_id) = super::within_deadline("agent.respond", lookup).await?;
        let owner = request["sessionID"].as_str().unwrap_or_default();
        let body = kind.reply_body(&request, response)?;
        self.server
            .client
            .post(&kind.reply_path(owner, request_id), &body)
            .await?;
        self.turn(&turn_id).await
    }

    /// Durably admit `text` under a minted input ID; the snapshot reports the admission.
    async fn send(&self, text: &str, options: &AgentSendOptions) -> BoxliteResult<AgentTurnState> {
        let turn_id = mint_id("msg_");
        let body = prompt_body(&turn_id, text, options)?;
        let lock = self.send_lock();
        let _send = lock.lock().await;
        super::within_deadline("agent.send", self.select_model(options)).await?;
        self.server
            .client
            .post_idempotent(&format!("/api/session/{}/prompt", self.id), &body)
            .await
            .map_err(|error| {
                uncertain(
                    error,
                    format!("admitting turn {turn_id}"),
                    format!("agent.get_turn({turn_id:?}) reads it if OpenCode admitted it"),
                )
            })?;
        Ok(self.turn_state(&turn_id, AgentTurnStatus::Queued, None))
    }

    /// Read the turn's native state.
    ///
    /// Reads go inbox, then history: delivery moves an input from the inbox
    /// into history, so the second read finds an input the first one missed.
    /// A turn without an outcome stays running, because the managed service
    /// resumes an interrupted turn when it boots.
    async fn turn(&self, turn_id: &str) -> BoxliteResult<AgentTurnState> {
        if !is_message_id(turn_id) {
            return Err(self.missing_turn(turn_id));
        }
        if self.is_queued(turn_id).await? {
            return Ok(self.turn_state(turn_id, AgentTurnStatus::Queued, None));
        }
        let (input, later) = self.history_from(turn_id).await?;
        let observed = observe(turn_id, &later);
        match observed.status {
            AgentTurnStatus::Running => {
                let turn = RunningTurn::new(turn_id, &input, &observed);
                let requests = PendingRequests::read(self)
                    .await?
                    .claim(self, &[turn])
                    .await?;
                let status = if requests.is_empty() {
                    AgentTurnStatus::Running
                } else {
                    AgentTurnStatus::WaitingInput
                };
                Ok(AgentTurnState {
                    requests,
                    ..self.turn_state(turn_id, status, None)
                })
            }
            status => Ok(self.turn_state(turn_id, status, observed.result)),
        }
    }

    async fn get_state(&self) -> BoxliteResult<AgentState> {
        super::within_deadline("agent.get_state", self.read_state()).await
    }

    async fn items(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        super::within_deadline("agent.items", self.read_items(options)).await
    }

    async fn models(&self) -> BoxliteResult<Vec<AgentModel>> {
        super::within_deadline("agent.models", self.read_models()).await
    }

    /// Open this session's live events, including subagent sessions created
    /// while the stream is open. OpenCode cannot replay, so `after` is
    /// rejected and every event's cursor is `None`.
    async fn events(&self, options: &AgentEventsOptions) -> BoxliteResult<AgentEventStream> {
        if options.after.is_some() {
            return Err(BoxliteError::Unsupported(format!(
                "agent.events after a cursor is not supported by {ADAPTER}"
            )));
        }
        let mut filter = EventFilter::new(&self.id);
        let events = self
            .server
            .client
            .events("/api/event", move |event| filter.keep(event))
            .await?;
        Ok(Box::pin(events))
    }
}

impl Session {
    /// Read the session's state now.
    ///
    /// Reads go inbox, then history back to the last idle marker: an input
    /// that can still be running was delivered after it. The active turn is
    /// the oldest of those inputs still running, so a steered input leaves
    /// the turn it joined active, and a queued one becomes active in turn.
    /// Requests come from every running input, because a step after a
    /// steered input belongs to that input. The request lists are read once
    /// however many inputs run, so the server in the Box cannot multiply reads.
    async fn read_state(&self) -> BoxliteResult<AgentState> {
        let (queued_turn_ids, busy_period) = self.queue_and_busy_period().await?;
        let running = running_inputs(&busy_period);
        let active_turn_id = running.first().map(|(_, turn_id, _)| (*turn_id).to_owned());
        let turns: Vec<_> = running
            .iter()
            .map(|(input, turn_id, observed)| RunningTurn::new(turn_id, input, observed))
            .collect();
        let requests = if turns.is_empty() {
            Vec::new()
        } else {
            PendingRequests::read(self)
                .await?
                .claim(self, &turns)
                .await?
        };
        let status = if active_turn_id.is_some() || !queued_turn_ids.is_empty() {
            AgentStatus::Busy
        } else {
            AgentStatus::Ready
        };
        Ok(AgentState {
            id: self.id.clone(),
            status,
            cursor: None,
            active_turn_id,
            queued_turn_ids,
            requests,
            steering: Vec::new(),
        })
    }

    /// The inputs still queued, and the messages since the last idle marker.
    ///
    /// Delivery moves an input from the inbox into history between the two
    /// reads. One found in the busy period is not queued. One that also
    /// finished lies behind a newer idle marker, so the inbox is read again
    /// and a change there starts over.
    async fn queue_and_busy_period(&self) -> BoxliteResult<(Vec<String>, Vec<Value>)> {
        let mut queued = self.inbox_inputs().await?;
        let mut attempt = 1;
        loop {
            let busy_period = self.history_since_idle().await?.messages;
            // The server in the Box chooses both lists, so compare them as sets.
            let delivered: HashSet<&str> = busy_period
                .iter()
                .filter_map(|message| message["id"].as_str())
                .collect();
            queued.retain(|id| !delivered.contains(id.as_str()));
            if queued.is_empty() || attempt == STATE_ATTEMPTS {
                return Ok((queued, busy_period));
            }
            let inbox = self.inbox_inputs().await?;
            let waiting: HashSet<&String> = inbox.iter().collect();
            if queued.iter().all(|id| waiting.contains(id)) {
                return Ok((queued, busy_period));
            }
            queued = inbox;
            attempt += 1;
        }
    }

    async fn inbox_inputs(&self) -> BoxliteResult<Vec<String>> {
        let inbox = self.inbox().await?;
        let ids = inbox.iter().filter_map(input_id);
        Ok(ids.map(str::to_owned).collect())
    }

    async fn is_queued(&self, turn_id: &str) -> BoxliteResult<bool> {
        Ok(self
            .inbox()
            .await?
            .iter()
            .any(|entry| entry["id"] == turn_id))
    }

    /// Cancel a turn seen in the inbox. Returns `false` when it started first:
    /// OpenCode reports success then too, but the turn is among the newest
    /// messages of the history.
    async fn cancel_queued(&self, turn_id: &str) -> BoxliteResult<bool> {
        let path = format!("/api/session/{}/inbox/{turn_id}", self.id);
        self.server.client.delete(&path).await?;
        let newest = self.history_page(None).await?;
        let mut newest = newest["data"].as_array().into_iter().flatten();
        Ok(!newest.any(|message| input_id(message) == Some(turn_id)))
    }

    /// Whether the session can be running this turn. One that began before the
    /// history read may be, unless the session was idle since.
    async fn may_be_running(&self, turn_id: &str) -> BoxliteResult<bool> {
        match self.history_from(turn_id).await {
            Ok((_, later)) => Ok(observe(turn_id, &later).status == AgentTurnStatus::Running),
            Err(missing @ BoxliteError::NotFound(_)) => {
                match self.history_since_idle().await?.complete() {
                    Some(_) => Err(missing),
                    None => Ok(true),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// What waits for delivery, in the order OpenCode admitted it.
    async fn inbox(&self) -> BoxliteResult<Vec<Value>> {
        let path = format!("/api/session/{}/inbox", self.id);
        Ok(match self.server.client.get(&path).await?["data"].take() {
            Value::Array(entries) => entries,
            _ => Vec::new(),
        })
    }

    /// The turn's input message and the history after it, oldest first. Pages
    /// are read newest-first and stop at the input, so recent turns cost one request.
    async fn history_from(&self, turn_id: &str) -> BoxliteResult<(Value, Vec<Value>)> {
        let mut newer = Vec::new();
        let mut walk = HistoryWalk::new(self, None);
        while let Some(message) = walk.next().await? {
            // Only an input is a turn; other message IDs are not.
            if message["id"] == turn_id && message["type"] == "user" {
                newer.reverse();
                return Ok((message, newer));
            }
            newer.push(message);
        }
        Err(self.missing_turn(turn_id))
    }

    async fn history_page(&self, cursor: Option<&str>) -> BoxliteResult<Value> {
        // A cursor carries its page order, so a subsequent request omits `order`.
        let page = cursor.map_or_else(
            || format!("order=desc&limit={HISTORY_PAGE}"),
            |cursor| format!("limit={HISTORY_PAGE}&cursor={cursor}"),
        );
        self.server
            .client
            .get(&format!("/api/session/{}/message?{page}", self.id))
            .await
    }

    /// The pending request with this ID, and the running root turn that owns it.
    async fn pending_request(
        &self,
        kind: RequestKind,
        request_id: &str,
    ) -> BoxliteResult<(Value, String)> {
        let mut native = self.get_located(kind.list_path()).await?;
        let request = native["data"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|request| request["id"] == request_id)
            .map(Value::take)
            .ok_or_else(|| self.missing_request(request_id))?;
        let owner = request["sessionID"]
            .as_str()
            .filter(|id| is_session_id(id))
            .ok_or_else(|| self.missing_request(request_id))?;
        let turn_id = self
            .request_turn((owner, kind.source_message(&request)))
            .await?
            .ok_or_else(|| self.missing_request(request_id))?;
        Ok((request, turn_id))
    }

    /// Find the running root turn that a request from this session and message
    /// blocks. The same step and child attribution used in turn snapshots
    /// applies before any write.
    async fn request_turn(&self, source: (&str, &Value)) -> BoxliteResult<Option<String>> {
        let mut walk = HistoryWalk::new(self, None);
        let mut newer = Vec::new();
        let mut owners = SubagentOwners::default();
        while let Some(message) = walk.next().await? {
            if message["type"] == "idle" {
                break;
            }
            if let Some(turn_id) = input_id(&message) {
                newer.reverse();
                let observed = observe(turn_id, &newer);
                newer.reverse();
                let turn = RunningTurn::new(turn_id, &message, &observed);
                if observed.status == AgentTurnStatus::Running
                    && owners.request_blocks_turn(self, source, turn).await?
                {
                    return Ok(Some(turn_id.to_owned()));
                }
            }
            newer.push(message);
        }
        Ok(None)
    }

    fn missing_request(&self, request_id: &str) -> BoxliteError {
        BoxliteError::NotFound(format!(
            "pending request {request_id:?} not found in agent {}",
            self.id
        ))
    }

    /// OpenCode answers these lists for a project location. Use the session's
    /// directory so that it works when the service started elsewhere.
    async fn get_located(&self, path: &str) -> BoxliteResult<Value> {
        let client = &self.server.client;
        match &self.directory {
            Some(directory) => {
                let directory = urlencoding::encode(directory);
                client
                    .get(&format!("{path}?location%5Bdirectory%5D={directory}"))
                    .await
            }
            None => client.get(path).await,
        }
    }

    fn turn_state(
        &self,
        turn_id: &str,
        status: AgentTurnStatus,
        result: Option<AgentResult>,
    ) -> AgentTurnState {
        AgentTurnState {
            id: turn_id.to_owned(),
            agent_id: self.id.clone(),
            status,
            cursor: None,
            result,
            requests: Vec::new(),
            steering: Vec::new(),
        }
    }

    fn missing_turn(&self, turn_id: &str) -> BoxliteError {
        BoxliteError::NotFound(format!(
            "turn {turn_id} not found in the last {} messages of agent {}",
            HISTORY_PAGE * HISTORY_MAX_PAGES,
            self.id
        ))
    }
}

/// The pending permissions and questions of the session's project, read once
/// and handed to the turns they block. A request goes to at most one turn.
struct PendingRequests {
    listed: Vec<(Value, RequestKind)>,
}

impl PendingRequests {
    async fn read(session: &Session) -> BoxliteResult<Self> {
        let permissions = session
            .get_located(RequestKind::Permission.list_path())
            .await?;
        let forms = session
            .get_located(RequestKind::Question.list_path())
            .await?;
        let of_kind = |list: &Value, kind: RequestKind| {
            let requests = list["data"].as_array().cloned().unwrap_or_default();
            requests.into_iter().map(move |request| (request, kind))
        };
        Ok(Self {
            listed: of_kind(&permissions, RequestKind::Permission)
                .chain(of_kind(&forms, RequestKind::Question))
                .collect(),
        })
    }

    /// The requests that block these turns, in turn order: those naming one of
    /// a turn's steps, and those in subagent sessions a turn claims.
    async fn claim(
        self,
        session: &Session,
        turns: &[RunningTurn<'_>],
    ) -> BoxliteResult<Vec<AgentRequest>> {
        let mut index = TurnIndex::new(turns);
        let mut owners = SubagentOwners::default();
        let mut claimed = Vec::new();
        for (native, kind) in &self.listed {
            let Some(owner) = native["sessionID"].as_str() else {
                continue;
            };
            let turn = if owner == session.id {
                let step = kind.source_message(native).as_str();
                step.and_then(|step| index.by_step.get(step).copied())
            } else {
                let child = owners.child_above(session, owner).await?;
                child.and_then(|child| index.of_child(&child))
            };
            if let Some(turn) = turn {
                claimed.push((turn, kind.request(turns[turn].id, native)));
            }
        }
        claimed.sort_by_key(|(turn, _)| *turn);
        Ok(claimed.into_iter().map(|(_, request)| request).collect())
    }
}

/// A running turn and what it claims. Of the subagent sessions, it claims
/// those its running `subagent` calls continue, and those created while it
/// owned the session, from its input until the next input. Stored lineage
/// decides, not when an event arrives, so a child of an earlier turn that
/// restarts or asks later still belongs to that turn.
#[derive(Clone, Copy, Debug)]
struct RunningTurn<'a> {
    id: &'a str,
    steps: &'a [String],
    started: f64,
    next_input: Option<f64>,
    continued: &'a [String],
}

impl<'a> RunningTurn<'a> {
    fn new(id: &'a str, input: &Value, observed: &'a Observed) -> Self {
        Self {
            id,
            steps: &observed.steps,
            started: input["time"]["created"].as_f64().unwrap_or(f64::MAX),
            next_input: observed.next_input,
            continued: &observed.continued,
        }
    }

    fn is_creator_of(&self, child: &AgentChild) -> bool {
        let created = child.created.unwrap_or(f64::MIN);
        created >= self.started && self.next_input.is_none_or(|next| created < next)
    }
}

/// Finds the first turn that claims a step or child. The server in the Box
/// chooses how many requests, turns and children there are, so matching each
/// request against each turn could take minutes.
struct TurnIndex<'a> {
    turns: &'a [RunningTurn<'a>],
    by_step: HashMap<&'a str, usize>,
    by_continued: HashMap<&'a str, usize>,
    /// Children already looked up; `SubagentOwners` bounds how many there are.
    by_child: HashMap<String, Option<usize>>,
}

impl<'a> TurnIndex<'a> {
    fn new(turns: &'a [RunningTurn<'a>]) -> Self {
        let first_by = |ids: fn(&RunningTurn<'a>) -> &'a [String]| {
            let mut first = HashMap::new();
            for (index, turn) in turns.iter().enumerate() {
                for id in ids(turn) {
                    first.entry(id.as_str()).or_insert(index);
                }
            }
            first
        };
        Self {
            turns,
            by_step: first_by(|turn| turn.steps),
            by_continued: first_by(|turn| turn.continued),
            by_child: HashMap::new(),
        }
    }

    fn of_child(&mut self, child: &AgentChild) -> Option<usize> {
        if let Some(known) = self.by_child.get(&child.id) {
            return *known;
        }
        let continued = self.by_continued.get(child.id.as_str()).copied();
        let created = self.turns.iter().position(|turn| turn.is_creator_of(child));
        let turn = continued.into_iter().chain(created).min();
        self.by_child.insert(child.id.clone(), turn);
        turn
    }
}

/// The agent's own child session that a subagent session descends from.
#[derive(Clone)]
struct AgentChild {
    id: String,
    created: Option<f64>,
}

/// Resolves which child session of the agent a subagent request came from,
/// and whether a turn claims that child. One read looks up and walks each
/// session once, and keeps only IDs that passed `is_session_id`.
#[derive(Default)]
struct SubagentOwners {
    /// Session to the agent's child above it; `None` when the agent owns neither.
    children: HashMap<String, Option<AgentChild>>,
}

impl SubagentOwners {
    async fn request_blocks_turn(
        &mut self,
        agent: &Session,
        (session_id, message_id): (&str, &Value),
        turn: RunningTurn<'_>,
    ) -> BoxliteResult<bool> {
        if session_id == agent.id {
            return Ok(message_id
                .as_str()
                .is_some_and(|id| turn.steps.iter().any(|step| step == id)));
        }
        let child = self.child_above(agent, session_id).await?;
        Ok(child
            .is_some_and(|child| turn.continued.contains(&child.id) || turn.is_creator_of(&child)))
    }

    /// Walks parents from `session_id` up to the agent's own child. OpenCode's
    /// `experimental.subagent_depth` has no maximum, so the lookup budget is
    /// what ends a chain the server in the Box makes up.
    async fn child_above(
        &mut self,
        agent: &Session,
        session_id: &str,
    ) -> BoxliteResult<Option<AgentChild>> {
        let mut walked = Vec::new();
        let mut current = session_id.to_owned();
        let child = loop {
            // These IDs come from server JSON and end up in a request path.
            if !is_session_id(&current) {
                break None;
            }
            if let Some(known) = self.children.get(&current) {
                break known.clone();
            }
            if self.children.len() >= MAX_FOLLOWED_SUBAGENTS {
                return Err(BoxliteError::ResourceExhausted(format!(
                    "OpenCode pending requests led to more than {MAX_FOLLOWED_SUBAGENTS} subagent sessions"
                )));
            }
            // Entered before the lookup, so a parent cycle ends at this entry.
            self.children.insert(current.clone(), None);
            walked.push(current.clone());
            let native = agent
                .server
                .client
                .get(&format!("/api/session/{current}"))
                .await?;
            let Some(parent) = native["data"]["parentID"].as_str() else {
                break None;
            };
            if parent == agent.id {
                break Some(AgentChild {
                    id: current,
                    created: native["data"]["time"]["created"].as_f64(),
                });
            }
            current = parent.to_owned();
        };
        for session in walked {
            self.children.insert(session, child.clone());
        }
        Ok(child)
    }
}

#[derive(Clone, Copy, Debug)]
enum RequestKind {
    Permission,
    Question,
}

impl RequestKind {
    fn from_id(id: &str) -> Option<Self> {
        if has_native_shape(id, "per_") {
            Some(Self::Permission)
        } else if has_native_shape(id, "frm_") {
            Some(Self::Question)
        } else {
            None
        }
    }

    fn list_path(self) -> &'static str {
        match self {
            Self::Permission => "/api/permission/request",
            Self::Question => "/api/form",
        }
    }

    fn source_message(self, request: &Value) -> &Value {
        match self {
            Self::Permission => &request["source"]["messageID"],
            Self::Question => &request["metadata"]["tool"]["messageID"],
        }
    }

    fn reply_path(self, owner: &str, request_id: &str) -> String {
        let resource = match self {
            Self::Permission => "permission",
            Self::Question => "form",
        };
        format!("/api/session/{owner}/{resource}/{request_id}/reply")
    }

    fn reply_body(self, request: &Value, response: AgentResponse) -> BoxliteResult<Value> {
        match (self, response) {
            (Self::Permission, AgentResponse::Permission { approved }) => {
                Ok(json!({ "decision": if approved { "once" } else { "reject" } }))
            }
            (Self::Question, AgentResponse::Answer { text, data }) => {
                let answer = match data {
                    Some(data) if data.get() != "null" => serde_json::from_str(data.get())?,
                    _ => text_form_answer(request, &text)?,
                };
                if !answer.is_object() {
                    return Err(BoxliteError::InvalidArgument(
                        "OpenCode form answer data must be an object keyed by field".into(),
                    ));
                }
                Ok(json!({ "answer": answer }))
            }
            _ => Err(BoxliteError::InvalidArgument(
                "response type does not match the OpenCode request".into(),
            )),
        }
    }

    /// A pending permission (e.g. `read` of `.env`) or form (e.g. the question tool).
    fn request(self, turn_id: &str, native: &Value) -> AgentRequest {
        let kind = match self {
            Self::Permission => AgentRequestKind::Permission {
                tool: native["action"].as_str().unwrap_or_default().to_owned(),
                arguments: json!({ "resources": native["resources"] }),
            },
            Self::Question => {
                let fields = native["fields"].as_array().cloned().unwrap_or_default();
                let prompts: Vec<&str> = fields
                    .iter()
                    .filter_map(|field| field["description"].as_str().or(field["title"].as_str()))
                    .collect();
                let text = if prompts.is_empty() {
                    native["title"].as_str().unwrap_or_default().to_owned()
                } else {
                    prompts.join("\n")
                };
                AgentRequestKind::Question {
                    text,
                    schema: Some(Value::Array(fields)),
                }
            }
        };
        AgentRequest {
            id: native["id"].as_str().unwrap_or_default().to_owned(),
            turn_id: turn_id.to_owned(),
            kind,
        }
    }
}

fn text_form_answer(request: &Value, text: &str) -> BoxliteResult<Value> {
    if let Some([field]) = request["fields"].as_array().map(Vec::as_slice)
        && field["type"] == "string"
        && let Some(key) = field["key"].as_str()
    {
        return Ok(json!({ (key): text }));
    }
    Err(BoxliteError::InvalidArgument(
        "OpenCode form requires structured answer data keyed by field".into(),
    ))
}

/// Validated `agents.create` options as the native session body.
#[derive(Debug)]
pub(super) struct SessionRequest {
    id: String,
    body: Value,
}

impl SessionRequest {
    /// Reject options OpenCode 2.2 cannot honor before anything touches the Box.
    pub(super) fn new(options: &AgentCreateOptions) -> BoxliteResult<Self> {
        let config = &options.config;
        reject_unsupported(
            "agents.create",
            &[
                ("idempotency_key", options.idempotency_key.is_some()),
                ("config.reasoning", config.reasoning.is_some()),
                ("config.instructions", config.instructions.is_some()),
                ("config.tools", !config.tools.is_empty()),
                ("config.mcp", !config.mcp.is_empty()),
                ("config.permissions", is_present(&config.permissions)),
                ("config.limits", is_present(&config.limits)),
                ("config.output_schema", is_present(&config.output_schema)),
            ],
        )?;
        let id = mint_id("ses_");
        let mut body = Map::new();
        body.insert("id".into(), json!(id));
        if let Some(model) = &config.model {
            body.insert("model".into(), model_ref(model)?);
        }
        if let Some(cwd) = &options.cwd {
            body.insert("location".into(), json!({ "directory": cwd }));
        }
        body.insert("permissions".into(), session_rules());
        Ok(Self {
            id,
            body: Value::Object(body),
        })
    }
}

/// Keep secret files blocked even for callers who can approve tool requests.
fn session_rules() -> Value {
    json!([
        { "action": "read", "resource": "*.env", "effect": "deny" },
        { "action": "read", "resource": "*.env.*", "effect": "deny" },
        { "action": "read", "resource": "*.env.example", "effect": "allow" },
    ])
}

/// What the history after a turn's input says about that turn.
#[derive(Debug)]
struct Observed {
    status: AgentTurnStatus,
    /// Present once `status` is terminal.
    result: Option<AgentResult>,
    /// Why a failed turn failed, without the rest of the native error, which
    /// can hold a provider's whole response.
    error_message: Option<String>,
    /// Assistant messages the turn produced before any later input.
    steps: Vec<String>,
    /// Creation time of the next input that ended the turn's own output.
    next_input: Option<f64>,
    /// Existing children its running `subagent` calls continue by `sessionID`.
    continued: Vec<String>,
}

/// Map the history after a turn's input, oldest first, to its status.
///
/// OpenCode drains queued inputs inside one busy period and writes a single
/// idle marker when the period ends, so a turn also ends where the next input
/// follows a step that finished. Two shapes keep the run going instead: a step
/// that finished with `tool-calls`, and a `synthetic` message, which OpenCode
/// adds to resume a cut-off stream, an output limit or a restart, and to
/// deliver a background subagent's report. An input after either was steered
/// in or delivered with the resumed run, and the turn continues to the idle
/// marker without claiming the later output. An input after a step that never
/// finished means the execution was cut off.
///
/// ```text
/// T, assistant{stop}, U, …                            ⇒ completed at U
/// T, assistant{error}, idle{failed}                   ⇒ failed
/// T, assistant{tool-calls}, U, assistant, idle{s}     ⇒ completed at idle, text before U
/// T, assistant{unfinished}, synthetic, U, …, idle{s}  ⇒ completed at idle, text before U
/// T, assistant{unfinished}, U, …                      ⇒ unknown
/// T, assistant{unfinished}                            ⇒ running
/// ```
fn observe(turn_id: &str, later: &[Value]) -> Observed {
    let mut steps = Vec::new();
    let mut text = String::new();
    let mut usage = Vec::new();
    let mut step_error = None;
    let mut idle_error = None;
    let mut last_finish: Option<&str> = None;
    let mut continuing = false;
    let mut next_input = None;
    let mut continued = Vec::new();
    let mut outcome = None;
    for message in later {
        match message["type"].as_str() {
            Some("assistant") if next_input.is_none() => {
                for part in message["content"].as_array().into_iter().flatten() {
                    if part["type"] == "text" {
                        text.push_str(part["text"].as_str().unwrap_or_default());
                    }
                    if let Some(child) = continued_child(part) {
                        continued.push(child.to_owned());
                    }
                }
                steps.push(message["id"].as_str().unwrap_or_default().to_owned());
                usage.push(json!({ "message_id": message["id"], "tokens": message["tokens"], "cost": message["cost"] }));
                if !message["error"].is_null() {
                    step_error = Some(&message["error"]);
                }
                last_finish = message["finish"].as_str();
                continuing = false;
            }
            Some("synthetic") if next_input.is_none() => continuing = true,
            Some("user") if next_input.is_none() => {
                next_input = Some(message["time"]["created"].as_f64().unwrap_or(f64::MAX));
                // Delivered with the turn, steered in mid-run, or delivered
                // with a resumed run.
                if steps.is_empty() || continuing || last_finish == Some("tool-calls") {
                    continue;
                }
                outcome = Some(match last_finish {
                    None => AgentTurnStatus::Unknown,
                    Some("error") => AgentTurnStatus::Failed,
                    Some(_) => AgentTurnStatus::Completed,
                });
                break;
            }
            Some("idle") => {
                outcome = Some(match message["outcome"].as_str() {
                    Some("succeeded") => AgentTurnStatus::Completed,
                    Some("failed") => AgentTurnStatus::Failed,
                    Some("interrupted") => AgentTurnStatus::Cancelled,
                    _ => AgentTurnStatus::Unknown,
                });
                idle_error = Some(&message["error"]).filter(|error| !error.is_null());
                break;
            }
            _ => {}
        }
    }
    let status = outcome.unwrap_or(AgentTurnStatus::Running);
    let is_terminal = matches!(
        status,
        AgentTurnStatus::Completed | AgentTurnStatus::Failed | AgentTurnStatus::Cancelled
    );
    // A step error that a continuation recovered from is not the turn's error.
    let native_error = idle_error.or(step_error);
    let failure = |text: Option<String>| {
        (status == AgentTurnStatus::Failed)
            .then(|| text.unwrap_or_else(|| "OpenCode reported a failed execution".into()))
    };
    let error = failure(native_error.and_then(error_text));
    let error_message = failure(
        native_error
            .and_then(|error| error["message"].as_str())
            .map(str::to_owned),
    );
    let result = is_terminal.then(|| AgentResult {
        turn_id: turn_id.to_owned(),
        status,
        outcome: (status == AgentTurnStatus::Completed).then_some(AgentOutcome::Answer),
        text: (!text.is_empty()).then_some(text),
        data: None,
        artifacts: Vec::new(),
        usage: (!usage.is_empty()).then_some(Value::Array(usage)),
        error,
    });
    Observed {
        status,
        result,
        error_message,
        steps,
        next_input,
        continued,
    }
}

/// The turn ID of a user input. The server in the Box chooses it, and every
/// request of the turn repeats it, so only a native ID counts.
fn input_id(message: &Value) -> Option<&str> {
    let id = message["id"].as_str().filter(|id| is_message_id(id))?;
    (message["type"] == "user").then_some(id)
}

/// The inputs of a busy period that are still running, oldest first, each
/// with its ID and what the history after it shows. An input missing here
/// ended where a later input took over, or was cut off.
fn running_inputs(busy_period: &[Value]) -> Vec<(&Value, &str, Observed)> {
    busy_period
        .iter()
        .enumerate()
        .filter_map(|(index, input)| {
            let turn_id = input_id(input)?;
            let observed = observe(turn_id, &busy_period[index + 1..]);
            (observed.status == AgentTurnStatus::Running).then_some((input, turn_id, observed))
        })
        .collect()
}

/// The child a running `subagent` call continues: OpenCode keeps a call's
/// `input` but not its progress, so only a follow-up names its child.
fn continued_child(part: &Value) -> Option<&str> {
    let running_subagent = part["type"] == "tool"
        && part["name"] == "subagent"
        && part["state"]["status"] == "running";
    running_subagent
        .then(|| part["state"]["input"]["sessionID"].as_str())
        .flatten()
}

/// A native error's message, or its JSON when it has none.
fn error_text(error: &Value) -> Option<String> {
    match error {
        Value::Null => None,
        error => Some(
            error["message"]
                .as_str()
                .map_or_else(|| error.to_string(), str::to_owned),
        ),
    }
}

/// Keeps the events of one agent session and of subagent sessions created
/// under it while the stream is open. Most events name their session in
/// `data.sessionID`; `form.created` nests it in the form. The agent's own
/// inbox events name one of its inputs in `inboxID`, which becomes the turn ID;
/// subagent events never carry one. A malformed subagent ID, or more than
/// `MAX_FOLLOWED_SUBAGENTS` subagents, ends the stream with an error.
struct EventFilter {
    agent_id: String,
    sessions: HashSet<String>,
}

impl EventFilter {
    fn new(agent_id: &str) -> Self {
        Self {
            agent_id: agent_id.to_owned(),
            sessions: HashSet::from([agent_id.to_owned()]),
        }
    }

    fn keep(&mut self, event: Value) -> Option<BoxliteResult<AgentEvent>> {
        let data = &event["data"];
        let kind = event["type"].as_str()?.to_owned();
        if kind == "session.created" {
            let parent = data["parentID"]
                .as_str()
                .filter(|parent| self.sessions.contains(*parent));
            if let (Some(_), Some(child)) = (parent, data["sessionID"].as_str())
                && let Err(error) = self.follow(child)
            {
                return Some(Err(error));
            }
        }
        let owner = data["sessionID"]
            .as_str()
            .or(data["form"]["sessionID"].as_str())?;
        if !self.sessions.contains(owner) {
            return None;
        }
        let turn_id = if owner == self.agent_id {
            data["inboxID"].as_str().map(str::to_owned)
        } else {
            None
        };
        Some(Ok(AgentEvent {
            cursor: None,
            agent_id: self.agent_id.clone(),
            turn_id,
            kind,
            data: event,
        }))
    }

    fn follow(&mut self, session_id: &str) -> BoxliteResult<()> {
        if !is_session_id(session_id) {
            return Err(BoxliteError::Internal(format!(
                "OpenCode created a subagent of agent {} with a malformed session ID",
                self.agent_id
            )));
        }
        if self.sessions.contains(session_id) {
            return Ok(());
        }
        // The set also holds the agent's own session.
        if self.sessions.len() > MAX_FOLLOWED_SUBAGENTS {
            return Err(BoxliteError::ResourceExhausted(format!(
                "agent {} created more than {MAX_FOLLOWED_SUBAGENTS} subagent sessions while its events were read",
                self.agent_id
            )));
        }
        self.sessions.insert(session_id.to_owned());
        Ok(())
    }
}

/// Operations this adapter performs; everything else returns `Unsupported`.
fn capabilities() -> AgentCapabilities {
    AgentCapabilities {
        operations: [
            "agents.create",
            "agents.get",
            "agents.list",
            "agent.close",
            "agent.respond",
            "agent.send",
            "agent.get_turn",
            "agent.get_state",
            "agent.items",
            "agent.models",
            "agent.events",
            "agent.config",
            "agent.capabilities",
            "turn.wait",
            "turn.state",
            "turn.steer",
            "turn.interrupt",
        ]
        .map(String::from)
        .to_vec(),
        input_kinds: vec!["text".into()],
        max_queued_turns: None,
        max_pending_steering: None,
        idempotency_retention: None,
    }
}

/// OpenCode IDs are a fixed prefix plus ASCII letters, digits and `_`.
/// Checking the shape also keeps arbitrary strings out of request paths.
pub(super) fn is_session_id(id: &str) -> bool {
    has_native_shape(id, "ses_")
}

fn is_message_id(id: &str) -> bool {
    has_native_shape(id, "msg_")
}

fn has_native_shape(id: &str, prefix: &str) -> bool {
    id.len() > prefix.len()
        && id.len() <= MAX_NATIVE_ID_BYTES
        && id.starts_with(prefix)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// A native-shaped ID chosen before the request, so a retry repeats it.
fn mint_id(prefix: &str) -> String {
    format!("{prefix}{}", ulid::Ulid::new())
}

fn is_url_safe(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Omitted and JSON-null options both mean "not provided".
fn is_present(value: &Option<Value>) -> bool {
    !matches!(value, None | Some(Value::Null))
}

fn reject_unsupported(operation: &str, options: &[(&str, bool)]) -> BoxliteResult<()> {
    match options.iter().find(|(_, present)| *present) {
        Some((name, _)) => Err(BoxliteError::Unsupported(format!(
            "{operation} option {name} is not supported by {ADAPTER}"
        ))),
        None => Ok(()),
    }
}

fn check_control_options(operation: &str, options: &AgentControlOptions) -> BoxliteResult<()> {
    reject_unsupported(
        operation,
        &[("idempotency_key", options.idempotency_key.is_some())],
    )
}

/// A mutation whose retried request still failed may or may not have been
/// admitted; `remedy` says how to reconcile it instead of submitting again.
fn uncertain(error: BoxliteError, action: String, remedy: String) -> BoxliteError {
    match error {
        BoxliteError::Network(detail) => {
            BoxliteError::Network(format!("{action} is uncertain ({detail}); {remedy}"))
        }
        other => other,
    }
}

/// `provider/model` is OpenCode's model reference syntax.
fn model_ref(model: &str) -> BoxliteResult<Value> {
    match model.split_once('/') {
        Some((provider, id)) if !provider.is_empty() && !id.is_empty() => {
            Ok(json!({ "providerID": provider, "id": id }))
        }
        _ => Err(BoxliteError::InvalidArgument(format!(
            "OpenCode model {model:?} must be written provider/model"
        ))),
    }
}

/// `queue` waits for an idle boundary instead of OpenCode's default `steer`,
/// which would merge the input into the running execution.
fn prompt_body(turn_id: &str, text: &str, options: &AgentSendOptions) -> BoxliteResult<Value> {
    reject_unsupported(
        "agent.send",
        &[
            ("idempotency_key", options.idempotency_key.is_some()),
            ("mode reject", options.mode == AgentSendMode::Reject),
            (
                "data",
                options
                    .data
                    .as_ref()
                    .is_some_and(|data| data.get() != "null"),
            ),
        ],
    )?;
    Ok(json!({ "id": turn_id, "text": text, "delivery": "queue" }))
}

fn check_version(version: &str) -> BoxliteResult<()> {
    if version == SUPPORTED_VERSION {
        return Ok(());
    }
    Err(BoxliteError::Unsupported(format!(
        "OpenCode {version} is not supported; install OpenCode {SUPPORTED_VERSION} in the Box"
    )))
}

/// The lock of one key, shared while any caller holds it.
fn shared_lock<K: Clone + Eq + Hash>(
    locks: &SharedLocks<K>,
    key: &K,
) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = locks.lock().unwrap_or_else(PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key.clone(), Arc::downgrade(&lock));
    lock
}

/// Whether the setup found a live service at [`SERVICE_URL`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum ServiceState {
    Live,
    Stopped,
}

/// Prepare the Box's OpenCode service and read its password.
///
/// A registration (URL, pid) outlives an unclean exit, and after a restart its
/// pid can belong to another process, which `opencode service set` would
/// signal. So a pid counts only while it runs `opencode serve --service`, and a
/// stale registration is deleted before any setting changes. A live service at
/// another address is left alone and reported.
async fn setup(
    box_backend: &dyn BoxBackend,
    shell: &Shell<'_>,
) -> BoxliteResult<(ServiceState, String)> {
    // Assignments let `set -e` stop on a failing `opencode`; a pid that exits
    // before its cmdline is read counts as not running.
    let script = format!(
        r#"set -eu
remote="$(opencode service get remote)"
if [ "$remote" != false ]; then echo remote; exit 0; fi
record="${{XDG_STATE_HOME:-$HOME/.local/state}}/opencode/service.json"
pid=""
url=""
if [ -f "$record" ]; then
  pid="$(sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p' "$record")"
  url="$(sed -n 's/.*"url":"\([^"]*\)".*/\1/p' "$record")"
fi
running=""
if [ -n "$pid" ] && [ -r "/proc/$pid/cmdline" ]; then
  case "$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null)" in
    *opencode*" serve "*--service*) running=1 ;;
  esac
fi
if [ -n "$running" ]; then
  if [ "$url" != "{SERVICE_URL}" ]; then echo "foreign $url"; exit 0; fi
  echo live
else
  rm -f "$record"
  [ "$(opencode service get hostname)" = 0.0.0.0 ] || opencode service set hostname 0.0.0.0
  [ "$(opencode service get port)" = {PORT} ] || opencode service set port {PORT}
  echo stopped
fi
opencode service get password"#
    );
    let command = shell.command(&script).timeout(SETUP_TIMEOUT);
    let (exit_code, reply) = run(box_backend, command).await?;
    if exit_code != 0 {
        return Err(BoxliteError::Execution(format!(
            "could not prepare the OpenCode service (exit code {exit_code}); the Box must provide OpenCode {SUPPORTED_VERSION} and sh"
        )));
    }
    parse_setup(&reply)
}

/// Runs `sh` scripts that call `opencode`, with an installed copy's folder
/// first on `PATH` when there is one.
struct Shell<'a> {
    bin_dir: Option<&'a str>,
}

impl Shell<'_> {
    fn command(&self, script: &str) -> BoxCommand {
        // The folder is BoxLite's `/opt/boxlite/agents/opencode/<sha256>`; no quoting needed.
        let home = include_str!("../home.sh");
        let script = match self.bin_dir {
            Some(dir) => format!("{home}\nPATH={dir}:$PATH; export PATH\n{script}"),
            None => format!(
                "{home}\nif [ -x /opt/boxlite/agents/opencode/opencode ]; then export PATH=/opt/boxlite/agents/opencode:$PATH; fi\n{script}"
            ),
        };
        BoxCommand::new("sh").args(["-c", script.as_str()])
    }
}

/// Read the setup reply: a state line, then the service password.
fn parse_setup(reply: &str) -> BoxliteResult<(ServiceState, String)> {
    let mut lines = reply.lines().map(str::trim);
    let state = match lines.next() {
        Some("live") => ServiceState::Live,
        Some("stopped") => ServiceState::Stopped,
        Some("remote") => {
            return Err(BoxliteError::InvalidState(
                "OpenCode remote access is on in this Box and would publish the agent server; \
                 turn it off with `opencode service unset remote`"
                    .into(),
            ));
        }
        Some(line) if line.starts_with("foreign ") => {
            let url: String = line["foreign ".len()..].chars().take(200).collect();
            return Err(BoxliteError::InvalidState(format!(
                "an OpenCode service started outside BoxLite runs at {url} in this Box; \
                 stop it with `opencode service stop`"
            )));
        }
        _ => {
            return Err(BoxliteError::Internal(
                "unexpected reply from the OpenCode setup command".into(),
            ));
        }
    };
    match lines.next() {
        Some(password) if !password.is_empty() => Ok((state, password.to_owned())),
        _ => Err(BoxliteError::Internal(
            "the OpenCode setup command printed no password".into(),
        )),
    }
}

/// The last `count` non-empty lines of command output.
fn last_lines(output: &str, count: usize) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// Run a short command in the Box and return its exit code and stdout.
async fn run(box_backend: &dyn BoxBackend, command: BoxCommand) -> BoxliteResult<(i32, String)> {
    let mut execution = box_backend.exec(command).await?;
    let stdout = match execution.stdout() {
        Some(stream) => stream.collect::<Vec<String>>().await.concat(),
        None => String::new(),
    };
    Ok((execution.wait().await?.exit_code, stdout))
}
