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
use cp_contracts::dispatch::{
    Command, CommandOutput, ExecResponse, ExecStage, SessionAction, SessionRequest,
};
use cp_rpc::ExecLink;
use std::{collections::HashMap, sync::Mutex};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout_at},
};

mod failure;
pub(crate) use failure::{Failure, Origin};

const BUSY: ApiError = ApiError::new(429, "resource_exhausted");
const UPSTREAM: ApiError = ApiError::new(503, "upstream_unavailable");
const LOST: ApiError = ApiError::new(502, "upstream_unavailable");
const GATEWAY_TIMEOUT: ApiError = ApiError::new(504, "timeout");
const UNSUPPORTED: ApiError = ApiError::new(501, "unsupported");

type Route = (String, String, SocketAddr, u64, u64);
type Idle = HashMap<Route, Vec<(Instant, Connection)>>;

// Reserve before dialing and keep the permit through checkout and idle time.
// A cancelled call drops its socket before the permit becomes available again.
pub(crate) struct Connection {
    link: ExecLink,
    permit: OwnedSemaphorePermit,
}

impl Connection {
    pub async fn relay(self, client: impl cp_rpc::tls::Stream) {
        self.link.relay(client).await;
    }
}

pub(super) struct Connections {
    idle: Arc<Mutex<Idle>>,
    bytes: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    sockets: Arc<Semaphore>,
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
                    links.retain(|(at, conn)| at.elapsed() < lifetime && conn.link.valid());
                    !links.is_empty()
                });
            }
        });
        Self {
            idle,
            bytes: Arc::new(Semaphore::new(512 << 20)),
            slots: Arc::new(Semaphore::new((cfg.rpc.connections / 4).clamp(1, 256))),
            sockets: Arc::new(Semaphore::new(cfg.rpc.connections)),
        }
    }

    async fn checkout(&self, cfg: &Settings, host: &Host) -> Result<(Route, Connection), Failure> {
        let route = (
            host.id.clone(),
            host.process.clone(),
            host.addr,
            host.position.stream_epoch,
            host.position.ledger_epoch,
        );
        let permit = {
            let mut pool = self.idle.lock().unwrap();
            if let Some(links) = pool.get_mut(&route) {
                while let Some((at, conn)) = links.pop() {
                    if at.elapsed() < cfg.rpc.idle && conn.link.valid() {
                        return Ok((route, conn));
                    }
                }
                pool.remove(&route);
            }
            match self.sockets.clone().try_acquire_owned() {
                Ok(permit) => permit,
                // Idle sockets for other Runners must not block a new route.
                Err(_) => {
                    let (key, links) = pool.iter_mut().find(|(_, v)| !v.is_empty()).ok_or(BUSY)?;
                    let (_, old) = links.pop().unwrap();
                    if links.is_empty() {
                        let key = key.clone();
                        pool.remove(&key);
                    }
                    drop(pool);
                    drop(old.link);
                    old.permit
                }
            }
        };
        let link = cfg
            .links
            .client(&cfg.environment, host, cfg.rpc.clone())
            .map_err(|_| UPSTREAM)?
            .connect_exec()
            .await
            .map_err(|e| Failure::transport(e.kind()))?;
        Ok((route, Connection { link, permit }))
    }

    fn recycle(&self, route: Route, conn: Connection) {
        let mut pool = self.idle.lock().unwrap();
        let links = pool.entry(route).or_default();
        if links.len() < 4 {
            links.push((Instant::now(), conn));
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
    pub traceparent: String,
    pub start: Instant,
}

pub(crate) enum Payload {
    Output(CommandOutput),
    Json { status: u16, body: Bytes },
}
pub(crate) struct Response {
    pub payload: Payload,
    pub deadline: Instant,
    pub permits: [OwnedSemaphorePermit; 2],
}

fn text(field: &str, value: Value) -> Result<String, Failure> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s),
        _ => Err(Failure::field(field, &value, "string")),
    }
}

