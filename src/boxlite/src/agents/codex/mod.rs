//! Codex 0.177.4. The Runner owns provisioning and startup. Only the
//! app-server protocol crosses the Box tunnel.

mod history;
mod models;
mod protocol;
#[cfg(test)]
mod tests;
mod transport;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, Semaphore, broadcast};

use super::*;
use crate::BoxID;
use transport::Client;

pub(super) const IMPLEMENTATION: &str = "codex";
const ADAPTER: &str = "Codex 0.177.4";
const MAX_CONNECTIONS: usize = 2048;
const MAX_ADMISSIONS: usize = 32;
const RETENTION: Duration = Duration::from_secs(600);
const CHANGE_WHILE_BUSY: &str =
    "thread is busy; its model and reasoning change only while it is idle";
/// No sandbox inside the Box: the Box is the boundary. The Codex sandbox would
/// block the network and leave commands that look denied out of the history.
const SANDBOX: &str = "danger-full-access";

pub(super) fn is_agent_id(id: &str) -> bool {
    protocol::thread_id(id).is_some()
}

fn invalid(detail: &str) -> BoxliteError {
    BoxliteError::InvalidState(format!("{ADAPTER}: {detail}"))
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct Key {
    box_id: BoxID,
    started: Option<chrono::DateTime<chrono::Utc>>,
    agent: String,
}

type Slot = Arc<OnceCell<Arc<Session>>>;
static SESSIONS: LazyLock<Mutex<HashMap<Key, Slot>>> = LazyLock::new(Default::default);
static PERMITS: Semaphore = Semaphore::const_new(MAX_CONNECTIONS);

pub(super) use history::list;

struct Session {
    agent: String,
    thread: String,
    /// The thread's current settings; a send that changes them updates it.
    config: Mutex<AgentConfig>,
    client: Client,
    live: OnceCell<()>,
    admissions: Semaphore,
    send_lock: AsyncMutex<()>,
    last_access: Mutex<Instant>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Codex")
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

fn start_params(options: &AgentCreateOptions) -> BoxliteResult<Value> {
    let config = &options.config;
    if options.idempotency_key.is_some()
        || !config.tools.is_empty()
        || !config.mcp.is_empty()
        || config.limits.is_some()
        || config.output_schema.is_some()
        || config.permissions.is_some()
    {
        return unsupported(
            ADAPTER,
            "custom tools, MCP, permissions, limits, output schema or retry keys",
        );
    }
    let mut params = json!({"approvalPolicy":"never","sandbox":SANDBOX});
    if let Some(cwd) = &options.cwd {
        params["cwd"] = json!(cwd);
    }
    if let Some(model) = &config.model {
        params["model"] = json!(model);
    }
    if let Some(instructions) = &config.instructions {
        params["developerInstructions"] = json!(instructions);
    }
    if let Some(effort) = &config.reasoning {
        params["config"] = json!({"model_reasoning_effort":effort});
    }
    Ok(params)
}

fn permit() -> BoxliteResult<tokio::sync::SemaphorePermit<'static>> {
    PERMITS
        .try_acquire()
        .map_err(|_| BoxliteError::ResourceExhausted("Codex connection limit reached".into()))
}

pub(super) async fn attach(
    agents: &Agents,
    id: Option<&str>,
    options: &AgentCreateOptions,
) -> BoxliteResult<Agent> {
    let params = start_params(options)?;
    let info = agents.box_backend.info().await?;
    let key = |agent: &str| Key {
        box_id: info.id.clone(),
        started: info.started_at,
        agent: agent.into(),
    };
    let slot = {
        let mut sessions = SESSIONS.lock();
        sessions.retain(|_, slot| {
            slot.get()
                .map_or_else(|| Arc::strong_count(slot) > 1, |s| !s.client.closed())
        });
        if let Some(agent) = id {
            if sessions.len() >= MAX_CONNECTIONS && !sessions.contains_key(&key(agent)) {
                return Err(BoxliteError::ResourceExhausted(
                    "Codex connection limit reached".into(),
                ));
            }
            sessions.entry(key(agent)).or_default().clone()
        } else {
            Slot::default()
        }
    };
    let session = slot
        .get_or_try_init(|| async {
            let client =
                Client::connect(agents.box_backend.as_ref(), agents.network_backend.clone())
                    .await?;
            let response = match id {
                Some(agent) => {
                    client
                        .call(
                            "thread/read",
                            json!({"threadId":protocol::thread_id(agent),"includeTurns":false}),
                        )
                        .await?
                }
                None => client.call("thread/start", params).await?,
            };
            let session = Arc::new(Session::new(client, response, id, options.config.clone())?);
            let cache_key = key(&session.agent);
            if id.is_none() {
                let mut sessions = SESSIONS.lock();
                if sessions.contains_key(&cache_key) {
                    return Err(invalid("duplicate thread ID"));
                }
                sessions.insert(cache_key.clone(), slot.clone());
            }
            retain_until_idle(cache_key, slot.clone());
            Ok::<_, BoxliteError>(session)
        })
        .await?
        .clone();
    *session.last_access.lock() = Instant::now();
    Ok(Agent {
        usage: Default::default(),
        backend: session,
    })
}

fn retain_until_idle(key: Key, slot: Slot) {
    // Evicting a slot should also release its session before the timer wakes.
    let weak = Arc::downgrade(&slot);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RETENTION).await;
            let Some(slot) = weak.upgrade() else { return };
            let Some(session) = slot.get() else { return };
            let mut sessions = SESSIONS.lock();
            if !sessions
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &slot))
            {
                return;
            }
            if session.client.closed()
                || (Arc::strong_count(session) == 1
                    && session.last_access.lock().elapsed() >= RETENTION
                    && session.client.active().is_none()
                    && !session.client.subscribed())
            {
                sessions.remove(&key);
                return;
            }
        }
    });
}

