//! Box-owned agents and turns.
//!
//! BoxLite forwards each operation to a coding agent's native interface inside
//! the Box. The agent owns its conversation, execution and recovery; BoxLite
//! owns the Box and the transport. OpenCode starts on demand. The Runner
//! starts Codex before the adapter connects. REST runtimes forward
//! operations to the server's agent API; unsupported operations and options
//! fail with `Unsupported` before reaching the agent.
//!
//! Each implementation is one module whose agent type implements
//! [`AgentBackend`]; `Agents::create` maps the implementation name to it.

mod claude;
mod codex;
mod install;
mod items;
mod opencode;
/// Shared JSON conversion for agent API consumers.
pub mod records;
#[cfg(feature = "rest")]
mod rest;
#[cfg(feature = "test-support")]
mod test_support;
mod types;
pub use items::{
    AgentFileChange, AgentFileChangeKind, AgentItem, AgentItemError, AgentItemKind, AgentItemPage,
    AgentItemStatus, AgentPage, AgentPageOptions, AgentPlanEntry, AgentPlanStatus, AgentSummary,
    AgentToolCall, AgentToolKind, AgentTurnSummary,
};
pub use types::*;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::litebox::box_impl::BoxImpl;
use crate::runtime::backend::{BoxBackend, BoxNetworkBackend};
use crate::{BoxliteError, BoxliteResult};

/// How often `turn.wait` re-reads native turn state.
const TURN_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Bound for one state or item read, however many requests it takes.
const READ_DEADLINE: Duration = Duration::from_secs(60);

/// One agent implementation's native protocol behind `Agent` and `AgentTurn`.
///
/// An operation the native interface lacks keeps its default, which fails with
/// `Unsupported` naming the adapter before anything reaches the Box; supporting
/// it later means overriding that method and listing it in `capabilities`.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait]
trait AgentBackend: Send + Sync + std::fmt::Debug {
    /// Implementation and version named in errors, such as `OpenCode 2.2`.
    fn adapter(&self) -> &str;

    /// Stable implementation name used by the wire contract.
    fn implementation(&self) -> &str;

    /// The native agent ID that `Agents::get` accepts.
    fn id(&self) -> &str;

    /// The configuration the agent last reported to this handle. Only a Codex
    /// thread open in this runtime follows later changes.
    fn config(&self) -> AgentConfig;

    fn capabilities(&self) -> AgentCapabilities;

    async fn send(&self, text: &str, options: &AgentSendOptions) -> BoxliteResult<AgentTurnState>;

    async fn turn(&self, turn_id: &str) -> BoxliteResult<AgentTurnState>;

    async fn events(&self, options: &AgentEventsOptions) -> BoxliteResult<AgentEventStream>;

    async fn close(&self, _options: &AgentControlOptions) -> BoxliteResult<()> {
        unsupported(self.adapter(), "agent.close")
    }

    async fn requests(&self) -> BoxliteResult<Vec<AgentRequest>> {
        unsupported(self.adapter(), "agent.requests")
    }

    async fn respond(
        &self,
        _request_id: &str,
        _response: AgentResponse,
        _options: &AgentControlOptions,
    ) -> BoxliteResult<AgentTurnState> {
        unsupported(self.adapter(), "agent.respond")
    }

    fn state(&self) -> BoxliteResult<AgentState> {
        unsupported(self.adapter(), "agent.state")
    }

    /// Read the agent's state from the native service now, with bounded reads.
    async fn get_state(&self) -> BoxliteResult<AgentState> {
        unsupported(self.adapter(), "agent.get_state")
    }

    /// Read one page of the conversation from native history, newest first.
    async fn items(&self, _options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        unsupported(self.adapter(), "agent.items")
    }

    /// Read the models the agent can switch to within its current provider.
    async fn models(&self) -> BoxliteResult<Vec<AgentModel>> {
        unsupported(self.adapter(), "agent.models")
    }

