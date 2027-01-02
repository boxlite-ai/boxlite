use super::*;
use prost::Message;
use protocol::{
    operation_submission::Payload, runner_request::Msg as Q, runner_response::Msg as A,
};
use std::sync::atomic::AtomicUsize;
use tempfile::TempDir;
use tokio::time::timeout;

mod api;
mod confirm_batch;
mod contract;
mod delivery_limits;
mod journal_batch;
mod journal_load;
mod prewarm;
mod recovery;
mod tracing_export;

const REGISTERED_LEDGER: u64 = 8;

#[derive(Default)]
struct Peer {
    guest: Option<journal_load::Guest>,
    next_id: Mutex<Option<String>>,
    instances: Mutex<HashMap<String, Arc<Vm>>>,
    reports: Mutex<Vec<ReportCapacityEventsRequest>>,
    reported: Notify,
    digests: Mutex<Vec<ReportImageDigestRequest>>,
    registrations: Mutex<Vec<RegisterRunnerRequest>>,
    curated_image_refs: Vec<String>,
    pulls: Mutex<Vec<String>>,
    pull_started: Notify,
    report_epoch: Option<u64>,
    protected: Mutex<Vec<Vec<String>>>,
    beats: Mutex<Vec<String>>,
    fail_beat: AtomicBool,
    missing_load: AtomicBool,
    pause_host_read: AtomicBool,
    resume_host_read: Notify,
    disk_expanded: AtomicBool,
    stale_registration: AtomicBool,
    remaining_disk: AtomicBool,
    missing_evidence: AtomicBool,
    processes_alive: AtomicBool,
    remove_failed: AtomicBool,
    hold_remove: AtomicBool,
    removed: Notify,
    fail_start: AtomicBool,
    fail_before_spawn: AtomicBool,
    fail_after_spawn: AtomicBool,
    panic_after_start: AtomicBool,
    starts: AtomicUsize,
    exec_started: AtomicUsize,
    exec_resume: Notify,
    exec_done: AtomicBool,
    guest_idle: AtomicBool,
    removes: AtomicUsize,
    block: AtomicBool,
    release: Notify,
    ack: AtomicU64,
    wrong_echo: AtomicBool,
    commit: Mutex<HashMap<Key, String>>,
    drop_reports: AtomicBool,
    drop_replies: AtomicBool,
}
#[derive(Default)]
struct Vm {
    id: String,
    epoch: AtomicU64,
    status: AtomicUsize,
    peer: Weak<Peer>,
    digest: Mutex<String>,
}
type VmResult<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;
impl boxlite::litebox::RunControl for Vm {
    fn open_output(&self) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn signal(&self, sig: i32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        Box::pin(async move {
            assert_eq!(sig, 9);
            self.peer.upgrade().unwrap().exec_resume.notified().await;
            Ok(())
        })
    }
    fn resize(&self, _: u32, _: u32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        unreachable!()
    }
}

impl Vm {
    fn session(self: &Arc<Self>, id: &str) -> boxlite::litebox::RunSession {
        boxlite::litebox::RunSession {
            info: boxlite::ExecutionInfo {
                execution_id: id.into(),
                is_main_session: id == self.id,
                started_at: 1,
                tty: false,
                argv: vec!["cat".into()],
            },
            control: self.clone(),
            input: tokio::sync::mpsc::channel(1).0,
            events: Box::pin(futures::stream::pending()),
        }
    }
}

impl Instance for Arc<Vm> {
    fn run(
        &self,
        epoch: u64,
        command: boxlite::BoxCommand,
        mode: boxlite::litebox::RunMode,
        until: tokio::time::Instant,
    ) -> BoxFuture<'_, boxlite::litebox::RunExecution<boxlite::litebox::RunOutput>> {
        use boxlite::litebox::{RunExecution, RunMode, RunOutput};
        Box::pin(async move {
            if let RunMode::Capture(limit) = mode {
                return self
                    .exec(epoch, command, limit, until)
                    .await
                    .map(RunOutput::Captured);
            }
            assert_eq!(epoch, self.epoch.load(Ordering::SeqCst));
            let peer = self.peer.upgrade().unwrap();
            peer.exec_started.fetch_add(1, Ordering::SeqCst);
            peer.exec_resume.notified().await;
            RunExecution {
                submitted: true,
                id: Some("in-flight".into()),
                timed_out: false,
                result: Ok(RunOutput::Started(self.session("in-flight"))),
            }
        })
    }

    fn recover_session<'a>(
        &'a self,
        epoch: u64,
        id: &'a str,
    ) -> BoxFuture<'a, boxlite::BoxliteResult<boxlite::litebox::RunSession>> {
        Box::pin(async move {
            assert_eq!(epoch, self.epoch.load(Ordering::SeqCst));
            let id = if id.is_empty() { &self.id } else { id };
            assert!(id == self.id || id == "in-flight");
            Ok(self.session(id))
        })
    }
    fn idle(&self, epoch: u64) -> VmResult<'_, bool> {
        Box::pin(async move {
            assert_eq!(self.epoch.load(Ordering::SeqCst), epoch);
            Ok(self
                .peer
                .upgrade()
                .unwrap()
                .guest_idle
                .load(Ordering::SeqCst))
        })
    }
    fn exec(
        &self,
        epoch: u64,
        _: boxlite::BoxCommand,
        _: usize,
        _: tokio::time::Instant,
    ) -> BoxFuture<'_, boxlite::litebox::RunExecution> {
        Box::pin(async move {
            let p = self.peer.upgrade().unwrap();
            assert_eq!(self.epoch.load(Ordering::SeqCst), epoch);
            p.exec_started.fetch_add(1, Ordering::SeqCst);
            if p.block.load(Ordering::SeqCst) {
                p.exec_resume.notified().await;
                p.exec_done.store(true, Ordering::SeqCst);
            }
            boxlite::litebox::RunExecution {
                submitted: false,
                id: None,
                timed_out: false,
                result: Err(boxlite::BoxliteError::Unsupported("test VM".into())),
            }
        })
    }
    fn id(&self) -> String {
        self.id.clone()
    }
    fn launch_info(&self, epoch: u64) -> VmResult<'_, Launch> {
        Box::pin(async move {
            let seen = self.epoch.load(Ordering::SeqCst);
            Ok(match self.status.load(Ordering::SeqCst) {
                0 | 2 | 4 | 5 if seen < epoch => Launch::Unattempted,
                1 if seen == epoch => Launch::Started(self.digest.lock().unwrap().clone()),
                2 if seen == epoch => Launch::Exited(self.digest.lock().unwrap().clone()),
                4 if seen == epoch => Launch::NotSpawned,
                5 if seen == epoch => Launch::Failed,
                _ => Launch::Unknown,
            })
        })
    }
    fn start(&self, epoch: u64) -> VmResult<'_, ()> {
        Box::pin(async move {
            let p = self.peer.upgrade().unwrap();
            self.epoch.store(epoch, Ordering::SeqCst);
            p.starts.fetch_add(1, Ordering::SeqCst);
            if let Some(guest) = &p.guest {
                guest.simulate().await;
            }
            if p.block.load(Ordering::SeqCst) {
                p.release.notified().await;
            }
            if p.fail_before_spawn.load(Ordering::SeqCst) {
                self.status.store(4, Ordering::SeqCst);
                return Err(RuntimeError::Unknown);
            }
            if p.fail_after_spawn.load(Ordering::SeqCst) {
                self.status.store(5, Ordering::SeqCst);
                return Err(RuntimeError::Unknown);
            }
            if p.fail_start.load(Ordering::SeqCst) {
                self.status.store(3, Ordering::SeqCst);
                return Err(RuntimeError::Unknown);
            }
            self.status.store(1, Ordering::SeqCst);
            assert!(
                !p.panic_after_start.swap(false, Ordering::SeqCst),
                "injected panic after launch"
            );
            Ok(())
        })
    }
    fn stop(&self) -> VmResult<'_, ()> {
        self.status.store(2, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
    fn info(&self) -> VmResult<'_, Observation> {
        Box::pin(async move {
            Ok(match self.status.load(Ordering::SeqCst) {
                0 => Observation::Configured,
                1 => Observation::Running(self.digest.lock().unwrap().clone()),
                2 | 4 => Observation::Stopped,
                5 => Observation::Failed,
                _ => Observation::Unknown,
            })
        })
    }
}
struct Runtime(Arc<Peer>);
impl InstanceRuntime for Runtime {
    fn pull_image(&self, image: String) -> VmResult<'_, ()> {
        Box::pin(async move {
            self.0.pulls.lock().unwrap().push(image.clone());
            self.0.pull_started.notify_one();
            match image.as_str() {
                "blocked" => std::future::pending().await,
                "failed" => Err(RuntimeError::Unknown),
                _ => Ok(()),
            }
        })
    }
    fn mint_id(&self, name: &str) -> String {
        self.0
            .next_id
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| format!("vm-{name}"))
    }
    fn remove_orphan(&self, _: String) -> VmResult<'_, ()> {
        Box::pin(async {
            if self.0.remaining_disk.load(Ordering::SeqCst) {
                return Err(RuntimeError::Unknown);
            }
            Ok(())
        })
    }
    fn create(
        &self,
        id: String,
        name: String,
        o: boxlite::BoxOptions,
    ) -> VmResult<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            assert!(o.detach);
            assert_eq!(
                (o.auto_delete, o.auto_stop, o.auto_resume),
                (Some(0), Some(0), Some(false))
            );
            let mut vms = self.0.instances.lock().unwrap();
            let new = !vms.contains_key(&name);
            let vm = vms.entry(name.clone()).or_insert_with(|| {
                Arc::new(Vm {
                    id,
                    peer: Arc::downgrade(&self.0),
                    ..Default::default()
                })
            });
            Ok((Box::new(vm.clone()) as Box<dyn Instance>, new))
        })
    }
    fn get(&self, id: String, name: bool) -> VmResult<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let map = self.0.instances.lock().unwrap();
            let vm = if name {
                map.get(&id)
            } else {
                map.values().find(|v| v.id == id)
            }
            .ok_or(RuntimeError::Missing)?;
            Ok(Box::new(vm.clone()) as Box<dyn Instance>)
        })
    }
    fn remove(&self, id: String) -> VmResult<'_, ()> {
        Box::pin(async move {
            self.0.removes.fetch_add(1, Ordering::SeqCst);
            if self.0.hold_remove.load(Ordering::SeqCst) {
                self.0.removed.notified().await;
            }
            if self.0.remove_failed.load(Ordering::SeqCst) {
                return Err(RuntimeError::Unknown);
            }
            self.0.instances.lock().unwrap().retain(|_, vm| vm.id != id);
            Ok(())
        })
    }
    fn evidence(&self, _: String) -> VmResult<'_, Evidence> {
        Box::pin(async {
            if self.0.missing_evidence.load(Ordering::SeqCst) {
                return Err(RuntimeError::Unknown);
            }
            Ok(Evidence {
                empty: !self.0.processes_alive.load(Ordering::SeqCst),
                directory_gone: !self.0.remaining_disk.load(Ordering::SeqCst),
            })
        })
    }
    fn directory_gone(&self, _: String) -> VmResult<'_, bool> {
        Box::pin(async { Ok(!self.0.remaining_disk.load(Ordering::SeqCst)) })
    }
    fn sweep(&self, ids: Vec<String>) -> VmResult<'_, usize> {
        self.0.protected.lock().unwrap().push(ids);
        Box::pin(async { Ok(0) })
    }
}
impl HeartbeatSink for Peer {
    fn send(&self, commands: Vec<redis::Cmd>) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut p = redis::Pipeline::with_capacity(commands.len());
            for command in commands {
                p.add_command(command);
            }
            self.beats
                .lock()
                .unwrap()
                .push(String::from_utf8(p.get_packed_pipeline()).unwrap());
            if self.fail_beat.swap(false, Ordering::SeqCst) {
                Err(invalid("redis failed"))
            } else {
                Ok(())
            }
        })
    }
}
impl SampleSource for Peer {
    fn load(&self) -> BoxFuture<'_, io::Result<Option<Load>>> {
        Box::pin(async {
            if self.missing_load.load(Ordering::SeqCst) {
                return Ok(None);
            }
            Ok(Some(Load {
                cpu_milli: 8000,
                memory_mib: 16384,
                ..Default::default()
            }))
        })
    }
    fn read(&self, _: Load) -> BoxFuture<'_, io::Result<HostSample>> {
        Box::pin(async {
            if self.pause_host_read.swap(false, Ordering::SeqCst) {
                self.resume_host_read.notified().await;
            }
            let disk_total_bytes = if self.disk_expanded.load(Ordering::SeqCst) {
                2 << 40
            } else {
                1 << 40
            };
            Ok(HostSample {
                disk_total_bytes,
                ..Default::default()
            })
        })
    }
}
impl Peer {
    fn commit_create(
        &self,
        event: &CapacityEvent,
        result: Option<&ExecutionResult>,
    ) -> Option<u16> {
        let result = result?;
        if result.outcome() != ExecutionOutcome::Succeeded
            || event.kind() != CapacityEventKind::Occupy
            || event.org_id != result.org_id
            || event.operation_id != result.operation_id
            || event.attempt_no != result.attempt_no
            || event.box_id != result.box_id
        {
            return None;
        }
        let old = self.ack.load(Ordering::SeqCst);
        if event.event_seq > old + 1 {
            return None;
        }
        self.ack.fetch_max(event.event_seq, Ordering::SeqCst);
        self.store_result(result).then_some(201)
    }

