use super::spec::Spec;
use crate::{
    Action, ApiError, Backend, CONFLICT, Create, Exec, INVALID, Identity, Lifecycle, NOT_FOUND,
    ResultOf, UNAVAILABLE, UNKNOWN, now,
    runner::RunnerClient,
    scheduler::Scheduler,
    store::{
        Cache,
        capacity::CapacityStore,
        lifecycle::{LifecycleStore, Owner},
        operation::{Operation, OperationStore, Phase},
        runner::RunnerStore,
    },
    worker::reconcile::Reconciler,
};
use cp_contracts::dispatch::{
    ControlPlaneRequest, ControlPlaneResponse, RegisterRunnerRequest, ReportImageDigestResponse,
    control_plane_request::Msg as Request, control_plane_response::Msg as Reply,
};
use cp_contracts::scheduling::queue_deadline;
use cp_database::Database;
use cp_valkey::Valkey;
use serde_json::Value;
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};
use uuid::Uuid;

/// The embedding API supplies its credential verifier and provisioning inventory.
/// Trust must bind the proof to this runner ID, address, capabilities, physical
/// limits and disk. A caller-provided address alone never grants access.
pub trait Access: Send + Sync + 'static {
    fn authenticate(&self, bearer: &str) -> ResultOf<Identity>;
    fn authorize(&self, who: &Identity, action: Action) -> ResultOf<()>;
    fn trust_runner(&self, registration: &RegisterRunnerRequest) -> bool;
}

/// Commitment multipliers for the default Runner tag, in basis points (10,000 = 1×).
#[derive(Clone, Copy)]
pub struct Overcommit {
    pub cpu_bps: u32,
    pub memory_bps: u32,
}

impl Default for Overcommit {
    fn default() -> Self {
        Self {
            cpu_bps: 10_000,
            memory_bps: 10_000,
        }
    }
}

#[derive(Clone)]
pub struct Settings {
    pub environment: String,
    pub region: String,
    pub overcommit: Overcommit,
    pub minimum_score: u8,
    pub ledger_epoch: u64,
    pub required_capabilities: Vec<String>,
    pub operation_timeout: Duration,
    pub execution_reserve: Duration,
    pub rpc: cp_rpc::Config,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            environment: "local".into(),
            region: "local".into(),
            overcommit: Overcommit::default(),
            minimum_score: 1,
            ledger_epoch: 1,
            required_capabilities: Vec::new(),
            operation_timeout: Duration::from_secs(25),
            execution_reserve: Duration::from_secs(5),
            rpc: cp_rpc::Config::default(),
        }
    }
}

#[derive(Clone)]
pub struct Boxes {
    core: Arc<Core>,
    _guard: Arc<DropGuard>,
}

pub(crate) struct Core {
    pub cfg: Settings,
    pod: String,
    access: Arc<dyn Access>,
    pub scheduler: Scheduler,
    pub ops: OperationStore,
    pub runners: RunnerStore,
    pub capacity: CapacityStore,
    pub lifecycle: LifecycleStore,
    pub client: RunnerClient,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl Boxes {
    pub fn new(
        cfg: Settings,
        db: Database,
        valkey: Arc<Valkey>,
        access: Arc<dyn Access>,
    ) -> ResultOf<Self> {
        if cfg.minimum_score > 100
            || cfg.operation_timeout <= cfg.execution_reserve
            || !(1..=cp_contracts::types::MAX_LUA).contains(&cfg.ledger_epoch)
            || cfg.required_capabilities.iter().any(String::is_empty)
            || cfg.operation_timeout.as_secs() > 86400
            || cfg.execution_reserve.as_millis() == 0
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&cfg.rpc.pending_items)
        {
            return Err(INVALID);
        }
        let cache = Cache::new(
            valkey,
            cfg.environment.clone(),
            cfg.region.clone(),
            cfg.ledger_epoch,
        )?;
        let lifecycle = LifecycleStore::new(db, cfg.region.clone(), cfg.rpc.pending_items)?;
        let runners = RunnerStore {
            cache: cache.clone(),
            overcommit: cfg.overcommit,
            minimum_score: cfg.minimum_score,
        };
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        let core = Arc::new(Core {
            scheduler: Scheduler::new(runners.clone(), &tasks, stop.clone()),
            client: RunnerClient::new(cfg.rpc.clone(), &tasks, stop.clone()),
            cfg,
            pod: Uuid::new_v4().to_string(),
            access,
            tasks,
            stop: stop.clone(),
            ops: OperationStore(cache),
            capacity: CapacityStore {
                runners: runners.clone(),
            },
            runners,
            lifecycle,
        });
        Reconciler::start(&core, &core.tasks, stop.clone());
        Ok(Self {
            core,
            _guard: Arc::new(stop.drop_guard()),
        })
    }