fn parse(body: Value) -> Result<Command, Failure> {
    let invalid = |message: &'static str| Failure::runner(INVALID, message);
    let Value::Object(fields) = body else {
        return Err(invalid("invalid request: expected an object"));
    };
    let sync = match fields.get("sync") {
        Some(Value::Bool(true)) => true,
        Some(Value::Bool(false) | Value::Null) | None => false,
        Some(other) => return Err(Failure::field("sync", other, "bool")),
    };
    // Decode all fields before applying command validation. Preserve the Go
    // wire defaults for null elements, empty users and empty directories.
    let mut command = Command::default();
    let (mut seconds, mut bytes) = (if sync { 30. } else { 0. }, 1_048_576.);
    let (mut tty, mut stdin) = (false, false);
    for (key, value) in fields {
        let field = key.as_str();
        match (field, value) {
            (_, Value::Null) => {}
            ("command", v) => command.program = text(field, v)?,
            ("user", v) => command.user = Some(text(field, v)?).filter(|s| !s.is_empty()),
            ("working_dir", v) => {
                command.working_dir = Some(text(field, v)?).filter(|s| !s.is_empty())
            }
            ("args", Value::Array(items)) => {
                command.args = items
                    .into_iter()
                    .map(|v| text(field, v))
                    .collect::<Result<_, _>>()?;
            }
            ("args", v) => return Err(Failure::field(field, &v, "[]string")),
            ("env", Value::Object(entries)) => {
                for (name, value) in entries {
                    let value = text(field, value)?;
                    // The original JSON is fingerprinted before dispatch.
                    if name != "BOXLITE_EXECUTOR" {
                        command.env.insert(name, value);
                    }
                }
            }
            ("env", v) => return Err(Failure::field(field, &v, "map[string]string")),
            ("tty", v) => {
                tty = v
                    .as_bool()
                    .ok_or_else(|| Failure::field(field, &v, "bool"))?
            }
            ("stdin", Value::String(_)) => stdin = true,
            ("stdin", v) => return Err(Failure::field(field, &v, "string")),
            ("timeout_seconds", v) => {
                seconds = v
                    .as_f64()
                    .ok_or_else(|| Failure::field(field, &v, "float64"))?;
            }
            ("max_output_bytes", v) => {
                bytes = v
                    .as_f64()
                    .filter(|n| {
                        n.fract() == 0. && (i64::MIN as f64..-(i64::MIN as f64)).contains(n)
                    })
                    .ok_or_else(|| Failure::field(field, &v, "int"))?;
            }
            _ => {}
        }
    }
    if command.program.is_empty() {
        return Err(invalid("command must not be empty"));
    }
    if sync && tty {
        return Err(invalid("exec_sync does not support tty"));
    }
    if sync && stdin {
        return Err(invalid("stdin is not supported for synchronous exec"));
    }
    if sync && !(0.1..=300.).contains(&seconds) {
        return Err(invalid("timeout_seconds must be between 0.1 and 300.0"));
    }
    if sync && !(1024.0..=10_485_760.0).contains(&bytes) {
        return Err(invalid(
            "max_output_bytes must be between 1024 and 10485760",
        ));
    }
    command.timeout_us = (seconds * 1e6).round() as u64;
    command.streaming = !sync;
    command.tty = tty;
    command.max_output_bytes = if sync { bytes as u32 } else { 0 };
    if command.valid() {
        return Ok(command);
    }
    Err(invalid(if command.program.contains('\0') {
        "boxlite: command must be nonempty and NUL-free (code=5)"
    } else if command.args.iter().any(|s| s.contains('\0')) {
        "boxlite: args must not contain NUL bytes (code=5)"
    } else if command
        .env
        .iter()
        .any(|(k, v)| k.contains('\0') || v.contains('\0'))
    {
        "boxlite: env keys and values must not contain NUL bytes (code=5)"
    } else if command.working_dir.is_some_and(|s| s.contains('\0')) {
        "boxlite: working_dir must not contain NUL bytes (code=5)"
    } else if command.user.is_some_and(|s| s.contains('\0')) {
        "boxlite: user must not contain NUL bytes (code=5)"
    } else if command.env.keys().any(|k| k.is_empty() || k.contains('=')) {
        // Preserve the guest spawn failure and its keyed retry class, even
        // when the API catches the invalid name before dispatch.
        return Err(Failure::from_runner("internal", None));
    } else {
        "invalid request: command too large"
    }))
}

