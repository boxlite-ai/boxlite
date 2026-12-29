use super::*;
use crate::{
    audit::RequestAudit,
    http::replay,
    store::{
        lifecycle::access::{Authorization, STATE, Target},
        replay::{Claim, Decision},
        runner::Host,
    },
};
use bytes::Bytes;
use cp_contracts::dispatch::{Command, CommandOutput, EXEC_FORMAT, ExecStage};
use cp_rpc::ExecLink;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout_at},
};

const BUSY: ApiError = ApiError::new(429, "resource_exhausted");
const UPSTREAM: ApiError = ApiError::new(503, "upstream_unavailable");
const LOST: ApiError = ApiError::new(502, "upstream_unavailable");
const GATEWAY_TIMEOUT: ApiError = ApiError::new(504, "timeout");
const UNSUPPORTED: ApiError = ApiError::new(501, "unsupported");

type Route = (String, String, SocketAddr, u64, u64);
type Idle = HashMap<Route, Vec<(Instant, ExecLink, OwnedSemaphorePermit)>>;
pub(super) struct Connections {
    idle: Arc<Mutex<Idle>>,
    bytes: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    idle_slots: Arc<Semaphore>,
}

impl Connections {
    pub(super) fn new(cfg: &Settings, tasks: &TaskTracker, stop: CancellationToken) -> Self {
        let idle = Arc::new(Mutex::new(Idle::new()));
        let pool = idle.clone();
        let lifetime = cfg.rpc.idle;
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(lifetime) => {}
                }
                pool.lock().unwrap().retain(|_, links| {
                    links.retain(|(at, link, _)| at.elapsed() < lifetime && link.valid());
                    !links.is_empty()
                });
            }
        });
        Self {
            idle,
            bytes: Arc::new(Semaphore::new(512 << 20)),
            slots: Arc::new(Semaphore::new((cfg.rpc.connections / 4).clamp(1, 256))),
            idle_slots: Arc::new(Semaphore::new(cfg.rpc.connections / 4)),
        }
    }
}

pub(crate) struct Request {
    pub token: String,
    pub org: Option<Uuid>,
    pub name: String,
    pub key: ResultOf<Option<String>>,
    pub body: Value,
    pub query: String,
    pub start: Instant,
}

pub(crate) enum Payload {
    Output(CommandOutput),
    Replay(Bytes),
}
pub(crate) struct Response {
    pub payload: Payload,
    pub deadline: Instant,
    pub permits: [OwnedSemaphorePermit; 2],
}

#[derive(serde::Deserialize)]
struct Input {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    working_dir: Option<String>,
    user: Option<String>,
    max_output_bytes: Option<u32>,
    timeout_seconds: Option<f64>,
    #[serde(default)]
    tty: bool,
}

fn parse(body: Value) -> ResultOf<Command> {
    match body.get("sync") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) | None => return Err(UNSUPPORTED),
        _ => return Err(INVALID),
    }
    if body.get("stdin").is_some() {
        return Err(INVALID);
    }
    let mut input: Input = serde_json::from_value(body).map_err(|_| INVALID)?;
    let seconds = input.timeout_seconds.unwrap_or(30.0);
    if input.tty || !(0.1..=300.).contains(&seconds) {
        return Err(INVALID);
    }
    // Only the caller's JSON participates in the fingerprint. The runtime
    // supplies the actual container selector at the guest boundary.
    input.env.remove("BOXLITE_EXECUTOR");
    let command = Command {
        program: input.command,
        args: input.args,
        env: input.env,
        working_dir: input.working_dir,
        user: input.user,
        timeout_us: (seconds * 1e6).round() as u64,
        max_output_bytes: input.max_output_bytes.unwrap_or(1 << 20),
    };
    command.valid().then_some(command).ok_or(INVALID)
}

impl Boxes {
    async fn access(
        &self,
        token: &str,
        org: Option<Uuid>,
        name: &str,
        write: bool,
    ) -> ResultOf<Authorization> {
        let credential = self.core.access.box_credential(token, write).await?;
        self.core
            .lifecycle
            .authorize(credential, org, name, write)
            .await
    }

