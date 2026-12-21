//! SSH control with implicit startup restricted to configuration.

use std::{fmt, sync::Arc, time::Duration};

use boxlite_shared::{self as proto, BoxliteError, BoxliteResult, constants::ssh::DRAIN_TIMEOUT};
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};

use super::box_impl::BoxImpl;
use crate::runtime::backend::BoxBackend;

// Allow guest cleanup plus communication and scheduling overhead after startup.
const SSH_TIMEOUT: Duration = Duration::from_secs(DRAIN_TIMEOUT.as_secs() + 5);
// Background collection must yield quickly to lifecycle changes.
const SSH_USAGE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshUsageBatch {
    pub events: Vec<SshUsageEvent>,
    pub dropped_total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshUsageEvent {
    pub id: String,
    pub occurred_at_ms: u64,
}

impl TryFrom<proto::SshUsageResponse> for SshUsageBatch {
    type Error = BoxliteError;

    fn try_from(response: proto::SshUsageResponse) -> BoxliteResult<Self> {
        if response.events.len() > proto::ssh_usage::SSH_USAGE_CAPACITY
            || response.events.iter().any(|event| {
                event.id.len() != 36
                    || uuid::Uuid::parse_str(&event.id).is_err()
                    || event.occurred_at_ms > i64::MAX as u64
            })
        {
            return Err(BoxliteError::Rpc(
                "SSH usage: invalid observation batch".into(),
            ));
        }
        Ok(Self {
            events: response
                .events
                .into_iter()
                .map(|event| SshUsageEvent {
                    id: event.id,
                    occurred_at_ms: event.occurred_at_ms,
                })
                .collect(),
            dropped_total: response.dropped_total,
        })
    }
}

enum StartupPolicy {
    AllowStart,
    ExistingVmOnly,
    RequireRunning,
}

/// Complete guest SSH configuration, persisted on the container disk.
///
/// Configuration deserializes strictly; REST serialization stays internal.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshConfig {
    pub listen_address: String,
    pub host_private_key: String,
    pub accounts: Vec<SshAccount>,
}

/// Credentials accepted for one SSH login (not a container OS identity).
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshAccount {
    pub login: String,
    #[serde(default)]
    pub authorized_keys: Vec<String>,
    #[serde(default)]
    pub ca: Option<SshCaConfig>,
}

/// Certificate authority and required certificate principal.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshCaConfig {
    pub public_key: String,
    pub principal: String,
}

impl fmt::Debug for SshConfig {
    /// Retain the listener address for diagnostics without exposing the host key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConfig")
            .field("listen_address", &self.listen_address)
            .field("host_private_key", &"[REDACTED]")
            .field("accounts", &self.accounts)
            .finish()
    }
}

impl fmt::Debug for SshAccount {
    /// Identify the login while redacting its authorized keys and CA credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshAccount")
            .field("login", &self.login)
            .field("authorized_keys", &"[REDACTED]")
            .field("ca", &self.ca)
            .finish()
    }
}

impl fmt::Debug for SshCaConfig {
    /// Redact both the CA key and principal from credential diagnostics.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshCaConfig")
            .field("public_key", &"[REDACTED]")
            .field("principal", &"[REDACTED]")
            .finish()
    }
}

/// Guest listener state and public host identity; contains no credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshStatus {
    pub enabled: bool,
    pub generation: u64,
    pub listen_address: String,
    pub host_public_key: String,
    pub host_key_fingerprint: String,
}

/// Owned SSH control handle; only configuration may implicitly start the box.
///
/// `configure()` may start boxes using the image's default command.
/// With an explicit `BoxOptions.cmd` or `entrypoint`, a Configured or Stopped box returns
/// `InvalidState`: call `LiteBox::start()` first. This also applies to fresh
/// handles obtained through `runtime.get()` after stopping the box.
///
/// `status()`, `enable()` and `disable()` never start the VM or its main command.
/// On local Configured or Stopped boxes, enable/disable return `InvalidState`.
/// Status on valid Configured or Stopped handles returns generation zero and
/// empty address and host identity fields. Running handles use the existing guest,
/// including after runtime recovery or attach before start. Spent handles return
/// `Stopped`; other lifecycle states return `InvalidState`. Status is an observation
/// at call time and does not prevent a concurrent `configure()` from enabling SSH.
/// Disable while running to persist the disabled switch.
///
/// For the local backend, after startup each operation has a total 15-second
/// budget: the guest's 10-second cleanup limit plus 5 seconds for
/// communication and scheduling, from interface acquisition through the RPC;
/// VM and container startup do not. Guest `DeadlineExceeded` remains
/// [`BoxliteError::Rpc`] with the original status context. Runtime shutdown
/// rejects new operations and cancels interface acquisition, container startup,
/// and RPCs; for detached boxes, in-progress VM initialization finishes before
/// cancellation is returned, while non-detached auto-started boots are
/// cancelled and rolled back. Operations are
/// not retried, and timeout or cancellation does not undo a configuration the
/// guest already applied. REST-backed handles support all four operations
/// with one HTTP request each. The SSH guide (`docs/guides/ssh.md`) owns the
/// HTTP contract.
#[derive(Clone)]
pub struct SshHandle {
    usage: crate::telemetry::usage::Usage,
    backend: Arc<dyn BoxBackend>,
}

