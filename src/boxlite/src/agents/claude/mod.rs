//! Claude Code 2.1.352. One private supervisor owns the CLI and its approvals
//! in the Box. Each SDK call uses a short-lived client. Dropping the client
//! never closes Claude's stdin or resends a prompt.

use super::*;
use crate::litebox::BoxCommand;
use futures::StreamExt;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

#[cfg(test)]
mod tests;

pub(super) const IMPLEMENTATION: &str = "claude";
const ADAPTER: &str = "Claude Code 2.1.352";
const WORKER: &str = concat!(include_str!("fallback.py"), "\n", include_str!("worker.py"));

pub(super) fn is_agent_id(id: &str) -> bool {
    id.strip_prefix("claude_")
        .is_some_and(|suffix| Uuid::try_parse(suffix).is_ok_and(|uuid| uuid.to_string() == suffix))
}

#[derive(Clone)]
struct Session {
    backend: Arc<dyn BoxBackend>,
    id: String,
    model: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claude").field("id", &self.id).finish()
    }
}

fn unavailable() -> BoxliteError {
    BoxliteError::InvalidState(
        "Claude Code did not confirm the operation. Check the Box and session before retrying."
            .into(),
    )
}

// Guest diagnostics may include credentials. Only known statuses cross the boundary.
fn decode<T: DeserializeOwned>(reply: &str) -> BoxliteResult<T> {
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Reply<T> {
        Ok(T),
        Error(String),
    }
    match serde_json::from_str(reply).map_err(|_| unavailable())? {
        Reply::Ok(value) => Ok(value),
        Reply::Error(code) => Err(match code.as_str() {
            "missing" => BoxliteError::NotFound("Claude session, turn or request not found".into()),
            "invalid" => {
                BoxliteError::InvalidArgument("Invalid Claude request or page token".into())
            }
            "busy" => {
                BoxliteError::InvalidState("Claude Code is busy or the turn has ended".into())
            }
            "grant" => BoxliteError::InvalidState(
                "Claude needs a provisioned Box and its selected model".into(),
            ),
            _ => unavailable(),
        }),
    }
}

async fn call<T: DeserializeOwned>(backend: &dyn BoxBackend, request: Value) -> BoxliteResult<T> {
    let mut body = serde_json::to_vec(&request).map_err(|_| unavailable())?;
    body.push(b'\n');
    if body.len() > 256 * 1024 {
        return Err(BoxliteError::InvalidArgument(
            "Claude input exceeds 256 KiB".into(),
        ));
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        let command = BoxCommand::new("python3")
            .args(["-I", "-c", WORKER])
            .user("boxlite");
        let mut exec = backend.exec(command).await.map_err(|_| unavailable())?;
        let mut stdin = exec.stdin().ok_or_else(unavailable)?;
        let mut stdout = exec.stdout().ok_or_else(unavailable)?;
        stdin.write_all(&body).await.map_err(|_| unavailable())?;
        stdin.close();
        let mut output = String::new();
        while let Some(part) = stdout.next().await {
            if output.len() + part.len() > items::MAX_PAGE_BYTES {
                return Err(unavailable());
            }
            output.push_str(&part);
        }
        if exec.wait().await.map_err(|_| unavailable())?.exit_code != 0 {
            return Err(unavailable());
        }
        decode(&output)
    })
    .await
    .map_err(|_| unavailable())?
}

pub(super) async fn attach(
    agents: &Agents,
    id: Option<&str>,
    options: &AgentCreateOptions,
) -> BoxliteResult<Agent> {
    let config = &options.config;
    if options.idempotency_key.is_some()
        || !config.tools.is_empty()
        || !config.mcp.is_empty()
        || config.permissions.is_some()
        || config.limits.is_some()
        || config.output_schema.is_some()
        || config.reasoning.is_some()
        || config.instructions.is_some()
    {
        return unsupported(ADAPTER, "custom settings or retry keys");
    }
    let request = match id {
        None => json!({"op":"create","cwd":options.cwd,"model":config.model}),
        Some(id) => json!({"op":"get","id":id}),
    };
    #[derive(Deserialize)]
    struct Handle {
        id: String,
        model: String,
    }
    let handle: Handle = call(agents.box_backend.as_ref(), request).await?;
    if !is_agent_id(&handle.id) || id.is_some_and(|expected| expected != handle.id) {
        return Err(unavailable());
    }
    Ok(Agent::new(Session {
        backend: agents.box_backend.clone(),
        id: handle.id,
        model: handle.model,
    }))
}

pub(super) async fn list(agents: &Agents, options: &AgentPageOptions) -> BoxliteResult<AgentPage> {
    call(
        agents.box_backend.as_ref(),
        json!({"op":"list","size":options.size()?,"page":options.page_token}),
    )
    .await
}