    async fn resume_target(
        &self,
        who: Identity,
        target: Target,
        token: &str,
        name: &str,
        id: &str,
    ) -> ResultOf<Target> {
        let before = target.binding;
        let operation_id = Uuid::new_v4().to_string();
        let org = Uuid::parse_str(&who.org_id).map_err(|_| STATE)?;
        let caller = who.caller_id.clone();
        let op = self.core.operation(
            who,
            operation_id.clone(),
            id.into(),
            Action::Start,
            before.box_id.clone(),
        )?;
        self.core
            .change(
                op,
                Lifecycle {
                    action: Action::Start,
                    operation_id,
                    request_hash: id.into(),
                    traceparent: String::new(),
                    force: false,
                },
            )
            .await?;
        // A name or credential can change while Start waits on a Runner.
        let refreshed = self.access(token, Some(org), name, true).await?;
        let current = refreshed.target?;
        let after = &current.binding;
        if refreshed.who.caller_id != caller
            || before.org_id != after.org_id
            || before.box_id != after.box_id
            || before.owner_version != after.owner_version
            || before.runner_id != after.runner_id
            || before.instance_id != after.instance_id
            || before.run_epoch.checked_add(1) != Some(after.run_epoch)
            || before.box_version.checked_add(1) != Some(after.box_version)
        {
            return Err(STATE);
        }
        Ok(current)
    }

    pub(crate) async fn get_target(
        &self,
        token: &str,
        org: Option<Uuid>,
        name: &str,
        audit: &mut RequestAudit,
    ) -> ResultOf<Value> {
        let auth = self.access(token, org, name, false).await?;
        audit.org_id = Some(auth.who.org_id);
        let target = auth.target?;
        audit.box_id = Some(target.binding.box_id);
        target.body.filter(|_| !target.pending).ok_or(NOT_FOUND)
    }