    async fn turn_events(
        &self,
        _turn_id: &str,
        _options: &AgentEventsOptions,
    ) -> BoxliteResult<AgentEventStream> {
        unsupported(self.adapter(), "turn.events")
    }

    async fn steer(
        &self,
        _turn_id: &str,
        _text: &str,
        _options: &AgentControlOptions,
    ) -> BoxliteResult<AgentSteeringReceipt> {
        unsupported(self.adapter(), "turn.steer")
    }

    async fn interrupt(&self, _turn_id: &str, _options: &AgentControlOptions) -> BoxliteResult<()> {
        unsupported(self.adapter(), "turn.interrupt")
    }
}

/// Box-owned agent namespace, obtained from [`crate::LiteBox::agents`].
#[derive(Clone)]
pub struct Agents {
    usage: crate::telemetry::usage::Usage,
    box_backend: Arc<dyn BoxBackend>,
    network_backend: Arc<dyn BoxNetworkBackend>,
    #[cfg(feature = "test-support")]
    test_backend: bool,
}

impl std::fmt::Debug for Agents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Agents")
            .field("box_id", self.box_backend.id())
            .finish_non_exhaustive()
    }
}

/// Box-owned agent instance with its conversation.
#[derive(Debug, Clone)]
pub struct Agent {
    usage: crate::telemetry::usage::Usage,
    backend: Arc<dyn AgentBackend>,
}

/// One submitted task.
#[derive(Debug, Clone)]
pub struct AgentTurn {
    usage: crate::telemetry::usage::Usage,
    backend: Arc<dyn AgentBackend>,
    state: AgentTurnState,
}

