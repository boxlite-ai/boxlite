use super::spec::Spec;
use crate::{
    Action, ApiError, Backend, CONFLICT, Create, INVALID, Identity, Lifecycle, NOT_FOUND, ResultOf,
    UNAVAILABLE, UNKNOWN,
    commerce::{Commerce, PerBoxLimits},
    now,
    runner::RunnerClient,
    scheduler::Scheduler,
    store::{
        Cache,
        capacity::CapacityStore,
        lifecycle::{LifecycleStore, Lookup, Owner},
        operation::{Operation, OperationStore, Phase},
        quota::Quota,
        runner::RunnerStore,
        usage::UsageStore,
    },
    worker::{Background, reconcile::Reconciler},
};
use cp_contracts::dispatch::{
    ControlPlaneRequest, ControlPlaneResponse, ControlState, RegisterRunnerRequest,
    ReportImageDigestResponse, control_plane_request::Msg as Request,
    control_plane_response::Msg as Reply,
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

pub(crate) mod exec;
mod links;
mod operations;
mod retirement;
pub use links::RunnerLinks;
pub use operations::{Deletion, DiskCheck, DiskState, RemovalChecks, RunnerAuthority};
pub use retirement::{RetirementChecks, RetirementReceipt};

pub enum BoxCredential {
    ApiKeyDigest(String),
    Verified(Identity),
}

impl BoxCredential {
    pub fn api_key(bearer: &str) -> Self {
        use sha2::{Digest, Sha256};
        Self::ApiKeyDigest(format!("{:x}", Sha256::digest(bearer.as_bytes())))
    }
}

/// Cloud identity and current plan decision established by the API's verifier.
/// The disk reference identifies the attachment. It must not contain credentials.
#[derive(Clone, Debug)]
pub struct VerifiedRunner {
    pub project_id: String,
    pub zone: String,
    pub vm_instance_id: String,
    pub data_disk_ref: String,
    /// Approved executable for this VM, from inventory or its rollout plan.
    pub binary_digest: String,
    pub control: ControlState,
    /// Plan that owns an existing drain, when known from verified inventory.
    pub drain_plan_id: Option<String>,
}

/// The current owner must approve a resume after cancelling its deletion plan.
#[derive(Clone, Debug)]
pub struct DrainChange {
    pub runner_id: String,
    pub runner_process_id: String,
    pub plan_id: String,
    pub control_rev: u64,
    pub draining: bool,
}

impl VerifiedRunner {
    pub fn runner_id(&self, environment: &str) -> String {
        crate::backend::registration::runner_id(
            environment,
            &self.project_id,
            &self.zone,
            &self.vm_instance_id,
        )
    }
}

/// The embedding API supplies its credential verifier and provisioning inventory.
/// Trust must bind the proof to this runner ID, address, capabilities, physical
/// limits and disk. A caller-provided address alone never grants access.
// async-trait emits #[must_use] on the boxed futures it generates.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Access: Send + Sync + 'static {
    async fn authenticate(&self, bearer: &str) -> ResultOf<Identity>;
    async fn box_credential(&self, bearer: &str, write: bool) -> ResultOf<BoxCredential> {
        let who = self.authenticate(bearer).await?;
        self.authorize(&who, if write { Action::Start } else { Action::Get })?;
        Ok(BoxCredential::Verified(who))
    }
    fn authorize(&self, who: &Identity, action: Action) -> ResultOf<()>;
    /// Verified administrator overrides from this organization's record.
    async fn box_limits(&self, org_id: &str) -> ResultOf<PerBoxLimits>;
    /// Verify the VM proof, GCE inventory, approved pool and outstanding plans.
    async fn verify_runner(&self, registration: &RegisterRunnerRequest)
    -> ResultOf<VerifiedRunner>;
    /// Verify the executor independently of Box credentials. Bind the audience,
    /// pool, role, action, target and request bytes to a current, unrevoked lease.
    /// The plan itself cannot establish authority.
    async fn runner_authority(
        &self,
        bearer: &str,
        operation: &str,
        body: &[u8],
    ) -> ResultOf<RunnerAuthority>;
    /// Query this deletion's original attachments and scoped revocation outcome
    /// only after the operation and the original VM's absence have been verified.
    async fn removal_checks(
        &self,
        authority: &RunnerAuthority,
        deletion: &Deletion,
    ) -> ResultOf<RemovalChecks>;
    /// Check the plan, VM and authority to stop or resume. A resume requires a
    /// cancelled plan, no unresolved deletion and no other stop in force.
    fn authorize_drain(&self, change: &DrainChange) -> ResultOf<()>;
    /// Verify the plan's VM and disk and check external dependencies at this
    /// exact process and cut. Return an error for missing or partial inventory.
    fn verify_retirement(
        &self,
        change: &DrainChange,
        info: &cp_contracts::redis::native::RunnerInfo,
        sample: &cp_contracts::redis::native::RunnerSnapshot,
    ) -> ResultOf<RetirementChecks>;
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
    /// Positive delay between capacity confirmation checks.
    pub capacity_poll_interval: Duration,
    /// Time to group pending checks for the same Runner journal.
    pub capacity_coalesce_window: Duration,
    pub rpc: cp_rpc::Config,
    pub links: RunnerLinks,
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
            capacity_poll_interval: Duration::from_millis(25),
            capacity_coalesce_window: Duration::from_millis(1),
            rpc: cp_rpc::Config::default(),
            links: RunnerLinks::Loopback,
        }
    }
}