impl Session {
    fn new(
        client: Client,
        response: Value,
        expected: Option<&str>,
        mut config: AgentConfig,
    ) -> BoxliteResult<Self> {
        let thread = protocol::field(&response["thread"], "id")?.to_owned();
        let agent = format!("codex_{thread}");
        if protocol::thread_id(&agent).is_none() || expected.is_some_and(|id| id != agent) {
            return Err(invalid("invalid or mismatched thread ID"));
        }
        let (model, reasoning) = models::reported(&response);
        config.model = model.or(config.model);
        config.reasoning = reasoning.or(config.reasoning);
        let live = OnceCell::new();
        client.bind(&thread);
        if expected.is_none() {
            let _ = live.set(());
        }
        Ok(Self {
            agent,
            thread,
            config: Mutex::new(config),
            client,
            live,
            admissions: Semaphore::new(MAX_ADMISSIONS),
            send_lock: AsyncMutex::new(()),
            last_access: Mutex::new(Instant::now()),
        })
    }

    async fn resume(&self) -> BoxliteResult<()> {
        self.live
            .get_or_try_init(|| async {
                let params = json!({
                    "threadId": self.thread,
                    "approvalPolicy": "never",
                    "sandbox": SANDBOX,
                });
                let result = self.client.call("thread/resume", params).await?;
                if result["thread"]["id"] != self.thread {
                    return Err(invalid("resume returned a different thread"));
                }
                self.configure(models::reported(&result));
                let turns = result["thread"]["turns"]
                    .as_array()
                    .ok_or_else(|| invalid("missing turn history"))?;
                if let Some(turn) = turns.iter().rev().find(|t| t["status"] == "inProgress") {
                    self.client.started(protocol::field(turn, "id")?);
                }
                Ok(())
            })
            .await
            .copied()
    }

    fn configure(&self, (model, reasoning): (Option<String>, Option<String>)) {
        let mut config = self.config.lock();
        if model.is_some() {
            config.model = model;
        }
        if reasoning.is_some() {
            config.reasoning = reasoning;
        }
    }

    /// Wait until no turn runs, or fail with `refusal` when one does.
    async fn wait_idle(&self, refusal: Option<&str>) -> BoxliteResult<()> {
        loop {
            let Some(id) = self.client.active() else {
                return Ok(());
            };
            let state = self.turn(&id).await?;
            if state.result.is_some() {
                continue;
            }
            if let Some(refusal) = refusal {
                return Err(invalid(refusal));
            }
            tokio::time::sleep(TURN_POLL_INTERVAL).await;
        }
    }
}