    fn store_result(&self, result: &ExecutionResult) -> bool {
        let mut pg = self.commit.lock().unwrap();
        let stored = pg
            .entry((result.org_id.clone(), result.operation_id.clone()))
            .or_insert_with(|| result.instance_id.clone());
        *stored == result.instance_id
    }
}
impl ControlPlane for Peer {
    fn register(
        &self,
        r: RegisterRunnerRequest,
    ) -> BoxFuture<'_, io::Result<RegisterRunnerResponse>> {
        Box::pin(async move {
            assert!(!r.recovered);
            self.registrations.lock().unwrap().push(r.clone());
            Ok(RegisterRunnerResponse {
                runner_id: r.runner_id,
                runner_process_id: r.runner_process_id,
                curated_image_refs: self.curated_image_refs.clone(),
                region_id: "r1".into(),
                ledger_epoch: REGISTERED_LEDGER,
                position: self
                    .stale_registration
                    .swap(false, Ordering::SeqCst)
                    .then_some(CapacityPosition {
                        stream_epoch: r.stream_epoch,
                        ledger_epoch: 7,
                        acked_seq: r.event_seq,
                    }),
                ..Default::default()
            })
        })
    }
    fn capacity(
        &self,
        r: ReportCapacityEventsRequest,
    ) -> BoxFuture<'_, io::Result<ReportCapacityEventsResponse>> {
        Box::pin(async move {
            if self.drop_reports.load(Ordering::SeqCst) {
                return Err(invalid("report lost before delivery"));
            }
            self.reports.lock().unwrap().push(r.clone());
            self.reported.notify_one();
            if self.drop_replies.load(Ordering::SeqCst) {
                return Err(invalid("capacity reply lost"));
            }
            let last = r.events.last().unwrap().event_seq;
            let ledger_epoch = self.report_epoch.unwrap_or(REGISTERED_LEDGER);
            let id = if self.wrong_echo.load(Ordering::SeqCst) {
                "old".into()
            } else {
                r.runner_process_id
            };
            Ok(ReportCapacityEventsResponse {
                ok: true,
                runner_id: r.runner_id,
                runner_process_id: id,
                ledger_epoch,
                position: Some(CapacityPosition {
                    ledger_epoch,
                    stream_epoch: r.stream_epoch,
                    acked_seq: self.ack.load(Ordering::SeqCst).min(last),
                }),
                ..Default::default()
            })
        })
    }
    fn digest(
        &self,
        r: ReportImageDigestRequest,
    ) -> BoxFuture<'_, io::Result<ReportImageDigestResponse>> {
        Box::pin(async move {
            self.digests.lock().unwrap().push(r.clone());
            Ok(ReportImageDigestResponse {
                ok: true,
                runner_id: r.runner_id,
                runner_process_id: r.runner_process_id,
                ..Default::default()
            })
        })
    }
}
pub(super) fn cfg(dir: &TempDir) -> Settings {
    let limit = BacklogLimit {
        items: 10000,
        bytes: 1 << 26,
        age: Duration::from_secs(3600),
    };
    let r = RegisterRunnerRequest {
        runner_id: "host".into(),
        disk_identity: "disk".into(),
        image_digest: format!("sha256:{}", "ab".repeat(32)),
        physical: Some(Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 1 << 40,
        }),
        ..Default::default()
    };
    Settings::new(
        dir.path().join("state.sqlite"),
        r,
        "test".into(),
        limit,
        limit,
        2048,
    )
}
async fn open(c: Settings, p: &Arc<Peer>) -> Runner {
    let rt = Runtime(p.clone());
    let r = Runner::register(
        c,
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        p.clone(),
        p.clone(),
        p.clone(),
    )
    .await
    .unwrap();
    r.recover().await.unwrap();
    r
}
pub(super) fn create(id: &str) -> OperationSubmission {
    let options = boxlite::BoxOptions {
        auto_stop: Some(30),
        cpus: Some(2.0),
        memory_mib: Some(4096),
        ..Default::default()
    };
    OperationSubmission {
        org_id: "org".into(),
        operation_id: format!("create-{id}"),
        attempt_no: 1,
        kind: Kind::Create as i32,
        box_id: id.into(),
        box_op_seq: 1,
        owner_version: 0,
        hold_id: format!("hold-{id}"),
        dispatch_token: "token".into(),
        deadline_ms: now() + 60000,
        reserved: Some(Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8000,
        }),
        payload: Some(Payload::Create(CreateInput {
            runtime_spec: serde_json::to_vec(&options).unwrap(),
        })),
        ..Default::default()
    }
}
fn target(id: &str, kind: Kind, box_op_seq: u64, epoch: u64) -> OperationSubmission {
    OperationSubmission {
        kind: kind as i32,
        operation_id: format!("{kind:?}-{id}-{box_op_seq}"),
        owner_version: 1,
        box_op_seq,
        reserved: None,
        hold_id: String::new(),
        dispatch_token: String::new(),
        payload: Some(Payload::Target(InstanceTarget {
            instance_id: format!("vm-{id}"),
            run_epoch: epoch,
        })),
        ..create(id)
    }
}
async fn call(s: &Session, q: Q) -> A {
    let result = timeout(
        Duration::from_secs(4),
        s.call(RunnerRequest { msg: Some(q) }),
    )
    .await
    .unwrap()
    .msg
    .unwrap();
    assert!(!matches!(result, A::Error(_)), "{result:?}");
    result
}
async fn submit(r: &Runner, s: &Session, items: Vec<OperationSubmission>) {
    let count = items.len();
    let A::Submit(a) = call(
        s,
        Q::Submit(SubmitRequest {
            items,
            target_runner_process_id: r.process_id().into(),
            ..Default::default()
        }),
    )
    .await
    else {
        panic!()
    };
    assert_eq!(a.outcomes, vec![SubmitOutcome::Queued as i32; count]);
}
async fn poll(r: &Runner, s: &Session, ms: u32) -> PollRunnerResponse {
    let A::PollRunner(p) = call(
        s,
        Q::PollRunner(PollRunnerRequest {
            runner_process_id: r.process_id().into(),
            wait_ms: ms,
            ..Default::default()
        }),
    )
    .await
    else {
        panic!()
    };
    p
}
async fn run(r: &Runner, i: OperationSubmission) -> ExecutionResult {
    let s = r.session();
    submit(r, &s, vec![i]).await;
    let mut draft = poll(r, &s, 1000).await;
    assert_eq!(
        draft.receipts[0].outcome(),
        AdmissionOutcome::Accepted,
        "{draft:?}"
    );
    if draft.results.is_empty() {
        draft = poll(r, &s, 1000).await;
    }
    balanced(r);
    draft.results.pop().unwrap()
}
async fn inventory(r: &Runner) -> Vec<InstanceEntry> {
    let A::ListInstances(a) = call(
        &r.session(),
        Q::ListInstances(ListInstancesRequest {
            runner_process_id: r.process_id().into(),
            limit: 100,
            ..Default::default()
        }),
    )
    .await
    else {
        panic!()
    };
    a.entries
}
fn balanced(r: &Runner) {
    let db = rusqlite::Connection::open(&r.0.cfg.journal).unwrap();
    for column in ["cpu_milli", "mem_mib", "disk_bytes"] {
        let sql=format!("SELECT allocated_{column}-
            coalesce((SELECT sum(allocated_{column}) FROM instance),0)-
            coalesce((SELECT sum(reserved_{column}) FROM operation WHERE kind='CREATE' AND outcome IS NULL),0)-
            coalesce((SELECT sum(residual_{column}) FROM cleanup_intent WHERE state!='DONE'),0) FROM host_meta");
        assert_eq!(
            db.query_row(&sql, [], |row| row.get::<_, i64>(0)).unwrap(),
            0,
            "{column}"
        );
    }
}

#[tokio::test]
async fn lifecycle_and_residual_disk() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let result = run(&r, create("a")).await;
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded, "{result:?}");
    let first = &inventory(&r).await[0];
    assert_eq!(first.allocated, create("a").reserved);
    assert_eq!(first.state(), InstanceState::Started);
    let stop = run(&r, target("a", Kind::Stop, 2, 1)).await;
    assert_eq!(
        stop.released,
        Some(Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 0
        })
    );
    let stopped = &inventory(&r).await[0];
    assert_eq!(stopped.spec_cpu_milli, Some(2000));
    assert_eq!(stopped.allocated.unwrap().cpu_milli, 0);
    assert_eq!(stopped.state(), InstanceState::Stopped);
    let start = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(
        (start.run_epoch, start.instance_id),
        (2, result.instance_id)
    );
    assert_eq!(r.progress().allocated, create("a").reserved.unwrap());
    let s = r.session();
    submit(&r, &s, vec![target("a", Kind::Stop, 4, 1)]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::VersionMismatch
    );
    peer.remaining_disk.store(true, Ordering::SeqCst);
    let removed = run(&r, target("a", Kind::Destroy, 4, 2)).await;
    assert_eq!(removed.released, stop.released);
    assert_eq!(removed.residual.unwrap().retained_disk_bytes, 8000);
    assert!(inventory(&r).await[0].cleanup_pending);
    peer.remaining_disk.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    r.0.observe(true, false).await.unwrap();
    assert!(inventory(&r).await.is_empty());
    assert_eq!(r.progress().event_seq, 5);
    assert_eq!(r.progress().allocated, Resources::default());
    balanced(&r);
    let late = OperationSubmission {
        operation_id: "late".into(),
        ..create("a")
    };
    submit(&r, &s, vec![late]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::VersionMismatch
    );
    assert!(r.shutdown().await);
}

