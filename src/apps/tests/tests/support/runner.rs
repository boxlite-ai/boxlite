//! In-memory runtime for the ordinary suite and fixed samples for both runtimes.
//! Registration, TCP, admission, SQLite and capacity reporting use cp-runner.
use boxlite_rest::BoxOptions;
use boxlite_rest::litebox::{RunControl, RunEvent, RunExecution, RunMode, RunOutput, RunSession};
use cp_runner::next::{
    Evidence, HostSample, Instance, InstanceRuntime, Launch, Load, Observation, RuntimeError,
    SampleSource,
};
use futures::future::BoxFuture;
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::sync::{mpsc, oneshot, watch};

type Reply<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;

fn image() -> boxlite_rest::ResolvedImage {
    boxlite_rest::ResolvedImage {
        manifest_digest: format!("sha256:{}", "a".repeat(64)),
        total_layer_size: 1234,
    }
}

#[derive(Clone)]
struct MockInstance {
    hide_image: Arc<AtomicBool>,
    id: String,
    state: Arc<AtomicU8>,
    epoch: Arc<AtomicU64>,
    starts: Arc<AtomicUsize>,
    fail_start_once: Arc<AtomicBool>,
    executions: Arc<AtomicUsize>,
    exec_failure: Arc<std::sync::Mutex<Option<boxlite_rest::BoxliteError>>>,
    exec_diagnostic: Arc<std::sync::Mutex<Option<String>>>,
    blocked: watch::Receiver<bool>,
    lose_stop_observation: Arc<AtomicBool>,
}

impl RunControl for MockInstance {
    fn open_output(&self) -> BoxFuture<'_, boxlite_rest::BoxliteResult<()>> {
        unreachable!()
    }
    fn signal(&self, _: i32) -> BoxFuture<'_, boxlite_rest::BoxliteResult<()>> {
        Box::pin(async { Err(boxlite_rest::BoxliteError::Unsupported("signal".into())) })
    }
    fn resize(&self, _: u32, _: u32) -> BoxFuture<'_, boxlite_rest::BoxliteResult<()>> {
        Box::pin(async { Err(boxlite_rest::BoxliteError::Unsupported("resize".into())) })
    }
}

impl MockInstance {
    fn boot_image(&self) -> boxlite_rest::ResolvedImage {
        let mut resolved = image();
        if self.hide_image.load(Ordering::Acquire) {
            resolved.manifest_digest.clear();
        }
        resolved
    }
}