#[derive(Clone)]
pub struct Boxes {
    core: Arc<Core>,
    _guard: Arc<DropGuard>,
    _background: Arc<Background>,
    #[cfg(test)]
    pub(crate) test_calls: Arc<TestCalls>,
    #[cfg(test)]
    pub(crate) observed: Option<tokio::sync::mpsc::UnboundedSender<Arc<Core>>>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestCalls {
    pub automatic_recovery: tokio::sync::RwLock<()>,
    pub bind: std::sync::atomic::AtomicUsize,
    pub schedule: std::sync::atomic::AtomicUsize,
    pub hold: std::sync::atomic::AtomicUsize,
    pub submit: std::sync::atomic::AtomicUsize,
}

pub(crate) struct Core {
    pub cfg: Settings,
    curated_image_refs: Vec<String>,
    pod: String,
    access: Arc<dyn Access>,
    pub scheduler: Scheduler,
    pub ops: OperationStore,
    pub runners: RunnerStore,
    pub capacity: CapacityStore,
    pub lifecycle: LifecycleStore,

    pub client: RunnerClient,
    exec: exec::Connections,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl Boxes {
    /// Use the Pod UID listed by the Autoscaler for this API replica.
    pub fn new(
        cfg: Settings,
        pod_uid: Uuid,
        db: Database,
        valkey: Arc<Valkey>,
        access: Arc<dyn Access>,
        commerce: Commerce,
    ) -> ResultOf<Self> {
        Self::with_access(cfg, pod_uid, db, valkey, |_| access, commerce)
    }

    // The native verifier and invalidate_api_key must share one local cache.
    pub(crate) fn with_access(
        cfg: Settings,
        pod_uid: Uuid,
        db: Database,
        valkey: Arc<Valkey>,
        verifier: impl FnOnce(Cache) -> Arc<dyn Access>,
        commerce: Commerce,
    ) -> ResultOf<Self> {
        Self::with_workers(
            cfg,
            pod_uid,
            db,
            valkey,
            verifier,
            commerce,
            Background::new().map_err(|_| UNAVAILABLE)?,
        )
    }

    pub(crate) fn with_workers(
        mut cfg: Settings,
        pod_uid: Uuid,
        db: Database,
        valkey: Arc<Valkey>,
        verifier: impl FnOnce(Cache) -> Arc<dyn Access>,
        commerce: Commerce,
        background: Background,
    ) -> ResultOf<Self> {
        if pod_uid.is_nil()
            || cfg.minimum_score > 100
            || cfg.operation_timeout <= cfg.execution_reserve
            || !(1..=cp_contracts::types::MAX_LUA).contains(&cfg.ledger_epoch)
            || cfg.required_capabilities.iter().any(String::is_empty)
            || cfg.operation_timeout.as_secs() > 86400
            || cfg.execution_reserve.as_millis() == 0
            || cfg.capacity_poll_interval.is_zero()
            || tokio::time::Instant::now()
                .checked_add(cfg.capacity_poll_interval)
                .is_none()
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&cfg.rpc.connections)
            || !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&cfg.rpc.pending_items)
        {
            return Err(INVALID);
        }
        cfg.required_capabilities.sort_unstable();
        cfg.required_capabilities.dedup();
        let commerce = commerce
            .with_shared_cache(valkey.clone(), &cfg.environment)
            .map_err(|_| INVALID)?;
        let cache = Cache::new(
            valkey,
            cfg.environment.clone(),
            cfg.region.clone(),
            cfg.ledger_epoch,
        )?;
        let access = verifier(cache.clone());
        let lifecycle = LifecycleStore::new(db.clone(), cache.clone(), cfg.rpc.pending_items)?;
        let (exits, pending_exits) = tokio::sync::mpsc::channel(cfg.rpc.pending_items);
        let runners = RunnerStore {
            private_port: cfg.links.port(),
            exits,
            catalog: crate::store::catalog::Catalog::new(),
            cache: cache.clone(),
            overcommit: cfg.overcommit,
            minimum_score: cfg.minimum_score,
        };
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        let usage = UsageStore(db.clone());
        let negative = crate::worker::commerce::Worker::start(
            usage.clone(),
            commerce.client.clone(),
            &background.handle,
            &tasks,
            stop.clone(),
        );
        let quota = Arc::new(Quota::new(
            cache.clone(),
            db,
            commerce,
            access.clone(),
            negative,
        ));
        let ops = OperationStore::new(cache, quota);
        let capacity = CapacityStore {
            runners: runners.clone(),
            journals: Default::default(),
        };
        let core = Arc::new(Core {
            curated_image_refs: super::curated::from_env(),
            scheduler: Scheduler::new(capacity.clone(), ops.clone(), &tasks, stop.clone()),
            client: RunnerClient::new(&cfg, &tasks, stop.clone(), capacity.journals.clone()),
            exec: exec::Connections::new(&cfg, &tasks, stop.clone()),
            cfg,
            pod: pod_uid.to_string(),
            access,
            tasks,
            stop: stop.clone(),
            ops,
            capacity,
            runners,
            lifecycle,
        });
        Reconciler::start(
            &core,
            &background.handle,
            &core.tasks,
            stop.clone(),
            pending_exits,
        );
        Ok(Self {
            _background: Arc::new(background),
            #[cfg(test)]
            test_calls: core.ops.calls.clone(),
            #[cfg(test)]
            observed: None,
            core,
            _guard: Arc::new(stop.drop_guard()),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_core(&self) -> &Arc<Core> {
        &self.core
    }

    pub fn config_version(&self) -> Option<u64> {
        self.core.runners.catalog.config_version()
    }

    /// Call after committing a key, role, membership or organisation change,
    /// once per affected SHA-256 key digest. Never pass a bearer token.
    pub async fn invalidate_api_key(&self, digest: &str) -> ResultOf<()> {
        crate::store::accounts::Accounts::invalidate(&self.core.runners.cache, digest).await
    }

    /// The returned revision identifies the decision. Only a matching heartbeat
    /// confirms execution. Retry the same change if delivery was interrupted.
    pub async fn set_draining(&self, change: &DrainChange) -> ResultOf<u64> {
        self.apply_drain(change, None).await
    }

    async fn apply_drain(
        &self,
        change: &DrainChange,
        verified: Option<(&crate::store::runner::Snapshot, u64)>,
    ) -> ResultOf<u64> {
        if self.core.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        self.core.access.authorize_drain(change)?;
        let rev = if let Some((row, until_ms)) = verified {
            let check = crate::store::runner::ControlCheck::Request { row, until_ms };
            self.core.runners.control(change, Some(check)).await?
        } else {
            self.core.runners.set_draining(change).await?
        };
        let host = self.core.runners.host(&change.runner_id).await?;
        if host.process != change.runner_process_id
            || host.control.control_version != rev
            || host.control.draining != change.draining
            || host.control.retiring
            || verified.is_some_and(|(_, until)| now() >= until)
        {
            return Err(ApiError::new(409, "runner_control_changed"));
        }
        self.core.client.deliver_control(&host).await?;
        Ok(rev)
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
                let verified = self.access.verify_runner(&req).await?;
                let mut reply = self.runners.register(req, verified).await?;
                reply
                    .curated_image_refs
                    .clone_from(&self.curated_image_refs);
                Ok(Reply::RegisterRunner(reply))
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
            round_id: 1,
            attempt: 0,
            target: None,
            amount: Default::default(),
            creation: String::new(),
            owner: 1,
            box_op_seq: 1,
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
            quota_hold_id: None,
            denial: None,
            recovery: None,
            cleanup_alerted_at: None,
        })
    }

