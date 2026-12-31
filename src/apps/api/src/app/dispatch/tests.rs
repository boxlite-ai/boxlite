use super::*;
use crate::{
    Access, Boxes, Identity, Settings, VerifiedRunner,
    app::boxes::{Deletion, DrainChange, RemovalChecks, RetirementChecks, RunnerAuthority},
    commerce::{Commerce, PerBoxLimits},
    store::capacity::RECORDED_CHECKS,
};
use cp_contracts::{
    dispatch::{
        AdmissionReceipt, PollRunnerResponse, RegisterRunnerRequest, RunnerRequest, RunnerResponse,
        SubmitOutcome, SubmitResponse, runner_request::Msg as Request,
        runner_response::Msg as Reply,
    },
    redis::{
        Key,
        native::{RunnerInfo, RunnerSnapshot},
    },
};
use cp_database::Database;
use cp_valkey::Valkey;
use prost::Message;
use std::{future::Future, sync::Arc, task::Poll};
use tokio::{
    sync::mpsc,
    time::{Instant, advance, pause},
};
use uuid::Uuid;

type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

tokio::task_local! {
    pub(super) static CAPACITY_WAITS: std::rc::Rc<std::cell::Cell<usize>>;
}

struct UnusedAccess;

#[async_trait::async_trait]
impl Access for UnusedAccess {
    async fn authenticate(&self, _: &str) -> ResultOf<Identity> {
        unreachable!()
    }
    fn authorize(&self, _: &Identity, _: Action) -> ResultOf<()> {
        unreachable!()
    }
    async fn box_limits(&self, _: &str) -> ResultOf<PerBoxLimits> {
        unreachable!()
    }
    async fn verify_runner(&self, _: &RegisterRunnerRequest) -> ResultOf<VerifiedRunner> {
        unreachable!()
    }
    fn authorize_drain(&self, _: &DrainChange) -> ResultOf<()> {
        unreachable!()
    }
    async fn runner_authority(&self, _: &str, _: &str, _: &[u8]) -> ResultOf<RunnerAuthority> {
        unreachable!()
    }
    async fn removal_checks(&self, _: &RunnerAuthority, _: &Deletion) -> ResultOf<RemovalChecks> {
        unreachable!()
    }
    fn verify_retirement(
        &self,
        _: &DrainChange,
        _: &RunnerInfo,
        _: &RunnerSnapshot,
    ) -> ResultOf<RetirementChecks> {
        unreachable!()
    }
}

fn progress(item: OperationSubmission) -> OperationProgress {
    let Some(Payload::Target(target)) = item.payload else {
        panic!("expected Stop")
    };
    let result = ExecutionResult {
        wire_version: 1,
        result_version: 1,
        result_id: "terminal".into(),
        org_id: item.org_id.clone(),
        operation_id: item.operation_id.clone(),
        attempt_no: item.attempt_no,
        box_id: item.box_id,
        box_op_seq: item.box_op_seq,
        runner_id: "runner".into(),
        runner_process_id: "process".into(),
        instance_id: target.instance_id,
        run_epoch: target.run_epoch,
        outcome: ExecutionOutcome::Succeeded as i32,
        released: Some(Resources {
            cpu_milli: 1000,
            mem_mib: 128,
            disk_bytes: 0,
        }),
        ..Default::default()
    };
    OperationProgress {
        receipt: Some(AdmissionReceipt {
            org_id: item.org_id,
            operation_id: item.operation_id,
            attempt_no: item.attempt_no,
            outcome: AdmissionOutcome::Accepted as i32,
            ..Default::default()
        }),
        result: Some(result.encode_to_vec()),
    }
}

struct Fixture {
    boxes: Boxes,
    operation: Operation,
    valkey: Arc<Valkey>,
    commerce: crate::recorder::Server,
}

impl Fixture {
    fn commerce_client(server: &crate::recorder::Server) -> Test<Commerce> {
        Ok(Commerce::new(
            &server.url,
            &server.url,
            Arc::new(|| Ok("loopback".into())),
            Default::default(),
        )?)
    }