impl Instance for MockInstance {
    fn run(
        &self,
        epoch: u64,
        command: boxlite_rest::BoxCommand,
        mode: RunMode,
        until: tokio::time::Instant,
    ) -> BoxFuture<'_, RunExecution<RunOutput>> {
        Box::pin(async move {
            if let RunMode::Capture(limit) = mode {
                return self
                    .exec(epoch, command, limit, until)
                    .await
                    .map(RunOutput::Captured);
            }
            assert_eq!(self.epoch.load(Ordering::Acquire), epoch);
            assert_eq!(self.state.load(Ordering::Acquire), 1);
            let index = self.executions.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("exec-{index}");
            let (input, rx) = mpsc::channel(4);
            let events = futures::stream::unfold(rx, |mut rx| async move {
                let event = match rx.recv().await? {
                    Some(bytes) => RunEvent::Stdout(bytes),
                    None => RunEvent::Exit(7),
                };
                Some((Ok(event), rx))
            });
            let error = self.exec_failure.lock().unwrap().take();
            let result = match error {
                Some(error) => Err(error),
                None => Ok(RunOutput::Started(RunSession {
                    info: boxlite_rest::ExecutionInfo {
                        execution_id: id.clone(),
                        argv: vec!["cat".into()],
                        started_at: 1,
                        tty: false,
                        is_main_session: false,
                    },
                    input,
                    control: Arc::new(self.clone()),
                    events: Box::pin(events),
                })),
            };
            RunExecution {
                submitted: result.is_ok(),
                id: result.is_ok().then_some(id),
                timed_out: false,
                result,
            }
        })
    }
    fn exec(
        &self,
        epoch: u64,
        _: boxlite_rest::BoxCommand,
        limit: usize,
        _: tokio::time::Instant,
    ) -> BoxFuture<'_, boxlite_rest::litebox::RunExecution> {
        Box::pin(async move {
            assert_eq!(self.epoch.load(Ordering::Acquire), epoch);
            assert_eq!(self.state.load(Ordering::Acquire), 1);
            let index = self.executions.fetch_add(1, Ordering::SeqCst) + 1;
            let mut blocked = self.blocked.clone();
            blocked.wait_for(|b| !*b).await.unwrap();
            if let Some(error) = self.exec_failure.lock().unwrap().take() {
                return boxlite_rest::litebox::RunExecution {
                    submitted: false,
                    id: None,
                    timed_out: false,
                    result: Err(error),
                };
            }
            boxlite_rest::litebox::RunExecution {
                submitted: true,
                id: Some(format!("exec-{index}")),
                timed_out: false,
                result: Ok(boxlite_rest::SyncExecResult {
                    exit_code: 7,
                    stdout: if limit > 1 << 20 {
                        "a".repeat(limit)
                    } else {
                        format!("{epoch}:{index}")
                    },
                    stderr: "diagnostic\n\"\\\0".into(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    error_message: self.exec_diagnostic.lock().unwrap().take(),
                }),
            }
        })
    }

    fn id(&self) -> String {
        self.id.clone()
    }

    fn info(&self) -> Reply<'_, Observation> {
        Box::pin(async {
            if self.state.load(Ordering::Acquire) == 2
                && self.lose_stop_observation.swap(false, Ordering::Relaxed)
            {
                return Err(RuntimeError::Unknown);
            }
            Ok(match self.state.load(Ordering::Acquire) {
                0 => Observation::Configured,
                1 => Observation::Running(self.boot_image()),
                _ => Observation::Stopped,
            })
        })
    }

    fn launch_info(&self, epoch: u64) -> Reply<'_, Launch> {
        Box::pin(async move {
            let seen = self.epoch.load(Ordering::Acquire);
            Ok(match self.state.load(Ordering::Acquire) {
                0 | 2 if seen < epoch => Launch::Unattempted,
                1 if seen == epoch => Launch::Started(self.boot_image()),
                2 if seen == epoch => Launch::Exited(self.boot_image()),
                _ => Launch::Unknown,
            })
        })
    }

    fn start(&self, epoch: u64) -> Reply<'_, ()> {
        Box::pin(async move {
            self.starts.fetch_add(1, Ordering::Relaxed);
            if self.fail_start_once.swap(false, Ordering::Relaxed) {
                return Err(RuntimeError::InvalidInput);
            }
            let mut blocked = self.blocked.clone();
            blocked
                .wait_for(|b| !*b)
                .await
                .map_err(|_| RuntimeError::Unknown)?;
            self.epoch.store(epoch, Ordering::Release);
            self.state.store(1, Ordering::Release);
            Ok(())
        })
    }

    fn stop(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.state.store(2, Ordering::Release);
            Ok(())
        })
    }
}

enum Request {
    Create,
    Get,
    Remove,
}
type Command = (
    Request,
    String,
    oneshot::Sender<(Option<MockInstance>, bool)>,
);

pub struct MockRuntime {
    pub hide_image: Arc<AtomicBool>,
    pub images: std::sync::Mutex<Vec<String>>,
    tx: mpsc::Sender<Command>,
    pub blocked: watch::Sender<bool>,
    pub reject: AtomicBool,
    pub fail_remove_once: AtomicBool,
    pub miss_handle_once: AtomicBool,
    pub stall_handle_once: AtomicBool,
    pub fail_start_once: Arc<AtomicBool>,
    pub lose_stop_observation: Arc<AtomicBool>,
    pub starts: Arc<AtomicUsize>,
    pub executions: Arc<AtomicUsize>,
    pub exec_failure: Arc<std::sync::Mutex<Option<boxlite_rest::BoxliteError>>>,
    pub exec_diagnostic: Arc<std::sync::Mutex<Option<String>>>,
}

impl MockRuntime {
    pub fn new() -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<Command>(32);
        let (blocked, gate) = watch::channel(false);
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        let fail_start_once = Arc::new(AtomicBool::new(false));
        let fail_start = fail_start_once.clone();
        let executions = Arc::new(AtomicUsize::new(0));
        let executed = executions.clone();
        let exec_failure = Arc::new(std::sync::Mutex::new(None));
        let failure = exec_failure.clone();
        let exec_diagnostic = Arc::new(std::sync::Mutex::new(None));
        let diagnostic = exec_diagnostic.clone();
        let lose_stop_observation = Arc::new(AtomicBool::new(false));
        let loss = lose_stop_observation.clone();
        let hide_image = Arc::new(AtomicBool::new(false));
        let hide = hide_image.clone();
        tokio::spawn(async move {
            let mut guests = HashMap::new();
            while let Some((request, id, reply)) = rx.recv().await {
                let new = !guests.contains_key(&id);
                let guest = match request {
                    Request::Create => Some(
                        guests
                            .entry(id.clone())
                            .or_insert_with(|| MockInstance {
                                hide_image: hide.clone(),
                                id,
                                state: Arc::new(AtomicU8::new(0)),
                                epoch: Arc::new(AtomicU64::new(0)),
                                starts: count.clone(),
                                fail_start_once: fail_start.clone(),
                                executions: executed.clone(),
                                exec_failure: failure.clone(),
                                exec_diagnostic: diagnostic.clone(),
                                blocked: gate.clone(),
                                lose_stop_observation: loss.clone(),
                            })
                            .clone(),
                    ),
                    Request::Get => guests.get(&id).cloned(),
                    Request::Remove => guests.remove(&id),
                };
                let _ = reply.send((guest, new));
            }
        });
        Arc::new(Self {
            hide_image,
            images: Default::default(),
            tx,
            blocked,
            starts,
            executions,
            exec_failure,
            exec_diagnostic,
            reject: AtomicBool::new(false),
            fail_remove_once: AtomicBool::new(false),
            miss_handle_once: AtomicBool::new(false),
            stall_handle_once: AtomicBool::new(false),
            fail_start_once,
            lose_stop_observation,
        })
    }

    async fn send(
        &self,
        request: Request,
        id: String,
    ) -> Result<(Option<MockInstance>, bool), RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((request, id, tx))
            .await
            .map_err(|_| RuntimeError::Unknown)?;
        rx.await.map_err(|_| RuntimeError::Unknown)
    }
}