    pub(crate) async fn sync_exec(
        &self,
        req: Request,
        audit: &mut RequestAudit,
    ) -> ResultOf<Response> {
        let start = req.start;
        let send_by = start + Duration::from_secs(5);
        let core = self.core.clone();
        let slot = core
            .exec
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| BUSY)?;
        let auth = timeout_at(send_by, self.access(&req.token, req.org, &req.name, true))
            .await
            .map_err(|_| ApiError::new(503, "database_error"))??;
        audit.org_id = Some(auth.who.org_id.clone());
        let target = auth.target.as_ref().map(|t| t.binding.box_id.clone());
        audit.box_id = target.as_ref().ok().cloned();
        core.balance(&auth.who.org_id, send_by).await?;
        let id = audit.id.to_string();
        let replay = if let Some(key) = req.key? {
            let digest = replay::operation_id(&auth.who, "startExecution", Some(&key))?;
            let hash = replay::hash(Some(&req.name), &req.query, &req.body)?;
            let bound = target.unwrap_or_else(|e| {
                if e.status == 409 {
                    "!".into()
                } else {
                    String::new()
                }
            });
            Some((digest, hash, bound))
        } else {
            None
        };
        let explicit = req.body.get("sync") == Some(&Value::Bool(true));
        let command = parse(req.body);
        let budget = command
            .as_ref()
            .map_or(Duration::ZERO, |c| Duration::from_micros(c.timeout_us));
        let bytes = command.as_ref().map_or(0, |c| c.max_output_bytes * 6)
            + if replay.is_some() { 6 << 20 } else { 256 << 10 };
        let memory = core
            .exec
            .bytes
            .clone()
            .try_acquire_many_owned(bytes)
            .map_err(|_| BUSY)?;
        let permits = [slot, memory];
        let deadline = start + budget + Duration::from_secs(25);
        let claim = if let Some((digest, hash, bound)) = replay {
            let result = timeout_at(
                send_by,
                Claim::acquire(core.runners.cache.clone(), &digest, hash, bound),
            )
            .await
            .map_err(|_| ApiError::new(503, "idempotency_storage_unavailable"))??;
            match result {
                Decision::Replay(body, bytes) => {
                    core.balance(&auth.who.org_id, send_by).await?;
                    audit.execution = Some(crate::audit::ExecutionAudit {
                        stage: "replay",
                        elapsed_ms: 0,
                        bytes,
                    });
                    return Ok(Response {
                        payload: Payload::Replay(body),
                        deadline,
                        permits,
                    });
                }
                Decision::Submit(claim) => Some(claim),
            }
        } else {
            None
        };
        let backend = self.clone();
        let keyed = claim.is_some();
        let task = async move |stage: &mut &'static str| {
            let mut retryable = false;
            let result = {
                let run = async {
                    let mut target = auth.target?;
                    if let Some(failure) = target.failure {
                        return Err(failure);
                    }
                    // A committed allocation for this run proves Create obtained
                    // its grant. An exec never consumes a second Box grant.
                    if !target.admitted {
                        retryable = true;
                        return Err(STATE);
                    }
                    if let Err(error) = core.balance(&auth.who.org_id, send_by).await {
                        retryable = true;
                        return Err(error);
                    }
                    if !explicit {
                        return Err(command.err().unwrap_or(UNSUPPORTED));
                    }
                    if target.pending {
                        return Err(STATE);
                    }
                    if target.state == "STOPPED" {
                        if !target.resume {
                            retryable = true;
                            return Err(STATE);
                        }
                        target = backend
                            .resume_target(auth.who, target, &req.token, &req.name, &id)
                            .await?;
                    }
                    core.dispatch_exec(
                        target,
                        command?,
                        id,
                        send_by,
                        start + budget + Duration::from_secs(15),
                        stage,
                    )
                    .await
                };
                if let Some(claim) = &claim {
                    tokio::select! {
                        result = run => result,
                        _ = claim.heartbeat() => unreachable!(),
                        _ = core.stop.cancelled() => return Err(UPSTREAM),
                    }
                } else {
                    run.await
                }
            };
            if let Some(claim) = &claim {
                match &result {
                    Ok(output) => claim.complete(output).await,
                    Err(_) if retryable => claim.update("retryable", "").await,
                    Err(e) if e.status >= 500 && e.status != 501 => {
                        claim.update("platform", "").await
                    }
                    Err(_) => claim.update("unknown", "").await,
                }
            }
            Ok(Response {
                payload: Payload::Output(result?),
                deadline,
                permits,
            })
        };
        // After the handoff the owner can still store the original result if
        // HTTP disconnects. No second submission is needed to recover it.
        let bounded = async move {
            let mut stage = "admission";
            let result = timeout_at(deadline, task(&mut stage))
                .await
                .unwrap_or(Err(GATEWAY_TIMEOUT));
            (stage, result)
        };
        let (stage, result) = if keyed {
            self.core.tasks.spawn(bounded).await.map_err(|_| UPSTREAM)?
        } else {
            bounded.await
        };
        let bytes = match result.as_ref().map(|r| &r.payload) {
            Ok(Payload::Output(o)) => o.stdout.len() + o.stderr.len(),
            _ => 0,
        };
        audit.execution = Some(crate::audit::ExecutionAudit {
            stage,
            elapsed_ms: 0,
            bytes,
        });
        result
    }
}

impl Core {
    async fn balance(&self, org: &str, by: Instant) -> ResultOf<()> {
        timeout_at(by, self.ops.quota.check_balance(org))
            .await
            .map_err(|_| UPSTREAM)?
            .map_err(|reason| reason.error())
    }