impl Agents {
    pub(crate) fn new(
        box_backend: Arc<dyn BoxBackend>,
        network_backend: Arc<dyn BoxNetworkBackend>,
        usage: &crate::telemetry::usage::Usage,
    ) -> Self {
        Self {
            usage: usage.clone(),
            box_backend,
            network_backend,
            #[cfg(feature = "test-support")]
            test_backend: false,
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_test_backend(mut self) -> Self {
        self.test_backend = true;
        self
    }

    /// Create an agent with initial configuration.
    ///
    /// Select `"opencode"` for the managed OpenCode service or `"codex"`
    /// for a Box whose Runner prepared the Codex app-server. `"claude"`
    /// uses the Claude Code binary and relay settings installed in the Box.
    pub async fn create(&self, agent: &str, options: AgentCreateOptions) -> BoxliteResult<Agent> {
        let mut agent = self.create_inner(agent, options).await?;
        self.usage.count(&["agent.create"]);
        agent.usage = self.usage.clone();
        Ok(agent)
    }
    async fn create_inner(&self, agent: &str, options: AgentCreateOptions) -> BoxliteResult<Agent> {
        #[cfg(feature = "test-support")]
        if self.test_backend {
            return Ok(Agent::for_test());
        }
        #[cfg(feature = "rest")]
        if let Ok(remote) = Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<crate::rest::litebox::RestBox>()
        {
            return rest::create(&remote, agent, &options).await;
        }
        match agent {
            claude::IMPLEMENTATION => {
                self.require_local_runtime()?;
                claude::attach(self, None, &options).await
            }
            codex::IMPLEMENTATION => {
                self.require_local_runtime()?;
                codex::attach(self, None, &options).await
            }
            opencode::IMPLEMENTATION => {
                self.require_local_runtime()?;
                let request = opencode::SessionRequest::new(&options)?;
                let server = self.opencode_server().await?;
                Ok(Agent::new(server.create_session(request).await?))
            }
            _ => Err(unknown_implementation(agent)),
        }
    }

    /// Look up an agent without replaying work.
    pub async fn get(&self, agent_id: &str) -> BoxliteResult<Agent> {
        let mut agent = self.get_inner(agent_id).await?;
        self.usage.count(&["agent.get"]);
        agent.usage = self.usage.clone();
        Ok(agent)
    }
    async fn get_inner(&self, agent_id: &str) -> BoxliteResult<Agent> {
        #[cfg(feature = "test-support")]
        if self.test_backend {
            return Ok(Agent::for_test());
        }
        #[cfg(feature = "rest")]
        if let Ok(remote) = Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<crate::rest::litebox::RestBox>()
        {
            return rest::get(&remote, agent_id).await;
        }
        self.require_local_runtime()?;
        if claude::is_agent_id(agent_id) {
            return claude::attach(self, Some(agent_id), &AgentCreateOptions::default()).await;
        }
        if codex::is_agent_id(agent_id) {
            return codex::attach(self, Some(agent_id), &AgentCreateOptions::default()).await;
        }
        if !opencode::is_session_id(agent_id) {
            return Err(BoxliteError::NotFound(format!(
                "agent {agent_id} not found"
            )));
        }
        let server = self.opencode_server().await?;
        Ok(Agent::new(server.get_session(agent_id).await?))
    }

    /// List the Box's conversations of one implementation, newest first.
    /// Subagent conversations are left out. Codex lists a conversation only
    /// after its first message.
    pub async fn list(&self, agent: &str, options: AgentPageOptions) -> BoxliteResult<AgentPage> {
        #[cfg(feature = "test-support")]
        if self.test_backend {
            return Ok(test_support::agent_page(agent, &options));
        }
        #[cfg(feature = "rest")]
        if let Ok(remote) = Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<crate::rest::litebox::RestBox>()
        {
            return rest::list(&remote, agent, &options).await;
        }
        match agent {
            claude::IMPLEMENTATION => {
                self.require_local_runtime()?;
                claude::list(self, &options).await
            }
            codex::IMPLEMENTATION => {
                self.require_local_runtime()?;
                codex::list(self, &options).await
            }
            opencode::IMPLEMENTATION => {
                self.require_local_runtime()?;
                let request = opencode::ListRequest::new(&options)?;
                self.opencode_server().await?.list(request).await
            }
            _ => Err(unknown_implementation(agent)),
        }
    }

    /// Copy the agent binary at `host_file` into the Box and mount it, as the
    /// agent catalog will (design #2322). For tests until that catalog lands.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn install_from_host(
        &self,
        agent: &str,
        host_file: &std::path::Path,
    ) -> BoxliteResult<()> {
        let local = self.require_local_runtime()?;
        install::AgentInstaller::new(local)
            .install(agent, host_file)
            .await?;
        Ok(())
    }

    /// Resolve the local Box for direct adapter calls and binary installation.
    /// REST create and get dispatch through their backend before this check.
    fn require_local_runtime(&self) -> BoxliteResult<Arc<BoxImpl>> {
        Arc::clone(&self.box_backend)
            .as_any_arc()
            .downcast::<BoxImpl>()
            .map_err(|_| BoxliteError::Unsupported("agents require a local runtime".into()))
    }

    /// Reach OpenCode, using the installed copy when one is recorded and the
    /// image's `opencode` otherwise.
    async fn opencode_server(&self) -> BoxliteResult<Arc<opencode::Server>> {
        let local = self.require_local_runtime()?;
        let bin_dir = install::AgentInstaller::new(local)
            .installed(opencode::IMPLEMENTATION)
            .await?;
        opencode::Server::attach(
            Arc::clone(&self.box_backend),
            Arc::clone(&self.network_backend),
            bin_dir.as_deref(),
        )
        .await
    }
}

impl Agent {
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn for_test() -> Self {
        Self::new(test_support::TestBackend::default())
    }

    fn new(backend: impl AgentBackend + 'static) -> Self {
        Self {
            usage: Default::default(),
            backend: Arc::new(backend),
        }
    }

