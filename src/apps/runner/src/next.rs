//! Runner for typed dispatch. The prototype `Runner` remains a separate entry
//! point until its API, benchmark and mixed-version peers migrate together.
mod capacity;
mod delivery;
mod exec;
mod heartbeat;
mod metrics;
mod recovery;
mod rpc;
mod runtime;
mod scheduler;
mod sessions;
mod store;
#[cfg(test)]
mod tests;
pub mod trace;

pub use cp_contracts::dispatch as protocol;
use futures::future::BoxFuture;
pub use heartbeat::{
    Access, Activity, HeartbeatSink, HostInfo, HostSample, LinuxSampler, Load, RedisHeartbeat,
    SampleSource,
};
use protocol::*;
use protocol::{AdmissionRejectReason as Reject, OperationKind as Kind};
use rpc::Receipt;
pub use rpc::{ControlPlane, Session};
pub use runtime::{
    Evidence, Instance, InstanceRuntime, Launch, LocalRuntime, Observation, RuntimeError,
};
use std::{
    collections::HashMap,
    sync::{Mutex, Weak},
};
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use store::Stats;
use store::{Finish, Work};
use tokio::sync::{Notify, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy)]
pub struct BacklogLimit {
    pub items: u64,
    pub bytes: u64,
    pub age: Duration,
}

#[derive(Clone)]
pub struct Settings {
    pub journal: PathBuf,
    pub registration: RegisterRunnerRequest,
    pub environment: String,
    pub results: BacklogLimit,
    pub events: BacklogLimit,
    pub queue: usize,
    pub admission: usize,
    pub starts: usize,
    pub processing: usize,
    pub waiters: usize,
    pub wait_max: Duration,
    pub runtime_timeout: Duration,
    pub resend: Duration,
    pub report_interval: Duration,
    pub heartbeat_interval: Duration,
    pub drain_wait: Duration,
    pub rpc: cp_rpc::Config,
    pub host: HostInfo,
}

impl Settings {
    /// Storage budgets must be supplied by the caller, independently of VM limits.
    pub fn new(
        journal: PathBuf,
        registration: RegisterRunnerRequest,
        environment: String,
        results: BacklogLimit,
        events: BacklogLimit,
        queue: usize,
    ) -> Self {
        Self {
            journal,
            registration,
            environment,
            results,
            events,
            queue,
            admission: 128,
            starts: 8,
            processing: 32,
            waiters: 1024,
            wait_max: Duration::from_secs(120),
            runtime_timeout: Duration::from_secs(120),
            resend: Duration::from_secs(5),
            report_interval: Duration::from_secs(1),
            heartbeat_interval: Duration::from_secs(15),
            drain_wait: Duration::from_secs(60),
            rpc: Default::default(),
            host: Default::default(),
        }
    }
}

pub struct Runner(Arc<State>);
impl Clone for Runner {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct State {
    metrics: Option<Arc<metrics::Metrics>>,
    cfg: Settings,
    db: store::Store,
    runtime: Arc<dyn InstanceRuntime>,
    api: Arc<dyn ControlPlane>,
    heartbeat: Arc<dyn HeartbeatSink>,
    sample: Arc<dyn SampleSource>,
    measurements: heartbeat::Measurements,
    activity: Activity,
    session_budget: sessions::Budget,
    executions: Semaphore,
    output: Semaphore,
    scheduler: scheduler::Scheduler,
    capacity: capacity::Capacity,
    ready: AtomicBool,
    recovering: AtomicBool,
    draining: AtomicBool,
    healthy: AtomicBool,
    beat: Notify,
    changed: Notify,
    stop: CancellationToken,
    tasks: TaskTracker,
    workers: TaskTracker,
    routes: Mutex<HashMap<Key, Weak<delivery::Inbox>>>,
    region: String,
    abort: CancellationToken,
}

impl Runner {
    pub fn session(&self) -> Session {
        Session::new(self.clone())
    }
    pub fn process_id(&self) -> &str {
        &self.0.cfg.registration.runner_process_id
    }
    pub fn activity(&self) -> &Activity {
        &self.0.activity
    }
    pub fn progress(&self) -> store::Stats {
        self.0.db.stats()
    }
}

type Key = (String, String);
fn key(item: &OperationSubmission) -> Key {
    (item.org_id.clone(), item.operation_id.clone())
}
fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