async fn status(r: &Runner, i: &OperationSubmission) -> OperationProgressState {
    let A::QueryOperationProgress(reply) = call(
        &r.session(),
        Q::QueryOperationProgress(QueryOperationProgressRequest {
            org_id: i.org_id.clone(),
            operation_id: i.operation_id.clone(),
            attempt_no: i.attempt_no,
            runner_process_id: r.process_id().into(),
        }),
    )
    .await
    else {
        panic!()
    };
    reply.state()
}
async fn replay(r: &Runner, cursor: String) -> ListUnconfirmedResultsResponse {
    let A::ListUnconfirmedResults(reply) = call(
        &r.session(),
        Q::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
            runner_process_id: r.process_id().into(),
            cursor,
            limit: 1,
        }),
    )
    .await
    else {
        panic!()
    };
    reply.into_typed().unwrap()
}
async fn confirm(r: &Runner, result: &ExecutionResult) -> ConfirmOutcome {
    let A::ConfirmResult(reply) = call(
        &r.session(),
        Q::ConfirmResult(ConfirmResultRequest {
            runner_process_id: r.process_id().into(),
            org_id: result.org_id.clone(),
            operation_id: result.operation_id.clone(),
            result_version: result.result_version,
            attempt_no: result.attempt_no,
        }),
    )
    .await
    else {
        panic!()
    };
    reply.outcome()
}
async fn close(r: &Runner, i: &OperationSubmission) -> CloseOutcome {
    let A::CloseAttempt(reply) = call(
        &r.session(),
        Q::CloseAttempt(CloseAttemptRequest {
            runner_process_id: "previous".into(),
            org_id: i.org_id.clone(),
            operation_id: i.operation_id.clone(),
            attempt_no: i.attempt_no,
            ..Default::default()
        }),
    )
    .await
    else {
        panic!()
    };
    reply.outcome()
}
async fn wait_for(mut f: impl FnMut() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !f() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn replay_after_restart_and_independent_confirmations() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let ledger_epoch = r.progress().ledger_epoch;
    let c = create("closed");
    assert_eq!(status(&r, &c).await, OperationProgressState::NotFound);
    assert_eq!(close(&r, &c).await, CloseOutcome::Closed);
    let a = run(&r, create("a")).await;
    let b = run(&r, create("b")).await;
    let p = replay(&r, String::new()).await;
    assert_eq!(p.results, std::slice::from_ref(&a));
    assert_eq!(p.next_cursor, "org/create-a");
    let epoch = r.progress().stream_epoch;
    assert_eq!(close(&r, &create("a")).await, CloseOutcome::Accepted);
    assert_eq!(
        confirm(
            &r,
            &ExecutionResult {
                result_version: 2,
                ..a.clone()
            }
        )
        .await,
        ConfirmOutcome::VersionMismatch
    );
    for _ in 0..2 {
        assert_eq!(confirm(&r, &a).await, ConfirmOutcome::Confirmed);
    }
    assert_eq!(r.progress().pending_results, 1);
    assert_eq!(r.progress().acked_seq, 0);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_ne!(a.runner_process_id, r.process_id());
    assert_eq!(r.progress().stream_epoch, epoch);
    assert_eq!(r.progress().fault, None);
    let mut protected = peer.protected.lock().unwrap().last().unwrap().clone();
    protected.sort();
    assert_eq!(protected, [a.instance_id.clone(), b.instance_id.clone()]);
    let page = replay(&r, p.next_cursor).await;
    assert_eq!(page.results[0].encode_to_vec(), b.encode_to_vec());
    assert!(page.next_cursor.is_empty());
    assert_eq!(
        status(&r, &create("a")).await,
        OperationProgressState::Finished
    );
    assert_eq!(status(&r, &c).await, OperationProgressState::Closed);
    let s = r.session();
    submit(&r, &s, vec![c]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::Closed
    );
    // A replay report can finish before the API's independent confirmation.
    assert!(!r.0.report().await.unwrap());
    assert_eq!((r.progress().event_seq, r.progress().acked_seq), (2, 0));
    for (stream_epoch, acked_seq, ok) in [
        (epoch + 1, 1, false),
        (epoch, 3, false),
        (epoch, 2, true),
        (epoch, 1, false),
    ] {
        assert_eq!(
            r.0.update(
                None,
                Some(CapacityPosition {
                    ledger_epoch,
                    stream_epoch,
                    acked_seq
                })
            )
            .await
            .unwrap(),
            ok,
            "ack {acked_seq} for ledger {ledger_epoch}, active ledger {}",
            r.progress().ledger_epoch
        );
    }
    assert_eq!(r.progress().acked_seq, 2);
    assert_eq!(r.progress().pending_results, 1);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 2);
    r.shutdown().await;
}