    /// The agent ID to pass to [`Agents::get`], such as from another process.
    pub fn id(&self) -> &str {
        self.backend.id()
    }

    /// The agent implementation name, such as `opencode`.
    pub fn implementation(&self) -> &str {
        self.backend.implementation()
    }

    /// Stop admissions and close the agent loop.
    pub async fn close(&self, options: AgentControlOptions) -> BoxliteResult<()> {
        self.backend
            .close(&options)
            .await
            .inspect(|_| self.usage.count(&["agent.close"]))
    }

    /// Submit text. The default `queue` mode waits until the agent is idle.
    pub async fn send(&self, text: &str, options: AgentSendOptions) -> BoxliteResult<AgentTurn> {
        let state = self.backend.send(text, &options).await?;
        self.usage.count(&["agent.send"]);
        Ok(self.turn(state))
    }

    /// Look up a turn without executing it.
    pub async fn get_turn(&self, turn_id: &str) -> BoxliteResult<AgentTurn> {
        let state = self.backend.turn(turn_id).await?;
        self.usage.count(&["turn.get"]);
        Ok(self.turn(state))
    }

    /// Open the agent's live events; events emitted before opening are not replayed.
    pub async fn events(&self, options: AgentEventsOptions) -> BoxliteResult<AgentEventStream> {
        self.backend
            .events(&options)
            .await
            .inspect(|_| self.usage.count(&["agent.events"]))
    }

    /// Read outstanding questions and permissions.
    pub async fn requests(&self) -> BoxliteResult<Vec<AgentRequest>> {
        self.backend
            .requests()
            .await
            .inspect(|_| self.usage.count(&["agent.requests"]))
    }

    /// Answer a typed request; a terminal question may create an answering turn.
    pub async fn respond(
        &self,
        request_id: &str,
        response: AgentResponse,
        options: AgentControlOptions,
    ) -> BoxliteResult<AgentTurn> {
        let keys = crate::telemetry::usage::options::respond(&response);
        let state = self.backend.respond(request_id, response, &options).await?;
        self.usage.count(keys);
        Ok(self.turn(state))
    }

    /// Read a consistent snapshot.
    pub fn state(&self) -> BoxliteResult<AgentState> {
        self.backend
            .state()
            .inspect(|_| self.usage.count(&["agent.state"]))
    }

    /// Read the agent's state now: its status, the running turn, queued turns
    /// and the requests that block it. Unlike [`Agent::state`] this asks the
    /// native service, and it neither changes nor depends on any other call.
    pub async fn get_state(&self) -> BoxliteResult<AgentState> {
        self.backend.get_state().await
    }

    /// Read one page of the conversation, newest item first. Items come from
    /// the agent's own history on every call; an item keeps its ID across
    /// reads, so a client replaces what it holds with what it reads again.
    pub async fn items(&self, options: AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        self.backend.items(&options).await
    }

    /// Read the models the agent can switch to, for [`AgentSendOptions::model`].
    /// The agent reports them, so a listed model may still be refused by the
    /// account that pays for it.
    pub async fn models(&self) -> BoxliteResult<Vec<AgentModel>> {
        self.backend.models().await
    }

    /// Read the configuration this handle knows. Get the agent again after
    /// changing its model: most handles keep what they were obtained with.
    pub fn config(&self) -> BoxliteResult<AgentConfig> {
        self.usage.count(&["agent.config"]);
        Ok(self.backend.config())
    }

    /// Read adapter guarantees and limits.
    pub fn capabilities(&self) -> BoxliteResult<AgentCapabilities> {
        self.usage.count(&["agent.capabilities"]);
        Ok(self.backend.capabilities())
    }