    async fn dispatch_exec(
        &self,
        target: Target,
        command: Command,
        id: String,
        send_by: Instant,
        until: Instant,
        stage: &mut &'static str,
    ) -> ResultOf<CommandOutput> {
        let mut request = target.binding;
        if !target.admitted {
            return Err(STATE);
        }
        if target.pending
            || target.state != "STARTED"
            || request.instance_id.is_empty()
            || request.run_epoch == 0
            || request.owner_version == 0
            || request.box_version == 0
        {
            return Err(STATE);
        }
        let snapshot = timeout_at(send_by, self.runners.route(&request.runner_id))
            .await
            .map_err(|_| UPSTREAM)?
            .map_err(|_| UPSTREAM)?;
        let formats: Vec<String> = serde_json::from_str(
            snapshot
                .registration
                .get("supported_wire_formats")
                .ok_or(UPSTREAM)?,
        )
        .map_err(|_| UPSTREAM)?;
        if !formats.iter().any(|s| s == EXEC_FORMAT) {
            return Err(UNSUPPORTED);
        }
        let host = snapshot.host;
        if host.control.retiring || host.position.ledger_epoch != self.cfg.ledger_epoch {
            return Err(UPSTREAM);
        }
        let limit = command.max_output_bytes as usize;
        request.runner_process_id = host.process.clone();
        request.command = Some(command);
        request.request_id = id.clone();
        request.accept_until_ms = now()
            + send_by
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
        let epoch = request.run_epoch;
        let route = (
            host.id.clone(),
            host.process.clone(),
            host.addr,
            host.position.stream_epoch,
            host.position.ledger_epoch,
        );
        let mut link = timeout_at(send_by, self.exec_link(&host, &route))
            .await
            .map_err(|_| UPSTREAM)??;
        self.balance(&request.org_id, send_by).await?;
        *stage = "dispatch";
        let reply = link.execute(request, send_by, until).await.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                GATEWAY_TIMEOUT
            } else {
                LOST
            }
        })?;
        if reply.request_id != id
            || reply.runner_process_id != host.process
            || reply.run_epoch != epoch
        {
            return Err(LOST);
        }
        {
            let mut pool = self.exec.idle.lock().unwrap();
            if let Ok(permit) = self.exec.idle_slots.clone().try_acquire_owned() {
                let links = pool.entry(route).or_default();
                if links.len() < 4 {
                    links.push((Instant::now(), link, permit));
                }
            }
        }
        *stage = match reply.stage() {
            ExecStage::Rejected => "rejected",
            ExecStage::Unknown => "unknown",
            ExecStage::TimedOut => "timed_out",
            ExecStage::Exited => "exited",
        };
        if reply.stage() == ExecStage::Exited
            && reply.error.is_empty()
            && !reply.execution_id.is_empty()
        {
            return reply
                .output
                .filter(|out| {
                    out.stdout.len() <= limit + 2
                        && out.stderr.len() <= limit + 2
                        && out.error_message.as_ref().is_none_or(|m| m.len() <= 65536)
                })
                .ok_or(LOST);
        }
        Err(match reply.error.as_str() {
            "timeout" => ApiError::new(408, "timeout"),
            "unsupported" => UNSUPPORTED,
            "invalid_state" => STATE,
            "stopped" => ApiError::new(409, "stopped"),
            "invalid_argument" => INVALID,
            "resource_exhausted" => BUSY,
            "upstream_unavailable" => UPSTREAM,
            "instance_missing" => LOST,
            "execution_failed" => ApiError::new(422, "execution_failed"),
            "database_error" => ApiError::new(503, "database_error"),
            "engine_unavailable" => ApiError::new(503, "engine_unavailable"),
            "network_unavailable" => ApiError::new(503, "network_unavailable"),
            "internal" => ApiError::new(500, "internal"),
            _ => LOST,
        })
    }

    async fn exec_link(&self, host: &Host, key: &Route) -> ResultOf<ExecLink> {
        if let Some(links) = self.exec.idle.lock().unwrap().get_mut(key) {
            while let Some((at, link, _)) = links.pop() {
                if link.valid() && at.elapsed() < self.cfg.rpc.idle {
                    return Ok(link);
                }
            }
        }
        self.cfg
            .links
            .client(&self.cfg.environment, host, self.cfg.rpc.clone())
            .map_err(|_| UPSTREAM)?
            .connect_exec()
            .await
            .map_err(|e| {
                if e.kind() == io::ErrorKind::PermissionDenied {
                    LOST
                } else {
                    UPSTREAM
                }
            })
    }
}