fn input(text: &str) -> Value {
    json!([{"type":"text","text":text,"text_elements":[]}])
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
        &self.agent
    }
    fn config(&self) -> AgentConfig {
        self.config.lock().clone()
    }
    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            operations: [
                "agents.create",
                "agents.get",
                "agents.list",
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

    async fn send(&self, text: &str, options: &AgentSendOptions) -> BoxliteResult<AgentTurnState> {
        if options.data.is_some() || options.idempotency_key.is_some() {
            return unsupported(ADAPTER, "data or retry keys");
        }
        let _admission = self
            .admissions
            .try_acquire()
            .map_err(|_| BoxliteError::ResourceExhausted("Codex Send queue full".into()))?;
        // Learn the thread's settings first: whoever holds the lock may wait long.
        self.resume().await?;
        let refusal = |config: &AgentConfig| match options.mode {
            _ if models::changes(config, options) => Some(CHANGE_WHILE_BUSY),
            AgentSendMode::Reject => Some("thread is busy"),
            AgentSendMode::Queue => None,
        };
        let _guard = match refusal(&self.config()) {
            None => self.send_lock.lock().await,
            // A held lock means that a turn waits or starts.
            Some(refusal) => self.send_lock.try_lock().map_err(|_| invalid(refusal))?,
        };
        // The send this one waited for may have changed the settings.
        let config = self.config();
        self.wait_idle(refusal(&config)).await?;
        let selection = self.selection(&config, options);
        let selection = super::within_deadline("agent.send", selection).await?;
        let mut params = json!({"threadId":self.thread,"input":input(text)});
        if let Some(model) = &selection.0 {
            params["model"] = json!(model);
        }
        if let Some(effort) = &selection.1 {
            params["effort"] = json!(effort);
        }
        let result = self.client.call("turn/start", params).await?;
        self.configure(selection);
        protocol::turn_state(&self.agent, &result["turn"])
    }

    async fn models(&self) -> BoxliteResult<Vec<AgentModel>> {
        super::within_deadline("agent.models", self.read_models()).await
    }

    async fn turn(&self, id: &str) -> BoxliteResult<AgentTurnState> {
        // Codex can reconstruct an unfinished turn as interrupted before
        // the first model response. Capture activity before the read since
        // turn/completed can overtake the history reply on this socket.
        let was_active = self.client.active().as_deref() == Some(id);
        let result = self
            .client
            .call(
                "thread/read",
                json!({"threadId":self.thread,"includeTurns":true}),
            )
            .await?;
        let mut state = protocol::lookup(&self.agent, &result["thread"], id)?;
        if was_active && state.status == AgentTurnStatus::Cancelled {
            state.status = AgentTurnStatus::Running;
            state.result = None;
        }
        if state.result.is_some() {
            self.client.reconcile_finished_turn(id);
        }
        Ok(state)
    }

    async fn get_state(&self) -> BoxliteResult<AgentState> {
        self.read_state().await
    }

    async fn items(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        super::within_deadline("agent.items", self.read_items(options)).await
    }

    async fn events(&self, options: &AgentEventsOptions) -> BoxliteResult<AgentEventStream> {
        if options.after.is_some() {
            return unsupported(ADAPTER, "event replay");
        }
        let mut rx = self.client.subscribe()?;
        self.resume().await?;
        let agent = self.agent.clone();
        Ok(Box::pin(async_stream::try_stream! {
            loop {
                match rx.recv().await {
                    Ok(event) if event.agent_id == agent => yield event,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => Err(BoxliteError::ResourceExhausted("Codex event stream overflow".into()))?,
                    Err(broadcast::error::RecvError::Closed) => Err(invalid("event connection lost"))?,
                }
            }
        }))
    }

    async fn steer(
        &self,
        id: &str,
        text: &str,
        options: &AgentControlOptions,
    ) -> BoxliteResult<AgentSteeringReceipt> {
        if options.idempotency_key.is_some() {
            return unsupported(ADAPTER, "retry keys");
        }
        self.resume().await?;
        let reply = self
            .client
            .call(
                "turn/steer",
                json!({"threadId":self.thread,"expectedTurnId":id,"input":input(text)}),
            )
            .await?;
        if reply["turnId"] != id {
            return Err(invalid("steering turn mismatch"));
        }
        Ok(AgentSteeringReceipt {
            id: uuid::Uuid::new_v4().to_string(),
            turn_id: id.to_owned(),
            status: AgentSteeringStatus::Accepted,
        })
    }

    async fn interrupt(&self, id: &str, options: &AgentControlOptions) -> BoxliteResult<()> {
        if options.idempotency_key.is_some() {
            return unsupported(ADAPTER, "retry keys");
        }
        self.resume().await?;
        self.client
            .call(
                "turn/interrupt",
                json!({"threadId":self.thread,"turnId":id}),
            )
            .await?;
        Ok(())
    }
}