#[tokio::test]
async fn blocked_start_allows_stop_elsewhere_and_close_waiter() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    settings.starts = 1;
    let r = open(settings, &peer).await;
    run(&r, create("c")).await;
    peer.block.store(true, Ordering::SeqCst);
    let s = r.session();
    let a = create("a");
    submit(&r, &s, vec![a.clone()]).await;
    let draft = poll(&r, &s, 1000).await;
    assert!(draft.capacity_events.is_empty() && draft.results.is_empty());
    assert_eq!(draft.receipts[0].outcome(), AdmissionOutcome::Accepted);
    assert_eq!(status(&r, &a).await, OperationProgressState::Accepted);
    let q = r.session();
    submit(&r, &q, vec![create("b")]).await;
    assert_eq!(
        poll(&r, &q, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    balanced(&r);
    let waiting = target("a", Kind::Stop, 2, 1);
    submit(&r, &q, vec![waiting.clone()]).await;
    assert_eq!(status(&r, &waiting).await, OperationProgressState::NotFound);
    assert_eq!(close(&r, &waiting).await, CloseOutcome::Closed);
    assert_eq!(
        poll(&r, &q, 1000).await.receipts[0].reason(),
        Reject::Closed
    );
    let stop = run(&r, target("c", Kind::Stop, 2, 1)).await;
    assert_eq!(stop.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 2);
    drop(s);
    peer.block.store(false, Ordering::SeqCst);
    peer.release.notify_one();
    wait_for(|| r.progress().inflight == 0).await;
    assert_eq!(status(&r, &a).await, OperationProgressState::Finished);
    let retry = OperationSubmission {
        attempt_no: 2,
        deadline_ms: 1,
        dispatch_token: "other".into(),
        ..a.clone()
    };
    let conflict = OperationSubmission { box_op_seq: 4, ..a };
    let fresh = r.session();
    submit(&r, &fresh, vec![retry, conflict]).await;
    let replies = poll(&r, &fresh, 1000).await.receipts;
    assert_eq!(replies[0].outcome(), AdmissionOutcome::Duplicate);
    assert!(replies[0].original.as_ref().unwrap().result.is_some());
    assert_eq!(replies[1].reason(), Reject::InputConflict);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 3);
    r.shutdown().await;
}

#[tokio::test]
async fn redis_retry_idle_gate_exit_and_digest() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    peer.fail_beat.store(true, Ordering::SeqCst);
    let r = open(cfg(&dir), &peer).await;
    wait_for(|| peer.beats.lock().unwrap().len() >= 2).await;
    for beat in &peer.beats.lock().unwrap()[..2] {
        assert!(beat.contains("\r\nDEL\r\n") && beat.contains("\r\nHDEL\r\n"));
        assert!(beat.contains("*122\r\n$4\r\nHSET\r\n"));
    }
    let a = run(&r, create("a")).await;
    let access = r.activity().enter("a", &a.instance_id, 1).unwrap();
    assert!(r.activity().enter("a", &a.instance_id, 2).is_none());
    let not_idle = run(
        &r,
        OperationSubmission {
            auto_stop: true,
            ..target("a", Kind::Stop, 2, 1)
        },
    )
    .await;
    assert_eq!(not_idle.error_code, "NOT_IDLE");
    drop(access);
    peer.fail_beat.store(true, Ordering::SeqCst);
    assert!(r.0.publish(3, false).await.is_err());
    r.0.publish(4, false).await.unwrap();
    assert!(
        peer.beats
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(2)
            .all(|b| b.contains("ZADD") && b.contains("a:1"))
    );
    let vm = peer.instances.lock().unwrap()["a"].clone();
    *vm.digest.lock().unwrap() = "sha256:123".into();
    r.0.digests().await.unwrap();
    r.0.digests().await.unwrap();
    assert_eq!(peer.digests.lock().unwrap().len(), 1);
    vm.status.store(3, Ordering::SeqCst);
    r.0.observe(false, false).await.unwrap();
    assert_eq!(inventory(&r).await[0].state(), InstanceState::PendingVerify);
    assert_eq!(r.progress().allocated.cpu_milli, 2000);
    vm.status.store(1, Ordering::SeqCst);
    r.0.observe(false, false).await.unwrap();
    vm.status.store(2, Ordering::SeqCst);
    r.0.observe(false, false).await.unwrap();
    r.0.observe(false, false).await.unwrap();
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Exited);
    assert_eq!(r.progress().event_seq, 2);
    let next = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(next.run_epoch, 2);
    r.0.publish(5, false).await.unwrap();
    let beat = peer.beats.lock().unwrap().last().unwrap().clone();
    assert!(
        beat.contains("ZREM")
            && beat.contains("a:1")
            && beat.contains("ZADD")
            && beat.contains("a:2")
    );
    r.shutdown().await;
}