enum Lookup {
    Get,
    Observe,
    Exec,
    // Idempotency and automatic wake both require a new primary snapshot.
    Recheck,
}

pub(crate) enum SessionReply {
    Attach(String, Box<Connection>),
    Data(Value),
    Empty,
}

impl Boxes {
    pub(crate) async fn session(
        &self,
        req: Request,
        session: SessionRequest,
        audit: &mut RequestAudit,
    ) -> Result<SessionReply, Failure> {
        let by = req.start + Duration::from_secs(5);
        let action = session.action.ok_or(INVALID)?;
        let key = req.key?;
        let lookup = match (&action, key.is_some()) {
            (SessionAction::List(()) | SessionAction::Status(()), false) => Lookup::Observe,
            (
                SessionAction::List(()) | SessionAction::Status(()) | SessionAction::Attach(_),
                true,
            ) => return Err(INVALID.into()),
            (_, true) => Lookup::Recheck,
            _ => Lookup::Exec,
        };
        let auth = self.access(&req.token, req.org, &req.name, lookup).await?;
        audit.org_id = Some(auth.who.org_id.clone());
        let claim = if let Some(key) = key {
            let (method, op) = match action {
                SessionAction::Kill(()) => ("DELETE", "killExecution"),
                SessionAction::Resize(_) => ("POST", "resizeExecution"),
                SessionAction::Signal(_) => ("POST", "signalExecution"),
                _ => return Err(INVALID.into()),
            };
            let digest =
                audit
                    .operation_id
                    .insert(replay::operation_id(&auth.who, op, Some(&key))?);
            let hash = replay::request_hash(
                method,
                Some(&req.name),
                Some(&session.execution_id),
                "",
                &req.body,
            )?;
            let bound = auth
                .target
                .as_ref()
                .map(|t| t.binding.box_id.clone())
                .unwrap_or_default();
            self.core.balance(&auth.who.org_id, by).await?;
            match Claim::acquire(self.core.runners.cache.clone(), digest, hash, bound).await? {
                Decision::Replay {
                    status: 204,
                    box_id,
                    ..
                } => {
                    audit.box_id = Some(box_id);
                    audit.execution.get_or_insert_default().stage = "replay";
                    return Ok(SessionReply::Empty);
                }
                Decision::Replay { .. } => {
                    return Err(ApiError::new(503, "idempotency_outcome_unknown").into());
                }
                Decision::Submit(claim) => Some(claim),
            }
        } else {
            None
        };
        let call = self
            .core
            .dispatch_session(auth.target, session, req.traceparent, audit, by);
        let Some(claim) = claim else {
            return call.await;
        };
        let result = tokio::select! {
            result = call => result,
            _ = claim.heartbeat() => unreachable!(),
        };
        match &result {
            Ok(SessionReply::Empty) => claim.success(204, &[]).await,
            Err(error) if error.status >= 500 => claim.update("platform", "").await,
            _ => claim.update("unknown", "").await,
        }
        result
    }
}