impl fmt::Debug for SshHandle {
    /// Identify the box without traversing backend state or guest credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshHandle")
            .field("box_id", self.backend.id())
            .finish_non_exhaustive()
    }
}

impl SshHandle {
    pub(crate) fn with_usage(mut self, usage: &crate::telemetry::usage::Usage) -> Self {
        self.usage = usage.clone();
        self
    }

    /// Drain bounded local authentication evidence without starting a Box.
    /// No network reporting is initiated; a Cloud collector owns delivery.
    #[doc(hidden)]
    pub async fn runner_take_usage(&self) -> BoxliteResult<SshUsageBatch> {
        self.backend.ssh_take_usage().await
    }

    /// Receive accepted authentications from the current guest until shutdown.
    #[doc(hidden)]
    pub async fn runner_watch_usage(
        &self,
    ) -> BoxliteResult<BoxStream<'static, BoxliteResult<SshUsageBatch>>> {
        self.backend.ssh_watch_usage().await
    }

    /// Retain the backend without starting it; the backend decides SSH support.
    pub(super) fn new(backend: Arc<dyn BoxBackend>) -> Self {
        Self {
            usage: Default::default(),
            backend,
        }
    }

    /// Persist and enable SSH configuration, disconnecting existing clients.
    /// Startup follows the policy described on [`SshHandle`].
    pub async fn configure(&self, config: SshConfig) -> BoxliteResult<SshStatus> {
        self.backend
            .ssh_configure(config)
            .await
            .inspect(|_| self.usage.count(&["ssh.configure"]))
    }

    /// Enable saved configuration without restarting a healthy SSH listener.
    /// Requires a running local box and an existing configuration.
    pub async fn enable(&self) -> BoxliteResult<SshStatus> {
        self.backend
            .ssh_enable()
            .await
            .inspect(|_| self.usage.count(&["ssh.enable"]))
    }

    /// Query SSH state without starting the VM or container main command.
    pub async fn status(&self) -> BoxliteResult<SshStatus> {
        self.backend
            .ssh_status()
            .await
            .inspect(|_| self.usage.count(&["ssh.status"]))
    }

    /// Stop SSH and disconnect clients, retaining credentials. Repeated calls are supported.
    /// Requires a running local box; never starts the VM or container main command.
    pub async fn disable(&self) -> BoxliteResult<SshStatus> {
        self.backend
            .ssh_disable()
            .await
            .inspect(|_| self.usage.count(&["ssh.disable"]))
    }
}

/// Local SSH control policy; `BoxBackend` forwards to these verbatim.
impl BoxImpl {
    pub(crate) async fn ssh_watch_usage(
        &self,
    ) -> BoxliteResult<BoxStream<'static, BoxliteResult<SshUsageBatch>>> {
        use futures::StreamExt;