async fn serve_api(peer: Arc<Peer>) -> cp_rpc::Server {
    use protocol::{control_plane_request::Msg as C, control_plane_response::Msg as R};
    let addr = "127.0.0.1:0".parse().unwrap();
    cp_rpc::Server::dispatch(addr, Default::default(), move || {
        let p = peer.clone();
        move |q: ControlPlaneRequest| {
            let p = p.clone();
            async move {
                Ok(ControlPlaneResponse {
                    msg: Some(match q.msg.unwrap() {
                        C::RegisterRunner(r) => R::RegisterRunner(p.register(r).await?),
                        C::ReportCapacityEvents(r) => R::ReportCapacityEvents(p.capacity(r).await?),
                        C::ReportImageDigest(r) => R::ReportImageDigest(p.digest(r).await?),
                    }),
                })
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn typed_tcp_both_directions_and_connection_local_poll() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let addr = "127.0.0.1:0".parse().unwrap();
    let api = serve_api(p.clone()).await;
    let client = cp_rpc::DispatchClient::new(api.addr(), Default::default()).unwrap();
    let mut config = cfg(&dir);
    config.report_interval = Duration::from_millis(10);
    let runner = Runner::register(
        config,
        async { Ok(Arc::new(Runtime(p.clone())) as Arc<dyn InstanceRuntime>) },
        Arc::new(client),
        p.clone(),
        p.clone(),
    )
    .await
    .unwrap();
    runner.recover().await.unwrap();
    let server = runner.listen(addr).await.unwrap();
    let a =
        cp_rpc::DispatchClient::<RunnerRequest>::new(server.addr(), Default::default()).unwrap();
    let b =
        cp_rpc::DispatchClient::<RunnerRequest>::new(server.addr(), Default::default()).unwrap();
    let proc = runner.process_id().to_owned();
    let msg = |msg| RunnerRequest { msg: Some(msg) };
    assert!(matches!(
        a.call(RunnerRequest::default()).await.unwrap().msg,
        Some(A::Error(_))
    ));
    p.block.store(true, Ordering::SeqCst);
    let mut request = SubmitRequest {
        items: vec![create("x"), Default::default()],
        ..Default::default()
    };
    let Some(A::Submit(wrong)) = a.call(msg(Q::Submit(request.clone()))).await.unwrap().msg else {
        panic!()
    };
    assert_eq!(wrong.outcomes, [2, 2]);
    request.target_runner_process_id = proc.clone();
    let Some(A::Submit(sent)) = a.call(msg(Q::Submit(request))).await.unwrap().msg else {
        panic!()
    };
    assert_eq!(sent.outcomes, [1, 3]);
    let query = |wait_ms| {
        msg(Q::PollRunner(PollRunnerRequest {
            runner_process_id: proc.clone(),
            wait_ms,
            ..Default::default()
        }))
    };
    let Some(A::PollRunner(accepted)) = a.call(query(1000)).await.unwrap().msg else {
        panic!()
    };
    assert_eq!(accepted.receipts[0].outcome(), AdmissionOutcome::Accepted);
    assert!(accepted.capacity_events.is_empty());
    wait_for(|| !p.reports.lock().unwrap().is_empty()).await;
    let early = p.reports.lock().unwrap()[0].events[0].clone();
    assert_eq!(p.commit_create(&early, None), None);
    assert_eq!(p.ack.load(Ordering::SeqCst), 0);
    assert_eq!(runner.progress().acked_seq, 0);
    assert_eq!(
        b.call(query(0)).await.unwrap().msg,
        Some(A::PollRunner(Default::default()))
    );
    p.release.notify_one();
    let Some(A::PollRunner(done)) = a.call(query(1000)).await.unwrap().msg else {
        panic!()
    };
    let result = &done.results[0];
    let event = &done.capacity_events[0];
    assert_eq!(event.operation_id, result.operation_id);
    assert_eq!(event.event_seq, 1);
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(p.commit_create(&early, Some(result)), Some(201));
    assert_eq!(p.commit_create(event, Some(result)), Some(201));
    assert_eq!(p.commit.lock().unwrap().len(), 1);
    let pos = CapacityPosition {
        ledger_epoch: runner.progress().ledger_epoch,
        stream_epoch: event.stream_epoch,
        acked_seq: p.ack.load(Ordering::SeqCst),
    };
    let ack = msg(Q::PollRunner(PollRunnerRequest {
        runner_process_id: proc.clone(),
        position: Some(pos),
        ..Default::default()
    }));
    b.call(ack).await.unwrap();
    assert_eq!(runner.progress().acked_seq, 1);
    assert_eq!(runner.progress().pending_results, 1);
    assert_eq!(confirm(&runner, result).await, ConfirmOutcome::Confirmed);
    assert_eq!(runner.progress().pending_results, 0);
    server.shutdown().await.unwrap();
    runner.shutdown().await;
    api.shutdown().await.unwrap();
}

#[tokio::test]
async fn capacity_prefix_trigger_retry_and_paging() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer {
        report_epoch: Some(9),
        ..Default::default()
    });
    let mut settings = cfg(&dir);
    settings.report_interval = Duration::from_secs(300);
    let r = open(settings.clone(), &peer).await;
    // A single transaction per group creates real acceptance and release
    // events without racing hundreds of independent VM launches.
    for (first, last) in [(0, 8), (8, 9), (9, 128), (128, 256), (256, 257)] {
        let c = settings.clone();
        r.0.db
            .run(false, move |tx| {
                for n in first..last {
                    let i = create(&n.to_string());
                    let store::Decision::Accepted(w, _) =
                        tx.accept(i, &c, c.registration.physical.unwrap(), true, |_| {
                            boxlite::BoxIDMint::mint().to_string()
                        })?
                    else {
                        panic!()
                    };
                    if n != 8 {
                        tx.complete(&w, &Finish::Failed("INVALID_INPUT"), "proc", "host")?;
                        assert!(
                            tx.complete(&w, &Finish::Failed("INVALID_INPUT"), "proc", "host")?
                                .is_none()
                        );
                    }
                }
                Ok(())
            })
            .await
            .unwrap();
        balanced(&r);
        if last == 8 {
            assert_eq!(r.progress().event_seq, 16);
            assert!(peer.reports.lock().unwrap().is_empty());
        }
        if last == 9 {
            assert_eq!(r.progress().event_seq, 17);
            peer.wrong_echo.store(true, Ordering::SeqCst);
            peer.ack.store(17, Ordering::SeqCst);
            r.0.trigger();
            wait_for(|| !peer.reports.lock().unwrap().is_empty()).await;
            assert_eq!(peer.reports.lock().unwrap()[0].events.len(), 17);
            assert_eq!(r.progress().acked_seq, 0);
            assert_eq!(r.progress().attached, 0);
        }
    }
    assert_eq!(r.progress().event_seq, 513);
    let prefix = r.0.attach(false, 0).await.unwrap();
    assert_eq!(prefix.len(), 16);
    assert_eq!(prefix[0].event_seq, 1);
    assert!(r.0.attach(false, 0).await.unwrap().is_empty());
    assert_eq!(r.0.attach(true, 0).await.unwrap(), prefix);
    assert_eq!(r.progress().attached, 16);
    peer.ack.store(513, Ordering::SeqCst);
    peer.wrong_echo.store(false, Ordering::SeqCst);
    wait_for(|| r.progress().acked_seq == 513).await;
    {
        let reports = peer.reports.lock().unwrap();
        let first = &reports[reports.len() - 2];
        assert_eq!((first.from_seq, first.events.len()), (1, 512));
        assert_eq!(first.events[0].ledger_epoch, REGISTERED_LEDGER);
        assert!(
            first
                .events
                .iter()
                .enumerate()
                .all(|(i, e)| e.event_seq == i as u64 + 1)
        );
        let last = reports.last().unwrap();
        assert_eq!((last.from_seq, last.events.len()), (513, 1));
        assert_eq!(last.events[0].ledger_epoch, 9);
    }
    assert_eq!(r.progress().attached, 16);
    assert_eq!(r.progress().pending_results, 256);
    r.shutdown().await;
}

async fn with_frozen_time(work: impl Future<Output = ()>) {
    // SQLite runs on its own thread. A blocking task keeps paused Tokio time
    // from jumping to the next timer while we wait for the journal.
    let (done, wait) = std::sync::mpsc::channel();
    let mut guard = tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(3)));
    tokio::time::pause();
    tokio::select! {
        () = work => {}
        _ = &mut guard => panic!("frozen time checkpoint timed out"),
    }
    tokio::time::resume();
    let _ = done.send(());
    guard
        .await
        .unwrap()
        .expect("frozen time checkpoint timed out");
}

#[tokio::test]
async fn cooldown_reports_new_unattached_event_and_release_bypasses_window() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut c = cfg(&dir);
    c.report_interval = Duration::from_secs(300);
    let r = open(c, &peer).await;
    let s = r.session();
    with_frozen_time(async {
        run(&r, create("one")).await;
        assert_eq!(r.progress().attached, 1);
        peer.block.store(true, Ordering::SeqCst);
        submit(&r, &s, vec![create("two")]).await;
        assert_eq!(
            poll(&r, &s, 1000).await.receipts[0].outcome(),
            AdmissionOutcome::Accepted
        );
        assert_eq!(r.progress().event_seq, 2);
        assert!(peer.reports.lock().unwrap().is_empty());
    })
    .await;
    wait_for(|| !peer.reports.lock().unwrap().is_empty()).await;
    assert_eq!(peer.reports.lock().unwrap()[0].events.len(), 2);
    assert_eq!(r.progress().attached, 1);
    with_frozen_time(async {
        peer.release.notify_one();
        let result = poll(&r, &s, 1000).await;
        assert_eq!(result.capacity_events.len(), 2);
        submit(&r, &s, vec![target("one", Kind::Stop, 2, 1)]).await;
        let mut stopped = poll(&r, &s, 1000).await;
        if stopped.results.is_empty() {
            stopped = poll(&r, &s, 1000).await;
        }
        assert_eq!(
            stopped.capacity_events.last().unwrap().kind(),
            CapacityEventKind::Release
        );
        assert_eq!(r.progress().attached, 3);
    })
    .await;
    peer.block.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(25)).await;
    submit(&r, &s, vec![target("one", Kind::Start, 3, 1)]).await;
    let start = poll(&r, &s, 1000).await;
    assert_eq!(start.receipts[0].event_seq, 4);
    assert_eq!(
        start
            .capacity_events
            .last()
            .unwrap()
            .resources
            .unwrap()
            .disk_bytes,
        0
    );
    r.shutdown().await;
}