    async fn new(interval: Duration, address: std::net::SocketAddr) -> Test<Self> {
        Self::with_runner(interval, address, "runner").await
    }
    async fn with_runner(
        interval: Duration,
        address: std::net::SocketAddr,
        runner: &str,
    ) -> Test<Self> {
        // Use the same explicit, loopback-only service contract as the store tests.
        let database_url = std::env::var("CP_DATABASE_URL")?;
        let valkey_url = std::env::var("CP_VALKEY_URL")?;
        for raw in [&database_url, &valkey_url] {
            let url = url::Url::parse(raw)?;
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert!(url.port().is_some());
        }
        let db = Database::connect(&database_url, &Default::default()).await?;
        let valkey = Arc::new(Valkey::connect(&valkey_url, &Default::default()).await?);
        // The background usage worker can acquire a claim even before the
        // first Create. Only its internal calls are expected in these tests.
        let commerce = crate::recorder::Server::start(|request| {
            use crate::recorder::reply;
            match request.uri().path() {
                "/internal/billing-states" => reply(200, "[]"),
                "/internal/usage-events" | "/internal/allocation-snapshot" => reply(200, "{}"),
                path => panic!("unexpected Commerce request to {path}"),
            }
        })
        .await;
        let cfg = Settings {
            environment: Uuid::new_v4().simple().to_string(),
            capacity_poll_interval: interval,
            // These tests freeze time while waiting for the local clients.
            capacity_coalesce_window: Duration::ZERO,
            ..Default::default()
        };
        let boxes = Boxes::with_workers(
            cfg,
            Uuid::new_v4(),
            db,
            valkey.clone(),
            |_| Arc::new(UnusedAccess),
            Self::commerce_client(&commerce)?,
            crate::worker::Background::with_test_clock(),
        )?;
        let env = &boxes.test_core().cfg.environment;
        let reg = Key::Registration(runner).name(env)?;
        let ledger = Key::Ledger(runner).name(env)?;
        valkey.eval(
            "redis.call('hset',KEYS[1],'runner_id',ARGV[3],'region_id','local',
             'runner_process_id','process','stream_epoch','1','rpc_addr',ARGV[1],
             'control_rev','1','draining','0','retiring','0','route_until_ms',ARGV[2])
             redis.call('hset',KEYS[2],'runner_id',ARGV[3],'region_id','local',
             'runner_process_id','process','ledger_epoch','1','stream_epoch','1','applied_through','0')
             redis.call('sadd',KEYS[3],'process')
             return 1",
            &[&reg, &ledger, &format!("{reg}:processes")],
            &[&address.to_string(), &(now() + 60_000).to_string(),runner],
        ).await?;
        let operation = Operation {
            org: Uuid::new_v4().to_string(),
            id: Uuid::new_v4().simple().to_string(),
            hash: "input".into(),
            pod: Uuid::new_v4().to_string(),
            box_id: "0123456789ab".into(),
            action: Action::Stop,
            rev: 0,
            phase: Phase::Waiting,
            deadline: now() + 60_000,
            queue_deadline: now() + 60_000,
            round_id: 0,
            attempt: 0,
            target: None,
            amount: cp_contracts::types::Resources {
                cpu_milli: 1000,
                memory_mib: 128,
                disk_bytes: 0,
            },
            required_caps: vec![],
            creation: String::new(),
            owner: 1,
            runner: runner.into(),
            box_op_seq: 2,
            instance: "instance".into(),
            epoch: 1,
            body: serde_json::json!({}),
            status: 0,
            result_version: 0,
            keyed: false,
            quota_hold_id: None,
            denial: None,
            recovery: None,
            cleanup_alerted_at: None,
        };
        Ok(Self {
            boxes,
            operation,
            valkey,
            commerce,
        })
    }

    async fn bind(&mut self) -> Test<Host> {
        let Placement::Bound(host) = self
            .boxes
            .test_core()
            .scheduler
            .bind(&mut self.operation)
            .await?
        else {
            panic!("fixture must bind through the real scheduler");
        };
        Ok(host)
    }

    async fn record_release(&self) -> Test {
        let hold = Key::Hold("runner", &self.operation.id, self.operation.attempt)
            .name(&self.boxes.test_core().cfg.environment)?;
        self.valkey
            .eval(
                "redis.call('hset',KEYS[1],'released_cpu','1000','released_mem','128') return 1",
                &[&hold],
                &[],
            )
            .await?;
        Ok(())
    }
}