impl InstanceRuntime for MockRuntime {
    fn mint_id(&self, name: &str) -> String {
        format!("vm-{name}")
    }
    fn create(
        &self,
        id: String,
        name: String,
        options: BoxOptions,
    ) -> Reply<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            if self.reject.load(Ordering::Relaxed) {
                let mut gate = self.blocked.subscribe();
                gate.wait_for(|blocked| !*blocked)
                    .await
                    .map_err(|_| RuntimeError::Unknown)?;
                return Err(RuntimeError::InvalidInput);
            }
            if !options.detach || options.cpus.is_none() || options.memory_mib.is_none() {
                return Err(RuntimeError::InvalidInput);
            }
            assert_eq!(id, self.mint_id(&name));
            if let boxlite_rest::RootfsSpec::Image(reference) = options.rootfs {
                self.images.lock().unwrap().push(reference);
            }
            let (guest, new) = self.send(Request::Create, id).await?;
            Ok((Box::new(guest.unwrap()) as Box<dyn Instance>, new))
        })
    }
    fn remove_orphan(&self, id: String) -> Reply<'_, ()> {
        self.remove(id)
    }
    fn get(&self, id: String, by_name: bool) -> Reply<'_, Box<dyn Instance>> {
        Box::pin(async move {
            if !by_name && self.miss_handle_once.swap(false, Ordering::Relaxed) {
                return Err(RuntimeError::Missing);
            }
            if !by_name && self.stall_handle_once.swap(false, Ordering::Relaxed) {
                return std::future::pending().await;
            }
            let key = if by_name { self.mint_id(&id) } else { id };
            let guest = self
                .send(Request::Get, key)
                .await?
                .0
                .ok_or(RuntimeError::Missing)?;
            Ok(Box::new(guest) as Box<dyn Instance>)
        })
    }
    fn remove(&self, id: String) -> Reply<'_, ()> {
        Box::pin(async move {
            if self.fail_remove_once.swap(false, Ordering::Relaxed) {
                return Err(RuntimeError::Unknown);
            }
            self.send(Request::Remove, id).await?;
            Ok(())
        })
    }
    fn evidence(&self, id: String) -> Reply<'_, Evidence> {
        Box::pin(async move {
            let instance = self.send(Request::Get, id).await?.0;
            Ok(Evidence {
                empty: instance
                    .as_ref()
                    .is_none_or(|g| g.state.load(Ordering::Acquire) != 1),
                directory_gone: instance.is_none(),
            })
        })
    }
    fn sweep(&self, _: Vec<String>) -> Reply<'_, usize> {
        Box::pin(async { Ok(0) })
    }
}

pub struct Sample(pub cp_contracts::dispatch::Resources);
impl SampleSource for Sample {
    fn load(&self) -> BoxFuture<'_, io::Result<Option<Load>>> {
        Box::pin(async move {
            Ok(Some(Load {
                cpu_milli: self.0.cpu_milli,
                memory_mib: self.0.mem_mib,
                usage_cpu_milli: self.0.cpu_milli / 10,
                usage_mem_mib: self.0.mem_mib * 15 / 100,
                cpu_util_pct: 10,
                mem_util_pct: 15,
            }))
        })
    }
    fn read(&self, _: Load) -> BoxFuture<'_, io::Result<HostSample>> {
        Box::pin(async move {
            Ok(HostSample {
                host_overhead_cpu_milli: 500,
                host_overhead_mem_mib: 512,
                cpu_load_avg: 250,
                disk_used_bytes: 2 << 30,
                disk_total_bytes: self.0.disk_bytes,
                ..Default::default()
            })
        })
    }
}