#[tokio::test]
async fn control_retire_and_backlog_do_not_discard_work() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut config = cfg(&dir);
    config.results.items = 1;
    let r = open(config, &peer).await;
    let a = run(&r, create("a")).await;
    let s = r.session();
    submit(&r, &s, vec![create("full")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::NotAdmitting
    );
    let stop = run(&r, target("a", Kind::Stop, 2, 1)).await;
    let control = ControlState {
        control_version: 8,
        draining: true,
        retiring: true,
    };
    r.0.update(Some(control), None).await.unwrap();
    r.0.update(
        Some(ControlState {
            control_version: 7,
            ..Default::default()
        }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(r.progress().control, control);
    for i in [
        create("new"),
        target("a", Kind::Start, 3, 1),
        target("a", Kind::Stop, 4, 1),
        target("a", Kind::Destroy, 5, 1),
    ] {
        submit(&r, &s, vec![i]).await;
        assert_eq!(
            poll(&r, &s, 1000).await.receipts[0].reason(),
            Reject::NotAdmitting
        );
    }
    confirm(&r, &a).await;
    confirm(&r, &stop).await;
    r.0.publish(10, false).await.unwrap();
    assert!(
        peer.beats
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("retired\r\n$1\r\n0")
    );
    r.0.update(
        None,
        Some(CapacityPosition {
            ledger_epoch: r.progress().ledger_epoch,
            stream_epoch: r.progress().stream_epoch,
            acked_seq: 2,
        }),
    )
    .await
    .unwrap();
    wait_for(|| {
        peer.beats
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("retired\r\n$1\r\n1"))
    })
    .await;
    r.shutdown().await;
}

#[tokio::test]
async fn draining_leaves_unfinished_create_for_next_process() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    p.block.store(true, Ordering::SeqCst);
    let mut c = cfg(&dir);
    c.drain_wait = Duration::from_millis(50);
    let r = open(c, &p).await;
    let s = r.session();
    submit(&r, &s, vec![create("a")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| p.starts.load(Ordering::SeqCst) == 1).await;
    submit(&r, &s, vec![target("a", Kind::Stop, 2, 1)]).await;
    wait_for(|| !r.0.scheduler.idle()).await;
    let (ok, rejected) = tokio::join!(r.shutdown(), poll(&r, &s, 1000));
    assert!(!ok);
    assert_eq!(rejected.receipts[0].reason(), Reject::NotAdmitting);
    assert!(r.0.scheduler.idle());
    assert_eq!(p.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().inflight, 1);
    balanced(&r);
    drop(s);
    drop(r);
    // The shim became active before the interrupted worker could commit.
    p.instances.lock().unwrap()["a"]
        .status
        .store(1, Ordering::SeqCst);
    let r = open(cfg(&dir), &p).await;
    assert_eq!(r.progress().inflight, 0);
    assert_eq!(p.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().started, 1);
    assert_eq!(r.progress().event_seq, 1);
    assert_eq!(
        replay(&r, String::new()).await.results[0].instance_id,
        "vm-a"
    );
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn gap_and_wrong_disk_fail_closed() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    r.shutdown().await;
    drop(r);
    let mut c = cfg(&dir);
    c.registration.disk_identity = "elsewhere".into();
    assert!(
        Runner::register(
            c,
            async { panic!("opened wrong disk") },
            p.clone(),
            p.clone(),
            p.clone()
        )
        .await
        .is_err()
    );
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    db.execute("DELETE FROM capacity_event WHERE seq=1", [])
        .unwrap();
    drop(db);
    let r = open(cfg(&dir), &p).await;
    assert_eq!(r.progress().fault, Some("event_log_gap"));
    let s = r.session();
    submit(&r, &s, vec![create("b")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::NotAdmitting
    );
    assert_eq!(replay(&r, String::new()).await.results.len(), 1);
    assert_eq!(
        run(&r, target("a", Kind::Stop, 2, 1)).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    r.shutdown().await;
}

#[tokio::test]
async fn replay_journal_from_another_process() {
    const CHILD: &str = "CP_RUNNER_TEST_CHILD_JOURNAL";
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    if let Some(path) = std::env::var_os(CHILD) {
        let mut c = cfg(&dir);
        c.journal = path.into();
        let r = open(c, &p).await;
        let result = run(&r, create("child")).await;
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
        assert!(r.shutdown().await);
        return;
    }
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "next::tests::replay_journal_from_another_process",
        ])
        .env(CHILD, cfg(&dir).journal)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    let (process,epoch,bytes):(String,u64,Vec<u8>)=db.query_row(
        "SELECT runner_process_id,stream_epoch,result_bytes FROM host_meta CROSS JOIN operation",[],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    drop(db);
    let r = open(cfg(&dir), &p).await;
    assert_ne!(r.process_id(), process);
    assert_eq!(r.progress().boot_seq, 2);
    let registration = p.registrations.lock().unwrap()[0].clone();
    assert_eq!(registration.boot_seq, 2);
    assert_eq!(registration.supported_wire_formats, ["prost-v1"]);
    assert_eq!(
        registration.image_digest,
        cfg(&dir).registration.image_digest
    );
    assert!(cp_contracts::runner::valid_binary_digest(
        &registration.binary_digest
    ));
    assert_eq!(r.progress().stream_epoch, epoch);
    assert_eq!(inventory(&r).await[0].state(), InstanceState::PendingVerify);
    assert_eq!(
        replay(&r, String::new()).await.results[0].encode_to_vec(),
        bytes
    );
    wait_for(|| !p.reports.lock().unwrap().is_empty()).await;
    assert_eq!(
        p.reports.lock().unwrap()[0].events[0].runner_process_id,
        process
    );
    assert_eq!(p.starts.load(Ordering::SeqCst), 0);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn same_batch_retry_earliest_checks_and_name_conflict() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let s = r.session();
    let i = create("a");
    submit(&r, &s, vec![i.clone(), i.clone()]).await;
    let mut receipts = poll(&r, &s, 1000).await.receipts;
    if receipts.len() < 2 {
        receipts.extend(poll(&r, &s, 1000).await.receipts);
    }
    assert_eq!(receipts.len(), 2);
    assert!(
        receipts
            .iter()
            .any(|r| r.outcome() == AdmissionOutcome::Duplicate)
    );
    assert!(
        receipts
            .iter()
            .any(|r| r.outcome() == AdmissionOutcome::Accepted)
    );
    wait_for(|| r.progress().inflight == 0).await;
    for (op, why) in [
        (
            OperationSubmission {
                deadline_ms: 1,
                ..create("b")
            },
            Reject::Expired,
        ),
        (
            OperationSubmission {
                required_caps: vec!["no".into()],
                ..create("b")
            },
            Reject::CapabilityMissing,
        ),
        (
            OperationSubmission {
                dispatch_token: String::new(),
                ..create("b")
            },
            Reject::TokenInvalid,
        ),
        (
            OperationSubmission {
                reserved: r.0.cfg.registration.physical,
                ..create("b")
            },
            Reject::PhysicalExceeded,
        ),
    ] {
        let s = r.session();
        submit(&r, &s, vec![op]).await;
        assert_eq!(poll(&r, &s, 1000).await.receipts[0].reason(), why);
    }
    p.instances.lock().unwrap().insert(
        "foreign".into(),
        Arc::new(Vm {
            id: "existing".into(),
            status: AtomicUsize::new(1),
            ..Default::default()
        }),
    );
    let conflict = run(&r, create("foreign")).await;
    assert_eq!(conflict.error_code, "NAME_CONFLICT");
    assert!(conflict.residual.unwrap().instance_retained);
    assert_eq!(p.starts.load(Ordering::SeqCst), 1);
    assert_eq!(p.removes.load(Ordering::SeqCst), 0);
    r.shutdown().await;
}

#[tokio::test]
async fn result_resend_and_separate_event_limit() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut c = cfg(&dir);
    c.resend = Duration::from_millis(100);
    c.events.items = 1;
    let r = open(c, &peer).await;
    let s = r.session();
    submit(&r, &s, vec![create("a")]).await;
    let mut first = poll(&r, &s, 1000).await;
    if first.results.is_empty() {
        first = poll(&r, &s, 1000).await;
    }
    assert!(poll(&r, &s, 0).await.results.is_empty());
    assert_eq!(poll(&r, &s, 1000).await.results, first.results);
    confirm(&r, &first.results[0]).await;
    assert!(poll(&r, &s, 110).await.results.is_empty());
    submit(&r, &s, vec![create("b")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::NotAdmitting
    );
    let pos = CapacityPosition {
        ledger_epoch: r.progress().ledger_epoch,
        stream_epoch: r.progress().stream_epoch,
        acked_seq: 1,
    };
    r.0.update(None, Some(pos)).await.unwrap();
    assert_eq!(
        run(&r, create("b")).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    r.shutdown().await;
}

#[tokio::test]
async fn retained_instance_reports_cleanup_until_release_and_replacement() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let amount = create("a").reserved;
    run(&r, create("a")).await;
    peer.remove_failed.store(true, Ordering::SeqCst);
    let failure = run(&r, target("a", Kind::Destroy, 2, 1)).await;
    assert_eq!(failure.error_code, "REMOVE_FAILED");
    assert_eq!(failure.released, None);
    let entry = &inventory(&r).await[0];
    assert_eq!(entry.state(), InstanceState::Cleaning);
    assert_eq!(entry.allocated, amount);
    assert!(entry.cleanup_pending);
    assert!(r.activity().enter("a", "vm-a", 1).is_none());
    peer.remove_failed.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    r.0.observe(true, false).await.unwrap();
    let events = r.0.attach(true, 0).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].kind(), CapacityEventKind::Release);
    assert_eq!(events[1].resources, amount);
    assert_eq!(r.progress().allocated, Resources::default());
    balanced(&r);
    let replacement = create("replacement");
    assert_eq!(replacement.reserved, events[1].resources);
    assert_eq!(
        run(&r, replacement).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    assert_eq!(Some(r.progress().allocated), amount);
    r.shutdown().await;
}

#[tokio::test]
async fn missing_start_target_reconciles_without_stopping_a_live_run() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let vm = peer.instances.lock().unwrap().remove("a").unwrap();
    let failed = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(failed.error_code, "INSTANCE_NOT_FOUND");
    assert!(failed.residual.unwrap().instance_retained);
    assert_eq!(inventory(&r).await[0].state(), InstanceState::PendingVerify);
    vm.status.store(1, Ordering::SeqCst);
    peer.instances
        .lock()
        .unwrap()
        .insert("a".into(), vm.clone());
    r.0.observe(true, false).await.unwrap();
    r.0.observe(false, false).await.unwrap();
    assert_eq!(vm.status.load(Ordering::SeqCst), 1);
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Started);
    assert_eq!(r.progress().event_seq, 3);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn unknown_exit_holds_start_until_verified_and_rechecks_version() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    let vm = p.instances.lock().unwrap()["a"].clone();
    vm.status.store(3, Ordering::SeqCst);
    r.0.observe(false, false).await.unwrap();
    let s = r.session();
    let start = target("a", Kind::Start, 2, 1);
    submit(&r, &s, vec![start.clone()]).await;
    wait_for(|| !r.0.scheduler.idle()).await;
    assert_eq!(status(&r, &start).await, OperationProgressState::NotFound);
    assert_eq!(r.progress().event_seq, 1);
    assert_eq!(p.starts.load(Ordering::SeqCst), 1);
    assert!(r.activity().enter("a", "vm-a", 1).is_none());
    vm.status.store(2, Ordering::SeqCst);
    r.0.observe(false, false).await.unwrap();
    let receipt = poll(&r, &s, 1000).await;
    assert_eq!(receipt.receipts[0].outcome(), AdmissionOutcome::Accepted);
    assert_eq!(receipt.receipts[0].event_seq, 3);
    wait_for(|| r.progress().inflight == 0).await;
    assert_eq!(p.starts.load(Ordering::SeqCst), 2);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn sigterm_rejects_waiter_and_flushes_accepted_work() {
    const CHILD: &str = "CP_RUNNER_SIGTERM_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = timeout(
            Duration::from_secs(15),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "next::tests::sigterm_rejects_waiter_and_flushes_accepted_work",
                ])
                .env(CHILD, "1")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    use tokio::signal::unix::{SignalKind, signal};
    let term = signal(SignalKind::terminate()).unwrap();
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut c = cfg(&dir);
    c.drain_wait = Duration::from_secs(3);
    let rt = Runtime(peer.clone());
    let r = Runner::register(
        c,
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer.clone(),
    )
    .await
    .unwrap();
    assert!(!r.0.accepting());
    let s = r.session();
    submit(&r, &s, vec![create("before")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::NotAdmitting
    );
    let runner = r.clone();
    let process = tokio::spawn(async move { runner.run_until_termination(term).await });
    wait_for(|| r.0.accepting()).await;
    peer.block.store(true, Ordering::SeqCst);
    submit(&r, &s, vec![create("a")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| peer.starts.load(Ordering::SeqCst) == 1).await;
    submit(&r, &s, vec![target("a", Kind::Stop, 2, 1)]).await;
    wait_for(|| !r.0.scheduler.idle()).await;
    // SAFETY: raise sends SIGTERM only to this isolated test process,
    // after the same handler used by the executable has been installed.
    assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    let refused = poll(&r, &s, 1000).await;
    assert_eq!(refused.receipts[0].reason(), Reject::NotAdmitting);
    assert!(!process.is_finished());
    peer.release.notify_one();
    assert!(process.await.unwrap().unwrap());
    assert_eq!(r.progress().inflight, 0);
    assert!(
        peer.beats
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("upgrade")
    );
    drop(s);
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    let page = replay(&r, String::new()).await;
    assert_eq!(page.results[0].outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    r.shutdown().await;
}

#[tokio::test]
async fn wrong_host_and_allocation_mismatch_keep_existing_journal() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let a = run(&r, create("a")).await;
    r.shutdown().await;
    drop(r);
    let mut foreign = cfg(&dir);
    foreign.registration.runner_id = "host-b".into();
    assert!(
        Runner::register(
            foreign,
            async { panic!("opened wrong host") },
            p.clone(),
            p.clone(),
            p.clone()
        )
        .await
        .is_err()
    );
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    db.execute("UPDATE host_meta SET allocated_cpu_milli=3000", [])
        .unwrap();
    drop(db);
    let r = open(cfg(&dir), &p).await;
    assert_eq!(r.progress().fault, Some("allocation_mismatch"));
    assert!(!r.0.accepting());
    assert_eq!(replay(&r, String::new()).await.results, [a]);
    assert!(
        p.beats
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("allocation_mismatch")
    );
    r.shutdown().await;
}

#[tokio::test]
async fn running_limits_reject_only_excess_work() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let mut c = cfg(&dir);
    c.admission = 1;
    c.starts = 1;
    c.processing = 2;
    let r = open(c, &p).await;
    run(&r, create("b")).await;
    p.block.store(true, Ordering::SeqCst);
    let s = r.session();
    submit(&r, &s, vec![create("a")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    submit(&r, &s, vec![create("excess")]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::AdmissionFull
    );
    submit(
        &r,
        &s,
        vec![
            target("a", Kind::Stop, 2, 1),
            target("a", Kind::Destroy, 3, 1),
            target("a", Kind::Stop, 4, 1),
            target("a", Kind::Destroy, 5, 1),
        ],
    )
    .await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].reason(),
        Reject::AdmissionFull
    );
    assert_eq!(
        run(&r, target("b", Kind::Destroy, 2, 1)).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    p.release.notify_one();
    wait_for(|| r.progress().inflight == 0 && r.0.scheduler.idle()).await;
    assert_eq!(p.starts.load(Ordering::SeqCst), 2);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn invalid_concurrency_is_rejected_before_opening_runtime_or_journal() {
    for (admission, starts, processing) in [
        (0, 1, 1),
        (1, 0, 1),
        (1, 1, 0),
        (Semaphore::MAX_PERMITS + 1, 1, 1),
        (1, Semaphore::MAX_PERMITS, 1),
        (1, 1, Semaphore::MAX_PERMITS),
        (1, usize::MAX, 1),
    ] {
        let dir = TempDir::new().unwrap();
        let p = Arc::new(Peer::default());
        let mut c = cfg(&dir);
        c.admission = admission;
        c.starts = starts;
        c.processing = processing;
        let result = Runner::register(
            c.clone(),
            async { panic!("invalid settings must not open the runtime") },
            p.clone(),
            p.clone(),
            p,
        )
        .await;
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
        assert!(!c.journal.exists());
        assert!(!dir.path().join("runner.disk").exists());
    }
}

#[tokio::test]
async fn cleanup_claim_is_durable_and_failed_start_keeps_the_disk() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    p.fail_start.store(true, Ordering::SeqCst);
    let failed = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, None);
    assert!(inventory(&r).await[0].cleanup_pending);
    let vm = p.instances.lock().unwrap()["a"].clone();
    vm.status.store(1, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    assert_eq!(vm.status.load(Ordering::SeqCst), 2);
    assert_eq!(p.removes.load(Ordering::SeqCst), 0);
    assert_eq!(
        r.progress().allocated,
        Resources {
            disk_bytes: 8000,
            ..Default::default()
        }
    );
    assert!(!inventory(&r).await[0].cleanup_pending);
    p.remove_failed.store(true, Ordering::SeqCst);
    run(&r, target("a", Kind::Destroy, 4, 2)).await;
    p.remove_failed.store(false, Ordering::SeqCst);
    p.hold_remove.store(true, Ordering::SeqCst);
    let runner = r.clone();
    let cleanup = tokio::spawn(async move { runner.0.observe(true, false).await });
    wait_for(|| p.removes.load(Ordering::SeqCst) == 2).await;
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    let intent = || {
        db.query_row(
            "SELECT state FROM cleanup_intent WHERE reason='DESTROY'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(intent(), "IN_PROGRESS");
    let last_failure = || {
        db.query_row(
            "SELECT last_fail_status FROM cleanup_intent WHERE reason='DESTROY'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    assert_eq!(last_failure(), None);
    balanced(&r);
    p.remove_failed.store(true, Ordering::SeqCst);
    p.removed.notify_one();
    cleanup.await.unwrap().unwrap();
    assert_eq!(intent(), "PENDING");
    assert_eq!(last_failure().as_deref(), Some("REMOVE_FAILED"));
    p.remove_failed.store(false, Ordering::SeqCst);
    let runner = r.clone();
    let cleanup = tokio::spawn(async move { runner.0.observe(true, false).await });
    wait_for(|| p.removes.load(Ordering::SeqCst) == 3).await;
    assert_eq!(intent(), "IN_PROGRESS");
    assert_eq!(last_failure().as_deref(), Some("REMOVE_FAILED"));
    p.removed.notify_one();
    cleanup.await.unwrap().unwrap();
    assert_eq!(intent(), "DONE");
    assert_eq!(last_failure(), None);
    assert_eq!(r.progress().allocated, Resources::default());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn scheduled_maintenance_reports_digest_cleans_disk_and_detects_exit() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("running")).await;
    run(&r, create("removed")).await;
    peer.remaining_disk.store(true, Ordering::SeqCst);
    run(&r, target("removed", Kind::Destroy, 2, 1)).await;
    peer.remaining_disk.store(false, Ordering::SeqCst);
    let vm = peer.instances.lock().unwrap()["running"].clone();
    *vm.digest.lock().unwrap() = "sha256:123".into();
    assert!(peer.digests.lock().unwrap().is_empty());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30)).await;
    wait_for(|| !peer.digests.lock().unwrap().is_empty() && r.progress().event_seq == 4).await;
    assert_eq!(peer.digests.lock().unwrap()[0].instance_id, vm.id);
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    vm.status.store(2, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(30)).await;
    wait_for(|| r.progress().event_seq == 5).await;
    tokio::time::resume();
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Exited);
    assert_eq!(
        r.progress().allocated,
        Resources {
            disk_bytes: 8000,
            ..Default::default()
        }
    );
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn earlier_unfinished_create_blocks_later_capacity_confirmation() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let s = r.session();
    p.block.store(true, Ordering::SeqCst);
    submit(&r, &s, vec![create("first")]).await;
    assert_eq!(poll(&r, &s, 1000).await.receipts[0].event_seq, 1);
    wait_for(|| p.starts.load(Ordering::SeqCst) == 1).await;
    p.block.store(false, Ordering::SeqCst);
    let later = run(&r, create("second")).await;
    let prefix = r.0.attach(true, 0).await.unwrap();
    assert_eq!(prefix.len(), 2);
    assert_eq!(p.commit_create(&prefix[0], None), None);
    assert_eq!(p.commit_create(&prefix[1], Some(&later)), None);
    assert_eq!(p.ack.load(Ordering::SeqCst), 0);
    assert!(p.commit.lock().unwrap().is_empty());
    p.release.notify_one();
    let first = poll(&r, &s, 1000).await.results.pop().unwrap();
    assert_eq!(p.commit_create(&prefix[0], Some(&first)), Some(201));
    assert_eq!(p.commit_create(&prefix[1], Some(&later)), Some(201));
    assert_eq!(p.ack.load(Ordering::SeqCst), 2);
    assert_eq!(r.progress().pending_results, 2);
    r.shutdown().await;
}

#[tokio::test]
async fn replay_preserves_unknown_result_fields_on_the_wire() {
    #[derive(prost::Message)]
    struct RawPage {
        #[prost(bytes, repeated, tag = "1")]
        results: Vec<Vec<u8>>,
    }
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let original = run(&r, create("a")).await;
    r.shutdown().await;
    drop(r);
    let mut bytes = original.encode_to_vec();
    // A newer writer appended a varint at tag 100.
    bytes.extend([0xa0, 0x06, 0x01]);
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    db.execute(
        "UPDATE operation SET result_bytes=? WHERE operation_id=?",
        rusqlite::params![bytes, original.operation_id],
    )
    .unwrap();
    drop(db);
    let r = open(cfg(&dir), &p).await;
    let A::ListUnconfirmedResults(page) = call(
        &r.session(),
        Q::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
            runner_process_id: r.process_id().into(),
            cursor: String::new(),
            limit: 1,
        }),
    )
    .await
    else {
        panic!()
    };
    let wire = page.encode_to_vec();
    assert_eq!(RawPage::decode(wire.as_slice()).unwrap().results, [bytes]);
    assert_eq!(
        ListUnconfirmedResultsResponse::decode(wire.as_slice())
            .unwrap()
            .results,
        [original]
    );
    r.shutdown().await;
}