    fn turn(&self, state: AgentTurnState) -> AgentTurn {
        AgentTurn {
            usage: self.usage.clone(),
            backend: Arc::clone(&self.backend),
            state,
        }
    }
}

impl AgentTurn {
    /// Wait for a terminal result. An expired timeout returns `InvalidState`
    /// and leaves the turn running. A turn whose execution ended without a
    /// recorded outcome, such as one cut off and never resumed, also returns
    /// `InvalidState`: whether its work took effect is unknown.
    pub async fn wait(&self, options: AgentWaitOptions) -> BoxliteResult<AgentResult> {
        let observe = async {
            loop {
                let state = self.backend.turn(&self.state.id).await?;
                let has_known_outcome = matches!(
                    state.status,
                    AgentTurnStatus::Completed
                        | AgentTurnStatus::Cancelled
                        | AgentTurnStatus::Failed
                );
                if let Some(result) = state.result {
                    if has_known_outcome && state.status == result.status {
                        self.usage.count(&["turn.wait"]);
                        return Ok(result);
                    }
                    return Err(BoxliteError::InvalidState(format!(
                        "turn {} has status {:?} with result status {:?}",
                        self.state.id, state.status, result.status
                    )));
                }
                if has_known_outcome || state.status == AgentTurnStatus::Unknown {
                    return Err(BoxliteError::InvalidState(format!(
                        "turn {} ended without a recorded outcome",
                        self.state.id
                    )));
                }
                tokio::time::sleep(TURN_POLL_INTERVAL).await;
            }
        };
        let Some(timeout) = options.timeout else {
            return observe.await;
        };
        tokio::time::timeout(timeout, observe)
            .await
            .unwrap_or_else(|_| {
                Err(BoxliteError::InvalidState(format!(
                    "turn {} did not finish within {timeout:?}; it keeps running",
                    self.state.id
                )))
            })
    }

    /// Open this turn's view of the agent's events.
    pub async fn events(&self, options: AgentEventsOptions) -> BoxliteResult<AgentEventStream> {
        self.backend
            .turn_events(&self.state.id, &options)
            .await
            .inspect(|_| self.usage.count(&["turn.events"]))
    }

    /// Steer this turn, never silently queue a new one.
    pub async fn steer(
        &self,
        text: &str,
        options: AgentControlOptions,
    ) -> BoxliteResult<AgentSteeringReceipt> {
        self.backend
            .steer(&self.state.id, text, &options)
            .await
            .inspect(|_| self.usage.count(&["turn.steer"]))
    }

    /// Confirm interruption of this agent loop, not background processes in the Box.
    pub async fn interrupt(&self, options: AgentControlOptions) -> BoxliteResult<()> {
        self.backend
            .interrupt(&self.state.id, &options)
            .await
            .inspect(|_| self.usage.count(&["turn.interrupt"]))
    }

    /// Read the snapshot taken when this handle was obtained.
    pub fn state(&self) -> BoxliteResult<AgentTurnState> {
        self.usage.count(&["turn.state"]);
        Ok(self.state.clone())
    }
}

/// End what reads the Box several times at `READ_DEADLINE`. Each request has its own
/// timeout, and a stalling service in the Box could spend them all.
async fn within_deadline<T>(
    operation: &str,
    read: impl Future<Output = BoxliteResult<T>>,
) -> BoxliteResult<T> {
    tokio::time::timeout(READ_DEADLINE, read)
        .await
        .unwrap_or_else(|_| {
            Err(BoxliteError::Network(format!(
                "{operation} did not finish within {READ_DEADLINE:?}"
            )))
        })
}

fn unknown_implementation(agent: &str) -> BoxliteError {
    BoxliteError::Unsupported(format!(
        "agent implementation {agent:?} is not supported; supported: {}, {}, {}",
        opencode::IMPLEMENTATION,
        codex::IMPLEMENTATION,
        claude::IMPLEMENTATION
    ))
}

fn unsupported<T>(adapter: &str, operation: &str) -> BoxliteResult<T> {
    Err(BoxliteError::Unsupported(format!(
        "{operation} is not supported by {adapter}"
    )))
}

#[cfg(test)]
mod tests;