    pub(crate) fn pin(op: &mut Operation, owner: Owner) {
        op.runner = owner.runner;
        op.creation = owner.creation;
        op.owner = owner.owner;
        op.box_op_seq = owner.box_op_seq + 1;
        op.epoch = owner.epoch;
        op.instance = owner.instance;
        op.body = owner.body;
        op.amount = owner.amount;
    }

    async fn change(&self, mut op: Operation, req: Lifecycle) -> ResultOf<Value> {
        if op.action == Action::Get {
            return self
                .lifecycle
                .read(&op.org, &op.box_id)
                .await?
                .filter(|b| b.pending.is_none())
                .map(|b| b.body)
                .ok_or(NOT_FOUND);
        }
        if op.action == Action::Create {
            return Err(INVALID);
        }
        if let Some(existing) = self.ops.find(&op.id).await? {
            return existing.replay(&op.org, &op.hash);
        }
        let owner = match self.lifecycle.lookup(&op).await? {
            Lookup::Replay(value) => return Ok(value),
            Lookup::Current(Some(owner)) if op.action == Action::Start => {
                Some(self.start_owner(&op, owner).await?)
            }
            Lookup::Current(owner) => owner,
        };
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
            if !matches!(
                create.phase,
                Phase::Dispatched | Phase::Uncertain | Phase::RecordingCapacity(_)
            ) {
                return Err(NOT_FOUND);
            }
            if op.action == Action::Delete && !req.force {
                return Err(ApiError::new(409, "box_running"));
            }
            op.creation = create.id;
            op.box_op_seq = 2;
        }
        self.ops.save(&mut op, Phase::Waiting).await?;
        if let Err(error) = self.lifecycle.intend(&op).await {
            if error.code == UNAVAILABLE.code {
                op.reject_unavailable();
            } else if error.status == 409 {
                op.status = 409;
            } else {
                return Err(error);
            }
            self.ops.save(&mut op, Phase::Done).await?;
            return op.replay(&op.org, &op.hash);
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
            if current.cleaning()
                || matches!(
                    current.phase,
                    Phase::Done | Phase::Confirming | Phase::VerifyingState
                )
            {
                return current.replay(&op.org, &op.hash);
            }
        }
        Err(UNKNOWN)
    }
}

impl Backend for Boxes {
    const SYNC_EXEC: bool = true;

    fn native(&self) -> Option<&Boxes> {
        Some(self)
    }

    async fn authenticate(&self, token: String) -> ResultOf<Identity> {
        let mut who = self.core.access.authenticate(&token).await?;
        let unauthorized = ApiError::new(401, "unauthorized");
        let org = Uuid::parse_str(&who.org_id).map_err(|_| unauthorized)?;
        if who.caller_id.is_empty() {
            return Err(unauthorized);
        }
        // Operation IDs, grants and balance decisions must use the same UUID.
        who.org_id = org.to_string();
        #[cfg(test)]
        if let Some(tx) = &self.observed {
            tx.send(self.core.clone()).unwrap();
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
}