#[tokio::test]
async fn event_gap_never_skips_missing_sequence() {
    for gap in [1, 8, 9] {
        let dir = TempDir::new().unwrap();
        let p = Arc::new(Peer::default());
        let r = open(cfg(&dir), &p).await;
        for n in 1..=9 {
            run(&r, create(&n.to_string())).await;
        }
        r.shutdown().await;
        drop(r);
        let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
        db.execute("DELETE FROM capacity_event WHERE seq=?", [gap])
            .unwrap();
        drop(db);
        let r = open(cfg(&dir), &p).await;
        assert_eq!(r.progress().fault, Some("event_log_gap"));
        let prefix = r.0.attach(true, 0).await.unwrap();
        assert_eq!(prefix.len(), gap - 1);
        assert!(
            prefix
                .iter()
                .enumerate()
                .all(|(n, e)| e.event_seq == n as u64 + 1)
        );
        assert!(
            !r.0.update(
                None,
                Some(CapacityPosition {
                    ledger_epoch: r.progress().ledger_epoch,
                    stream_epoch: r.progress().stream_epoch,
                    acked_seq: 9
                })
            )
            .await
            .unwrap()
        );
        assert_eq!(r.progress().acked_seq, 0);
        assert_eq!(r.progress().pending_results, 9);
        r.shutdown().await;
    }
}