impl Core {
    async fn dispatch_session(
        &self,
        target: ResultOf<Target>,
        session: SessionRequest,
        traceparent: String,
        audit: &mut RequestAudit,
        by: Instant,
    ) -> Result<SessionReply, Failure> {
        let action = session.action.ok_or(INVALID)?;
        let mut target = target?;
        audit.box_id = Some(target.binding.box_id.clone());
        if let Some(error) = target.failure {
            return Err(Failure::readiness(error));
        }
        if matches!(action, SessionAction::List(())) && !target.pending && target.state == "STOPPED"
        {
            return Ok(SessionReply::Data(serde_json::json!({"executions":[]})));
        }
        let id = session.execution_id.clone();
        target.binding.traceparent = traceparent;
        target.binding.session = Some(session);
        let stage = &mut audit.execution.get_or_insert_default().stage;
        let (reply, link) = self
            .exchange(target, audit.id.to_string(), by, by, stage)
            .await?;
        if !reply.error.is_empty() {
            return Err(Failure::from_runner(&reply.error, None));
        }
        if !id.is_empty() && reply.execution_id != id {
            return Err(LOST.into());
        }
        if matches!(action, SessionAction::Attach(_)) {
            if reply.stage() != ExecStage::Attached || reply.execution_id.is_empty() {
                return Err(LOST.into());
            }
            return Ok(SessionReply::Attach(
                reply.execution_id,
                Box::new(link.ok_or(LOST)?),
            ));
        }
        if reply.stage() != ExecStage::Session {
            return Err(LOST.into());
        }
        Ok(match action {
            SessionAction::List(()) => {
                SessionReply::Data(serde_json::json!({"executions":reply.sessions}))
            }
            SessionAction::Status(()) => SessionReply::Data(match reply.exit_code {
                Some(code) => {
                    serde_json::json!({"execution_id":id,"status":"completed","exit_code":code})
                }
                None => serde_json::json!({"execution_id":id,"status":"running"}),
            }),
            _ => SessionReply::Empty,
        })
    }
}