    /// Local typed control RPC for registration and independent journal reports.
    pub async fn listen(&self, addr: SocketAddr) -> io::Result<cp_rpc::Server> {
        if !addr.ip().is_loopback() {
            return Err(io::Error::other("control RPC requires loopback"));
        }
        let boxes = self.clone();
        cp_rpc::Server::dispatch(addr, self.core.cfg.rpc.clone(), move || {
            let boxes = boxes.clone();
            move |r: ControlPlaneRequest| {
                let boxes = boxes.clone();
                async move {
                    let msg = boxes
                        .core
                        .control(r)
                        .await
                        .unwrap_or_else(|e| Reply::Error(e.code.into()));
                    Ok(ControlPlaneResponse { msg: Some(msg) })
                }
            }
        })
        .await
    }

    /// Stop HTTP and control RPC listeners before draining the shared backend.
    pub async fn shutdown(&self) {
        self.core.stop.cancel();
        self.core.tasks.close();
        self.core.tasks.wait().await;
        self.core.lifecycle.close().await;
    }
}

impl Core {
    async fn control(&self, r: ControlPlaneRequest) -> ResultOf<Reply> {
        if self.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        match r.msg.ok_or(INVALID)? {
            Request::RegisterRunner(req) => {
                if !self.access.trust_runner(&req) {
                    return Err(ApiError::new(403, "runner_forbidden"));
                }
                Ok(Reply::RegisterRunner(self.runners.register(req).await?))
            }
            Request::ReportCapacityEvents(r) => {
                Ok(Reply::ReportCapacityEvents(self.capacity.report(r).await?))
            }
            Request::ReportImageDigest(r) => {
                let host = self.runners.host(&r.runner_id).await?;
                if host.process != r.runner_process_id
                    || !r
                        .image_digest
                        .strip_prefix("sha256:")
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
                {
                    return Err(INVALID);
                }
                self.lifecycle.digest(&r).await?;
                Ok(Reply::ReportImageDigest(ReportImageDigestResponse {
                    runner_id: r.runner_id,
                    runner_process_id: r.runner_process_id,
                    ok: true,
                    error: String::new(),
                }))
            }
        }
    }