#[tokio::test]
async fn byte_and_age_limits_resume_only_after_the_matching_ack() {
    for events in [true, false] {
        for age in [true, false] {
            let dir = TempDir::new().unwrap();
            let p = Arc::new(Peer::default());
            let mut c = cfg(&dir);
            let budget = if events {
                &mut c.events
            } else {
                &mut c.results
            };
            if age {
                budget.age = Duration::ZERO;
            } else {
                budget.bytes = 1;
            }
            let r = open(c, &p).await;
            let first = run(&r, create("a")).await;
            let position = Some(CapacityPosition {
                ledger_epoch: r.progress().ledger_epoch,
                stream_epoch: r.progress().stream_epoch,
                acked_seq: 1,
            });
            if events {
                confirm(&r, &first).await;
            } else {
                r.0.update(None, position).await.unwrap();
            }
            let s = r.session();
            submit(&r, &s, vec![create("b")]).await;
            assert_eq!(
                poll(&r, &s, 1000).await.receipts[0].reason(),
                Reject::NotAdmitting
            );
            if events {
                r.0.update(None, position).await.unwrap();
            } else {
                confirm(&r, &first).await;
            }
            assert_eq!(
                run(&r, create("b")).await.outcome(),
                ExecutionOutcome::Succeeded
            );
            r.shutdown().await;
        }
    }
}