impl Boxes {
    async fn access(
        &self,
        token: &str,
        org: Option<Uuid>,
        name: &str,
        lookup: Lookup,
    ) -> ResultOf<Authorization> {
        let write = !matches!(lookup, Lookup::Get | Lookup::Observe);
        let credential = self.core.access.box_credential(token, write).await?;
        if !matches!(lookup, Lookup::Recheck)
            && let BoxCredential::ApiKeyDigest(digest) = credential
        {
            return self
                .core
                .lifecycle
                .cached_access(
                    &self.core.runners,
                    digest,
                    org,
                    name,
                    write,
                    !matches!(lookup, Lookup::Get),
                )
                .await;
        }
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
        traceparent: String,
    ) -> Result<Target, Failure> {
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
                    traceparent,
                    force: false,
                },
            )
            .await
            .map_err(|e| Failure::wake(e, &before.box_id))?;
        // A name or credential can change while Start waits on a Runner.
        let refreshed = self.access(token, Some(org), name, Lookup::Recheck).await?;
        let current = refreshed.target?;
        let after = &current.binding;
        if refreshed.who.caller_id != caller
            || before.org_id != after.org_id
            || before.box_id != after.box_id
            || before.owner_version != after.owner_version
            || before.runner_id != after.runner_id
            || before.instance_id != after.instance_id
            || before.run_epoch.checked_add(1) != Some(after.run_epoch)
            || before.box_op_seq.checked_add(1) != Some(after.box_op_seq)
        {
            return Err(STATE.into());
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
        let auth = self.access(token, org, name, Lookup::Get).await?;
        audit.org_id = Some(auth.who.org_id);
        let target = auth.target?;
        audit.box_id = Some(target.binding.box_id);
        target.body.filter(|_| !target.pending).ok_or(NOT_FOUND)
    }

    pub(crate) async fn execute(
        &self,
        req: Request,
        audit: &mut RequestAudit,
    ) -> Result<Response, Failure> {
        let start = req.start;
        let send_by = start + Duration::from_secs(5);
        let core = self.core.clone();
        let slot = core
            .exec
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| BUSY)?;
        let lookup = if matches!(req.key, Ok(None)) {
            Lookup::Exec
        } else {
            Lookup::Recheck
        };
        let auth = timeout_at(send_by, self.access(&req.token, req.org, &req.name, lookup))
            .await
            .map_err(|_| ApiError::new(503, "database_error"))??;
        audit.org_id = Some(auth.who.org_id.clone());
        let target = auth.target.as_ref().map(|t| t.binding.box_id.clone());
        audit.box_id = target.as_ref().ok().cloned();
        core.balance(&auth.who.org_id, send_by).await?;
        let replay = if let Some(key) = req
            .key
            .map_err(|err| Failure::api(err, "Idempotency-Key must be a single UUID"))?
        {
            let digest = audit.operation_id.insert(replay::operation_id(
                &auth.who,
                "startExecution",
                Some(&key),
            )?);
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
        let sync = req.body.get("sync") == Some(&Value::Bool(true));
        let command = parse(req.body);
        let budget = command
            .as_ref()
            .ok()
            .filter(|c| !c.streaming)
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
                Claim::acquire(core.runners.cache.clone(), digest, hash, bound),
            )
            .await
            .map_err(|_| ApiError::new(503, "idempotency_storage_unavailable"))??;
            match result {
                Decision::Replay {
                    body,
                    status,
                    bytes,
                    box_id,
                } => {
                    if status != if sync { 200 } else { 201 } {
                        return Err(ApiError::new(503, "idempotency_outcome_unknown").into());
                    }
                    audit.box_id = Some(box_id);
                    core.balance(&auth.who.org_id, send_by).await?;
                    let details = audit.execution.get_or_insert_default();
                    details.stage = "replay";
                    details.bytes = bytes;
                    return Ok(Response {
                        payload: Payload::Json { status, body },
                        deadline,
                        permits,
                    });
                }
                Decision::Submit(claim) => Some(claim),
            }
        } else {
            None
        };
        let id = audit.id.to_string();
        let backend = self.clone();
        let keyed = claim.is_some();
        let task = async move |stage: &mut &'static str| {
            let mut retryable = false;
            let result = {
                let run = async {
                    let mut target = auth.target.map_err(|error| match error.status {
                        404 => Failure::api(error, format!("Box {} not found", req.name)),
                        _ => error.into(),
                    })?;
                    if let Some(failure) = target.failure {
                        return Err(Failure::readiness(failure));
                    }
                    // A committed allocation for this run proves Create obtained
                    // its grant. An exec never consumes a second Box grant.
                    if !target.admitted {
                        retryable = true;
                        return Err(Failure::api(
                            STATE,
                            format!("Box {} has not completed commercial admission", req.name),
                        ));
                    }
                    if let Err(error) = core.balance(&auth.who.org_id, send_by).await {
                        retryable = true;
                        return Err(error.into());
                    }
                    let command = command?;
                    if target.pending {
                        return Err(Failure::pending(&target.binding.box_id));
                    }
                    if target.state == "STOPPED" {
                        if !target.resume {
                            retryable = true;
                            return Err(Failure::api(
                                STATE,
                                format!(
                                    "Box {} is not running and auto-resume is disabled; start it first",
                                    req.name
                                ),
                            ));
                        }
                        target = backend
                            .resume_target(
                                auth.who,
                                target,
                                &req.token,
                                &req.name,
                                &id,
                                req.traceparent.clone(),
                            )
                            .await?;
                    }
                    target.binding.traceparent = req.traceparent;
                    core.dispatch_exec(
                        target,
                        command,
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
                        _ = core.stop.cancelled() => return Err(UPSTREAM.into()),
                    }
                } else {
                    run.await
                }
            };
            if let Some(claim) = &claim {
                match &result {
                    Ok(Payload::Output(output)) => claim.complete(output).await,
                    Ok(Payload::Json { status, body }) => claim.success(*status, body).await,
                    Err(_) if retryable => claim.update("retryable", "").await,
                    Err(e) if e.status >= 500 => claim.update("platform", "").await,
                    Err(_) => claim.update("unknown", "").await,
                }
            }
            Ok(Response {
                payload: result?,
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
                .unwrap_or_else(|_| Err(Failure::transport(io::ErrorKind::TimedOut)));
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
        let details = audit.execution.get_or_insert_default();
        details.stage = stage;
        details.bytes = bytes;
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
        mut target: Target,
        command: Command,
        id: String,
        send_by: Instant,
        until: Instant,
        stage: &mut &'static str,
    ) -> Result<Payload, Failure> {
        let streaming = command.streaming;
        let limit = command.max_output_bytes as usize;
        let user = command.user.clone();
        target.binding.command = Some(command);
        let (reply, _) = self.exchange(target, id, send_by, until, stage).await?;
        if streaming
            && reply.stage() == ExecStage::Started
            && reply.error.is_empty()
            && !reply.execution_id.is_empty()
            && reply.output.is_none()
        {
            let body = serde_json::to_vec(&serde_json::json!({"execution_id":reply.execution_id}))
                .map_err(|_| LOST)?;
            return Ok(Payload::Json {
                status: 201,
                body: body.into(),
            });
        }
        if !streaming
            && reply.stage() == ExecStage::Exited
            && reply.error.is_empty()
            && !reply.execution_id.is_empty()
        {
            return reply
                .output
                .filter(|out| out.fits(limit))
                .map(Payload::Output)
                .ok_or_else(|| Failure::runner(LOST, "Bad Gateway"));
        }
        Err(Failure::from_runner(&reply.error, user.as_deref()))
    }

    async fn exchange(
        &self,
        target: Target,
        id: String,
        send_by: Instant,
        until: Instant,
        stage: &mut &'static str,
    ) -> Result<(ExecResponse, Option<Connection>), Failure> {
        let mut request = target.binding;
        if !target.admitted {
            return Err(STATE.into());
        }
        if target.pending {
            return Err(Failure::pending(&request.box_id));
        }
        if target.state != "STARTED"
            || request.instance_id.is_empty()
            || request.run_epoch == 0
            || request.owner_version == 0
            || request.box_op_seq == 0
        {
            return Err(STATE.into());
        }
        let accept_until = now()
            + send_by
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
        let lease = match target
            .lease
            .filter(|l| l.covers(&request.runner_id, accept_until))
        {
            Some(lease) => lease,
            None => timeout_at(
                send_by,
                self.lifecycle.exec_lease(&self.runners, &request.runner_id),
            )
            .await
            .map_err(|_| UPSTREAM)?
            .map_err(|_| UPSTREAM)?,
        };
        if !lease.covers(&request.runner_id, accept_until) {
            return Err(UPSTREAM.into());
        }
        let host = lease.host;
        if host.position.ledger_epoch != self.cfg.ledger_epoch {
            return Err(UPSTREAM.into());
        }
        request.runner_process_id = host.process.clone();
        request.request_id = id.clone();
        request.accept_until_ms = accept_until;
        let epoch = request.run_epoch;
        let (route, mut conn) = timeout_at(send_by, self.exec.checkout(&self.cfg, &host))
            .await
            .map_err(|_| Failure::transport(io::ErrorKind::TimedOut))??;
        self.balance(&request.org_id, send_by).await?;
        *stage = "dispatch";
        let reply = conn
            .link
            .execute(request, send_by, until)
            .await
            .map_err(|e| Failure::transport(e.kind()))?;
        if reply.request_id != id
            || reply.runner_process_id != host.process
            || reply.run_epoch != epoch
        {
            return Err(Failure::runner(LOST, "Bad Gateway"));
        }
        let upgraded = if conn.link.valid() {
            self.exec.recycle(route, conn);
            None
        } else {
            Some(conn)
        };
        *stage = match reply.stage() {
            ExecStage::Rejected => "rejected",
            ExecStage::Unknown => "unknown",
            ExecStage::TimedOut => "timed_out",
            ExecStage::Exited => "exited",
            ExecStage::Attached => "attached",
            ExecStage::Started => "started",
            ExecStage::Session => "session",
        };
        Ok((reply, upgraded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    fn host(addr: SocketAddr) -> Host {
        Host {
            id: "runner".into(),
            process: "original".into(),
            addr,
            position: Default::default(),
            control: Default::default(),
        }
    }

    #[tokio::test]
    async fn exec_pool_replaces_only_idle_connections_at_the_rpc_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut runner = host(listener.local_addr().unwrap());
        let mut cfg = Settings::default();
        cfg.rpc.connections = 2;
        let stop = CancellationToken::new();
        let pool = Connections::new(&cfg, &TaskTracker::new(), stop.clone());

        let (route, first) = pool.checkout(&cfg, &runner).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let (_, busy) = pool.checkout(&cfg, &runner).await.unwrap();
        pool.recycle(route, first);
        assert_eq!(pool.sockets.available_permits(), 0);

        // A replacement process at the same address cannot use the old socket.
        runner.process = "replacement".into();
        let (_, replacement) = pool.checkout(&cfg, &runner).await.unwrap();
        let eof = tokio::time::timeout(Duration::from_secs(1), peer.read_u8()).await;
        assert_eq!(
            eof.unwrap().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let full = pool.checkout(&cfg, &runner).await.err().unwrap();
        assert_eq!((full.status, full.code), (429, "resource_exhausted"));
        drop(busy);
        drop(replacement);
        assert_eq!(pool.sockets.available_permits(), 2);
        stop.cancel();
    }

    #[tokio::test]
    async fn exec_pool_returns_capacity_on_failed_connect_and_excess_idle_links() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runner = host(listener.local_addr().unwrap());
        let cfg = Settings::default();
        let stop = CancellationToken::new();
        let pool = Connections::new(&cfg, &TaskTracker::new(), stop.clone());
        let mut connections = Vec::new();
        for _ in 0..5 {
            connections.push(pool.checkout(&cfg, &runner).await.unwrap());
        }
        assert_eq!(pool.sockets.available_permits(), cfg.rpc.connections - 5);
        for (route, conn) in connections {
            pool.recycle(route, conn);
        }
        assert_eq!(pool.sockets.available_permits(), cfg.rpc.connections - 4);

        let unavailable = host("127.0.0.1:0".parse().unwrap());
        let failed = pool.checkout(&cfg, &unavailable).await.err().unwrap();
        assert_eq!(failed.status, 502);
        assert_eq!(pool.sockets.available_permits(), cfg.rpc.connections - 4);
        stop.cancel();
    }

    #[test]
    fn sync_exec_inherits_the_box_directory_and_user_for_empty_strings() {
        let default = parse(json!({"sync":true,"command":"pwd"})).unwrap();
        let empty = parse(json!({"sync":true,"command":"pwd","working_dir":"","user":""})).unwrap();
        assert_eq!(empty, default);
        let explicit =
            parse(json!({"sync":true,"command":"pwd","working_dir":"/tmp","user":"42"})).unwrap();
        assert_eq!(explicit.working_dir.as_deref(), Some("/tmp"));
        assert_eq!(explicit.user.as_deref(), Some("42"));
    }

    #[test]
    fn sync_exec_preserves_nullable_fields_and_validates_the_remaining_input() {
        let default = parse(json!({"sync":true,"command":"pwd"})).unwrap();
        let nulls = json!({"sync":true,"command":"pwd","working_dir":null,"user":null,
            "args":null,"env":null,"tty":null,"stdin":null,"timeout_seconds":null,"max_output_bytes":null});
        assert_eq!(parse(nulls).unwrap(), default);
        let command = parse(json!({"sync":true,"command":"pwd","args":[null,"arg"],
            "env":{"EMPTY":null,"BOXLITE_EXECUTOR":"guest"},"max_output_bytes":1024.0}))
        .unwrap();
        assert_eq!(command.args, ["", "arg"]);
        assert_eq!(command.env, [("EMPTY".into(), String::new())].into());
        assert_eq!(command.max_output_bytes, 1024);
        for bad in [
            json!({"command":null}),
            json!({"tty":true}),
            json!({"stdin":""}),
            json!({"args":[false]}),
            json!({"env":{"key":42}}),
            json!({"max_output_bytes":1024.1}),
            json!({"timeout_seconds":0.09}),
            json!({"sync":"true"}),
        ] {
            let mut body = json!({"sync":true,"command":"pwd"});
            body.as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            assert_eq!(parse(body).unwrap_err().status, 400);
        }
        for body in [
            json!({"command":"pwd"}),
            json!({"sync":null,"command":"pwd"}),
            json!({"sync":false,"command":"pwd"}),
        ] {
            let cmd = parse(body).unwrap();
            assert!(cmd.streaming);
            assert_eq!((cmd.timeout_us, cmd.max_output_bytes), (0, 0));
        }
    }
}