    fn operation(
        &self,
        who: Identity,
        id: String,
        hash: String,
        action: Action,
        box_id: String,
    ) -> ResultOf<Operation> {
        if self.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        self.access.authorize(&who, action)?;
        if box_id.len() != 12 || !box_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(NOT_FOUND);
        }
        let at = now();
        let budget = self.cfg.operation_timeout.as_millis() as u64;
        let reserve = self.cfg.execution_reserve.as_millis() as u64;
        Ok(Operation {
            org: who.org_id,
            id,
            hash,
            action,
            box_id,
            pod: self.pod.clone(),
            rev: 0,
            phase: Phase::Waiting,
            deadline: at + budget,
            queue_deadline: queue_deadline(at, budget, reserve).unwrap_or(at),
            attempt: 0,
            target: None,
            amount: Default::default(),
            creation: String::new(),
            owner: 1,
            version: 1,
            required_caps: if matches!(action, Action::Start | Action::Create) {
                self.cfg.required_capabilities.clone()
            } else {
                Vec::new()
            },
            runner: String::new(),
            instance: String::new(),
            epoch: 0,
            body: Value::Null,
            status: 0,
            result_version: 0,
            keyed: false,
            recovery: None,
        })
    }

    async fn lookup(&self, op: &Operation) -> ResultOf<Option<Value>> {
        if let Some(existing) = self.ops.find(&op.id).await? {
            return existing.replay(&op.org, &op.hash).map(Some);
        }
        if let Some(saved) = self.lifecycle.committed(op).await? {
            return saved.replay().map(Some);
        }
        Ok(None)
    }

    pub(crate) fn pin(op: &mut Operation, owner: Owner) {
        op.runner = owner.runner;
        op.creation = owner.creation;
        op.owner = owner.owner;
        op.version = owner.version + 1;
        op.epoch = owner.epoch;
        op.instance = owner.instance;
        op.body = owner.body;
        op.amount = owner.amount;
    }

    async fn change(&self, mut op: Operation, req: Lifecycle) -> ResultOf<Value> {
        if op.action != Action::Get
            && let Some(value) = self.lookup(&op).await?
        {
            return Ok(value);
        }
        let owner = self.lifecycle.read(&op.org, &op.box_id).await?;
        if op.action == Action::Get {
            return owner
                .filter(|b| b.pending.is_none())
                .map(|b| b.body)
                .ok_or(NOT_FOUND);
        }
        if op.action == Action::Create {
            return Err(INVALID);
        }
        if let Some(owner) = owner {
            if owner.pending.is_some() {
                return Err(CONFLICT);
            }
            if owner.state == "STARTED" && op.action == Action::Delete && !req.force {
                return Err(ApiError::new(409, "box_running"));
            }
            let satisfied = matches!(
                (op.action, owner.state.as_str()),
                (Action::Stop, "STOPPED") | (Action::Start, "STARTED")
            );
            Self::pin(&mut op, owner);
            if satisfied {
                op.status = 200;
                self.ops.save(&mut op, Phase::Done).await?;
                return Ok(op.body);
            }
        } else {
            if !matches!(op.action, Action::Stop | Action::Delete) {
                return Err(NOT_FOUND);
            }
            let create = self
                .ops
                .creating(&op.org, &op.box_id)
                .await?
                .ok_or(NOT_FOUND)?;
            if !matches!(create.phase, Phase::Dispatched | Phase::Uncertain) {
                return Err(NOT_FOUND);
            }
            if op.action == Action::Delete && !req.force {
                return Err(ApiError::new(409, "box_running"));
            }
            op.creation = create.id;
            op.version = 2;
        }
        self.ops.save(&mut op, Phase::Waiting).await?;
        if let Err(error) = self.lifecycle.intend(&op).await {
            if error.status == 409 {
                op.status = 409;
                self.ops.save(&mut op, Phase::Done).await?;
                return op.replay(&op.org, &op.hash);
            }
            return Err(error);
        }
        if op.instance.is_empty() {
            self.ops.save(&mut op, Phase::Following).await?;
            return self.wait_for_followup(&op).await;
        }
        self.execute(&mut op, None, req.traceparent).await
    }

    async fn wait_for_followup(&self, op: &Operation) -> ResultOf<Value> {
        while now() < op.deadline {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let current = self.ops.find(&op.id).await?.ok_or(UNKNOWN)?;
            if matches!(current.phase, Phase::Done | Phase::Confirming) {
                return current.replay(&op.org, &op.hash);
            }
        }
        Err(UNKNOWN)
    }
}

impl Backend for Boxes {
    const SYNC_EXEC: bool = false;

    async fn authenticate(&self, token: String) -> ResultOf<Identity> {
        let who = self.core.access.authenticate(&token)?;
        if Uuid::parse_str(&who.org_id).is_err() || who.caller_id.is_empty() {
            return Err(ApiError::new(401, "unauthorized"));
        }
        Ok(who)
    }

    async fn create(&self, who: Identity, req: Create) -> ResultOf<Value> {
        let prefix = req.operation_id.get(..1).ok_or(INVALID)?;
        let box_id = format!("{}{}", prefix, &Uuid::new_v4().simple().to_string()[..11]);
        let mut op = self.core.operation(
            who,
            req.operation_id,
            req.request_hash,
            Action::Create,
            box_id,
        )?;
        let spec = Spec::parse(req.body, &op.box_id)?;
        op.amount = spec.amount;
        op.body = spec.body;
        op.keyed = req.keyed;
        self.core
            .execute(&mut op, Some(spec.runtime), req.traceparent)
            .await
    }

    async fn lifecycle(&self, who: Identity, id: String, req: Lifecycle) -> ResultOf<Value> {
        let op = self.core.operation(
            who,
            req.operation_id.clone(),
            req.request_hash.clone(),
            req.action,
            id,
        )?;
        self.core.change(op, req).await
    }

    async fn exec(&self, _: Identity, _: String, _: Exec) -> ResultOf<Value> {
        Err(ApiError::new(501, "exec_unavailable"))
    }
}