// Keep the current-thread runtime runnable during real socket I/O, so Tokio
// cannot auto-advance the paused clock to an unrelated background timer.
async fn fixed_time<F: Future>(future: F) -> F::Output {
    let started = std::time::Instant::now();
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(result) = futures::poll!(&mut future) {
            return result;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "future did not complete at fixed virtual time within 10 seconds of real time"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn account_polls_at_configured_interval() -> Test {
    let interval = Duration::from_millis(137);
    let mut f = Fixture::new(interval, "127.0.0.1:9000".parse()?).await?;
    let host = f.bind().await?;
    let delivered = progress(f.operation.submit(None, String::new())?);
    let (send, mut checks) = mpsc::unbounded_channel();
    pause();
    let start = Instant::now();
    let mut account = pin!(
        RECORDED_CHECKS.scope(
            send,
            f.boxes
                .test_core()
                .account(&f.operation, &host, delivered, None, true)
        )
    );
    fixed_time(async {
        tokio::select! {
            result = &mut account => panic!("account ended before waiting: {result:?}"),
            check = checks.recv() => assert_eq!(check, Some((start, 0))),
        }
    })
    .await;
    fixed_time(f.record_release()).await?;
    advance(interval - Duration::from_millis(1)).await;
    assert!(
        futures::poll!(&mut account).is_pending(),
        "polled before configured interval"
    );
    assert!(checks.try_recv().is_err());
    // Tokio rounds timer deadlines to milliseconds. Cross the boundary by one
    // tick while keeping every assertion on virtual, rather than wall, time.
    advance(Duration::from_millis(2)).await;
    let result = fixed_time(&mut account).await?;
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(
        checks.try_recv()?,
        (start + interval + Duration::from_millis(1), 1)
    );
    assert!(checks.try_recv().is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn account_without_wait_does_not_sleep() -> Test {
    let mut f = Fixture::new(Duration::from_secs(60), "127.0.0.1:9000".parse()?).await?;
    let host = f.bind().await?;
    let delivered = progress(f.operation.submit(None, String::new())?);
    let (send, mut checks) = mpsc::unbounded_channel();
    pause();
    let start = Instant::now();
    let mut account = pin!(
        RECORDED_CHECKS.scope(
            send,
            f.boxes
                .test_core()
                .account(&f.operation, &host, delivered, None, false)
        )
    );
    let result = loop {
        if let Poll::Ready(result) = futures::poll!(&mut account) {
            break result;
        }
        assert!(
            checks.try_recv().is_err(),
            "wait=false slept after its capacity check"
        );
        tokio::task::yield_now().await;
    };
    assert_eq!(result.unwrap_err().code, UNKNOWN.code);
    assert_eq!(Instant::now(), start);
    assert_eq!(checks.try_recv()?, (start, 0));
    assert!(checks.try_recv().is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL and CP_VALKEY_URL"]
async fn execute_deadline_ends_capacity_wait_before_next_poll() -> Test {
    let listener = cp_rpc::Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), || {
        let inbox = tokio::sync::watch::Sender::new(Vec::new());
        move |request: RunnerRequest| {
            let inbox = inbox.clone();
            async move {
                let reply = match request.msg.unwrap() {
                    Request::Submit(r) => {
                        let outcomes = r
                            .items
                            .into_iter()
                            .map(|item| {
                                inbox.send_modify(|q| q.push(progress(item)));
                                SubmitOutcome::Queued as i32
                            })
                            .collect();
                        Reply::Submit(SubmitResponse {
                            runner_process_id: r.target_runner_process_id,
                            outcomes,
                        })
                    }
                    Request::PollRunner(_) => {
                        let progress = inbox.send_replace(Vec::new());
                        Reply::PollRunner(PollRunnerResponse {
                            receipts: progress.iter().filter_map(|p| p.receipt.clone()).collect(),
                            results: progress
                                .iter()
                                .map(|p| p.decode_result().unwrap().unwrap())
                                .collect(),
                            ..Default::default()
                        })
                    }
                    _ => unreachable!(),
                };
                Ok(RunnerResponse { msg: Some(reply) })
            }
        }
    })
    .await?;
    let mut f = Fixture::new(Duration::from_secs(60), listener.addr()).await?;
    f.operation.deadline = now() + 5_000;
    let (send, mut checks) = mpsc::unbounded_channel();
    pause();
    let start = Instant::now();
    {
        let waits = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut execute = pin!(
            CAPACITY_WAITS.scope(
                waits.clone(),
                RECORDED_CHECKS.scope(
                    send,
                    f.boxes
                        .test_core()
                        .execute(&mut f.operation, None, String::new())
                )
            )
        );
        fixed_time(async {
            tokio::select! {
                result = &mut execute => panic!("execute must reach capacity wait: {result:?}"),
                check = checks.recv() => assert_eq!(check, Some((start, 0))),
            }
        })
        .await;
        assert_eq!(waits.get(), 1, "execute must enter the real capacity sleep");
        // The poll interval is 60 seconds, but the actual execute budget is at
        // most five seconds. No wall-clock wait or replacement timeout is used.
        advance(Duration::from_millis(5_001)).await;
        let result = fixed_time(&mut execute).await;
        assert_eq!(result.unwrap_err().code, UNKNOWN.code);
        assert_eq!(Instant::now(), start + Duration::from_millis(5_001));
        assert!(
            checks.try_recv().is_err(),
            "deadline must precede the second capacity check"
        );
        assert_eq!(waits.get(), 1);
    }
    assert_eq!(f.operation.phase, Phase::Uncertain);
    assert_eq!(
        f.boxes
            .test_calls
            .submit
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    tokio::time::resume();
    listener.shutdown().await?;
    Ok(())
}

mod capacity;