        let stopped = || BoxliteError::Stopped("SSH usage: guest is not running".into());
        let session = self.existing_ssh_session()?.ok_or_else(stopped)?;
        let open = async {
            session
                .ssh()
                .await?
                .watch_usage()
                .await
                .map_err(|status| map_tonic_err("watch usage", *status))
        };
        let stream = tokio::select! {
            biased;
            _ = self.shutdown_token.cancelled() => return Err(stopped()),
            result = tokio::time::timeout(SSH_USAGE_TIMEOUT, open) => result
                .map_err(|_| BoxliteError::Rpc("SSH usage subscription timed out".into()))??,
        };
        Ok(stream
            .map(|message| {
                message
                    .map_err(|s| map_tonic_err("watch usage", s))?
                    .try_into()
            })
            .take_until(self.shutdown_token.clone().cancelled_owned())
            .boxed())
    }

    pub(crate) async fn ssh_take_usage(&self) -> BoxliteResult<SshUsageBatch> {
        if self.shutdown_token.is_cancelled() {
            return Err(BoxliteError::Stopped(
                "SSH usage: runtime is shutting down".into(),
            ));
        }
        let Some(session) = self.existing_ssh_session()? else {
            return Ok(SshUsageBatch::default());
        };
        tokio::select! {
            biased;
            _ = self.shutdown_token.cancelled() => Err(BoxliteError::Stopped("SSH usage: runtime is shutting down".into())),
            result = tokio::time::timeout(SSH_USAGE_TIMEOUT, async {
                let response = session.ssh().await?.take_usage().await.map_err(|status| {
                    if status.code() == tonic::Code::Unimplemented {
                        BoxliteError::Unsupported("SSH usage is unavailable on this guest".into())
                    } else {
                        map_tonic_err("usage", *status)
                    }
                })?;
                response.try_into()
            }) => result.unwrap_or_else(|_| Err(BoxliteError::Rpc("SSH usage collection timed out".into()))),
        }
    }

    pub(crate) async fn ssh_configure(&self, config: SshConfig) -> BoxliteResult<SshStatus> {
        self.run_ssh(
            "configure",
            StartupPolicy::AllowStart,
            proto::SshControlRequest {
                config: Some(config_to_proto(config)),
                enable: Some(true),
            },
        )
        .await
    }

    pub(crate) async fn ssh_enable(&self) -> BoxliteResult<SshStatus> {
        self.run_ssh(
            "enable",
            StartupPolicy::RequireRunning,
            proto::SshControlRequest {
                config: None,
                enable: Some(true),
            },
        )
        .await
    }

    pub(crate) async fn ssh_status(&self) -> BoxliteResult<SshStatus> {
        self.run_ssh(
            "status",
            StartupPolicy::ExistingVmOnly,
            proto::SshControlRequest::default(),
        )
        .await
    }

    pub(crate) async fn ssh_disable(&self) -> BoxliteResult<SshStatus> {
        self.run_ssh(
            "disable",
            StartupPolicy::RequireRunning,
            proto::SshControlRequest {
                config: None,
                enable: Some(false),
            },
        )
        .await
    }

    /// Share control policy without cancelling VM initialization midway through
    /// its transfer of resources into LiveState, matching exec's startup boundary.
    async fn run_ssh(
        &self,
        name: &str,
        startup: StartupPolicy,
        request: proto::SshControlRequest,
    ) -> BoxliteResult<SshStatus> {
        let stopped =
            || BoxliteError::Stopped(format!("SSH {name}: box {} stopped", self.config.id));
        if self.shutdown_token.is_cancelled() {
            return Err(stopped());
        }
        let session = match startup {
            StartupPolicy::AllowStart => self.ssh_session().await.map(Some),
            StartupPolicy::ExistingVmOnly | StartupPolicy::RequireRunning => {
                self.existing_ssh_session()
            }
        }
        .map_err(|error| match error {
            BoxliteError::Stopped(_) => stopped(),
            error => error,
        })?;
        tokio::select! {
            biased;
            _ = self.shutdown_token.cancelled() => Err(stopped()),
            result = tokio::time::timeout(SSH_TIMEOUT, async {
                let Some(session) = session else {
                    if matches!(startup, StartupPolicy::RequireRunning) {
                        return Err(BoxliteError::InvalidState(format!(
                            "SSH {name}: box {} is not running; start it first", self.config.id
                        )));
                    }
                    return Ok(SshStatus {
                        enabled: false,
                        generation: 0,
                        listen_address: String::new(),
                        host_public_key: String::new(),
                        host_key_fingerprint: String::new(),
                    });
                };
                let response = session.ssh().await?.control(request).await
                    .map_err(|status| map_tonic_err(name, *status))?;
                status_from_proto(name, response.status)
            }) => result.unwrap_or_else(|_| Err(BoxliteError::Rpc(format!(
                "SSH {name}: timed out after {} seconds for box {}",
                SSH_TIMEOUT.as_secs(), self.config.id
            )))),
        }
    }
}

/// Preserve each login's credentials when crossing from the public API to the wire.
fn config_to_proto(config: SshConfig) -> proto::SshConfig {
    proto::SshConfig {
        listen_address: config.listen_address,
        host_private_key: config.host_private_key,
        accounts: config
            .accounts
            .into_iter()
            .map(|account| proto::SshAccount {
                login: account.login,
                authorized_keys: account.authorized_keys,
                ca: account.ca.map(|ca| proto::SshCaConfig {
                    public_key: ca.public_key,
                    principal: ca.principal,
                }),
            })
            .collect(),
    }
}

/// Reject a missing status instead of treating an incomplete reply as disabled SSH.
fn status_from_proto(name: &str, status: Option<proto::SshStatus>) -> BoxliteResult<SshStatus> {
    let status = status
        .ok_or_else(|| BoxliteError::Internal(format!("SSH {name}: response missing status")))?;
    Ok(SshStatus {
        enabled: status.enabled,
        generation: status.generation,
        listen_address: status.listen_address,
        host_public_key: status.host_public_key,
        host_key_fingerprint: status.host_key_fingerprint,
    })
}

/// Preserve actionable guest error categories and include the failed SSH operation.
fn map_tonic_err(name: &str, status: tonic::Status) -> BoxliteError {
    let message = format!("SSH {name}: {status}");
    match status.code() {
        tonic::Code::InvalidArgument => BoxliteError::InvalidArgument(message),
        tonic::Code::FailedPrecondition => BoxliteError::InvalidState(message),
        tonic::Code::Unimplemented => BoxliteError::Unsupported(message),
        _ => BoxliteError::Rpc(message),
    }
}

const _: () = {
    /// Reject public SSH types that cannot be shared across async tasks.
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<SshHandle>;
    let _ = assert_send_sync::<SshConfig>;
    let _ = assert_send_sync::<SshAccount>;
    let _ = assert_send_sync::<SshCaConfig>;
    let _ = assert_send_sync::<SshStatus>;
};