fn control(options: &AgentControlOptions) -> BoxliteResult<()> {
    if options.idempotency_key.is_some() {
        return unsupported(ADAPTER, "retry keys");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Batch {
    cursor: String,
    events: Vec<Delta>,
    done: bool,
}

#[derive(Deserialize)]
struct Delta {
    turn: String,
    kind: String,
    data: Value,
}

impl Session {
    async fn request<T: DeserializeOwned>(&self, mut request: Value) -> BoxliteResult<T> {
        request["id"] = json!(self.id);
        call(self.backend.as_ref(), request).await
    }

    async fn read_turn(&self, request: Value) -> BoxliteResult<AgentTurnState> {
        let turn: records::Turn = self.request(request).await?;
        if turn.agent_id != self.id {
            return Err(unavailable());
        }
        turn.try_into().map_err(|_| unavailable())
    }

    // The Box keeps a bounded ring. A subscriber that falls behind gets an
    // explicit failure and can recover from items and state without replaying work.
    async fn subscribe(
        &self,
        turn: Option<&str>,
        options: &AgentEventsOptions,
    ) -> BoxliteResult<AgentEventStream> {
        if options.after.is_some() {
            return unsupported(ADAPTER, "resuming an event stream");
        }
        let mut poll = json!({"op":"events","turn":turn});
        let mut batch: Batch = self.request(poll.clone()).await?;
        let session = self.clone();
        let (send, receive) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                for event in batch.events {
                    let value = AgentEvent {
                        cursor: None,
                        agent_id: session.id.clone(),
                        turn_id: Some(event.turn),
                        kind: event.kind,
                        data: event.data,
                    };
                    if send.send(Ok(value)).await.is_err() {
                        return;
                    }
                }
                if batch.done {
                    return;
                }
                poll["cursor"] = json!(batch.cursor);
                tokio::select! {
                    () = send.closed() => return,
                    reply = session.request(poll.clone()) => match reply {
                        Ok(next) => batch = next,
                        Err(error) => {
                            let _ = send.send(Err(error)).await;
                            return;
                        }
                    }
                }
            }
        });
        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(
            receive,
        )))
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
        AgentConfig {
            model: Some(self.model.clone()),
            ..Default::default()
        }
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
                "agent.requests",
                "agent.respond",
                "agent.config",
                "agent.capabilities",
                "turn.wait",
                "turn.state",
                "turn.events",
                "turn.interrupt",
                "turn.steer",
            ]
            .map(String::from)
            .to_vec(),
            input_kinds: vec!["text".into()],
            max_queued_turns: Some(16),
            max_pending_steering: Some(1),
            idempotency_retention: None,
        }
    }
    async fn send(&self, text: &str, options: &AgentSendOptions) -> BoxliteResult<AgentTurnState> {
        if options.idempotency_key.is_some()
            || options.reasoning.is_some()
            || options.data.is_some()
        {
            return unsupported(ADAPTER, "retry keys, reasoning or structured data");
        }
        self.read_turn(json!({"op":"send","text":text,"reject":options.mode==AgentSendMode::Reject,"model":options.model})).await
    }
    async fn turn(&self, id: &str) -> BoxliteResult<AgentTurnState> {
        self.read_turn(json!({"op":"turn","turn":id})).await
    }
    async fn get_state(&self) -> BoxliteResult<AgentState> {
        let state: records::State = self.request(json!({"op":"state"})).await?;
        if state.id != self.id {
            return Err(unavailable());
        }
        state.try_into().map_err(|_| unavailable())
    }
    async fn items(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        self.request(json!({"op":"items","size":options.size()?,"page":options.page_token}))
            .await
    }
    async fn models(&self) -> BoxliteResult<Vec<AgentModel>> {
        Ok(vec![AgentModel {
            id: self.model.clone(),
            name: self.model.clone(),
            reasoning_levels: vec![],
        }])
    }
    async fn requests(&self) -> BoxliteResult<Vec<AgentRequest>> {
        Ok(self.get_state().await?.requests)
    }
    async fn respond(
        &self,
        id: &str,
        response: AgentResponse,
        options: &AgentControlOptions,
    ) -> BoxliteResult<AgentTurnState> {
        control(options)?;
        self.read_turn(json!({"op":"respond","request":id,"response":response}))
            .await
    }
    async fn events(&self, options: &AgentEventsOptions) -> BoxliteResult<AgentEventStream> {
        self.subscribe(None, options).await
    }
    async fn turn_events(
        &self,
        id: &str,
        options: &AgentEventsOptions,
    ) -> BoxliteResult<AgentEventStream> {
        self.subscribe(Some(id), options).await
    }
    async fn interrupt(&self, id: &str, options: &AgentControlOptions) -> BoxliteResult<()> {
        control(options)?;
        self.request(json!({"op":"interrupt","turn":id})).await
    }
    async fn steer(
        &self,
        id: &str,
        text: &str,
        options: &AgentControlOptions,
    ) -> BoxliteResult<AgentSteeringReceipt> {
        control(options)?;
        let receipt: records::Receipt = self
            .request(json!({"op":"steer","turn":id,"text":text}))
            .await?;
        receipt.try_into().map_err(|_| unavailable())
    }
}
