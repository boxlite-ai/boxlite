//! Exercise both sockets from the API side. The same client drives the
//! in-memory VM and the host Runtime with its external native shim.
use super::*;
use cp_rpc::DispatchClient;

mod exec;
mod scenarios;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Probe {
    Disk,
    Denied,
    Ordinary,
    Nested,
}

fn lifecycle_create(name: &str, probe: Probe) -> (OperationSubmission, boxlite::BoxOptions) {
    let mut op = create(name);
    op.reserved.as_mut().unwrap().disk_bytes = 10 << 30;
    let Some(Payload::Create(input)) = &mut op.payload else {
        unreachable!()
    };
    let mut spec: boxlite::BoxOptions = serde_json::from_slice(&input.runtime_spec).unwrap();
    spec.disk_size_gb = Some(10);
    if probe != Probe::Disk {
        use boxlite::runtime::options::{NetworkSpec, RootfsSpec};
        spec.rootfs = RootfsSpec::RootfsPath(std::env::var("NESTED_BUNDLE").unwrap());
        spec.network = NetworkSpec::Disabled;
        spec.advanced.nested_virtualization = probe != Probe::Ordinary;
    }
    input.runtime_spec = serde_json::to_vec(&spec).unwrap();
    (op, spec)
}

async fn guest_boot(
    engine: &boxlite::BoxliteRuntime,
    result: &ExecutionResult,
    first_boot: Option<uuid::Uuid>,
    probe: Probe,
) -> Option<uuid::Uuid> {
    let bx = engine.get(&result.instance_id).await.unwrap().unwrap();
    let (info, launch) = bx.local_launch_info().unwrap();
    assert_eq!(info.id.as_str(), result.instance_id);
    assert_eq!(info.status, boxlite::BoxStatus::Running);
    assert_eq!(
        launch,
        Some(boxlite::litebox::RunnerLaunch::Started(result.run_epoch))
    );

    if probe != Probe::Disk {
        let mode = if probe == Probe::Nested { "on" } else { "off" };
        let output = bx
            .exec_sync(boxlite::BoxCommand::new("/probe").args([mode]))
            .await
            .unwrap();
        println!("{probe:?} epoch {}: {}", result.run_epoch, output.stdout);
        assert_eq!(output.exit_code, 0, "{output:?}");
        if probe == Probe::Nested {
            assert!(output.stdout.contains("KVM_RUN exit=5"), "{output:?}");
            let child = bx
                .exec_sync(boxlite::BoxCommand::new("/child"))
                .await
                .unwrap();
            assert_eq!(child.exit_code, 0, "{child:?}");
            assert!(
                child.stdout.contains("BOXLITE_L2_LINUX_READY cpus=2"),
                "{child:?}"
            );
            println!("{}", child.stdout);
        }
        return None;
    }

    // Only the first guest writes the marker. The second must read it from disk.
    let script = if first_boot.is_none() {
        "cat /proc/sys/kernel/random/boot_id > /root/runner-boot-id && sync && cat /root/runner-boot-id"
    } else {
        "cat /root/runner-boot-id /proc/sys/kernel/random/boot_id"
    };
    let output = bx
        .exec_sync(boxlite::BoxCommand::new("sh").args(["-ec", script]))
        .await
        .expect("execute boot probe in the running guest");
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert!(!output.stdout_truncated);
    let mut lines = output.stdout.lines();
    let mut read_id = || uuid::Uuid::try_parse(lines.next().expect("missing boot ID")).unwrap();
    let saved = read_id();
    let current = if let Some(first) = first_boot {
        assert_eq!(saved, first, "guest disk lost the first boot ID");
        let current = read_id();
        assert_ne!(current, first, "Start did not boot a new kernel");
        current
    } else {
        saved
    };
    assert!(lines.next().is_none());
    println!(
        "Guest epoch {}: saved={saved}, current={current}",
        result.run_epoch
    );
    Some(current)
}

struct ApiMock {
    client: DispatchClient<RunnerRequest>,
    peer: Arc<Peer>,
    registration: RegisterRunnerRequest,
}

impl ApiMock {
    fn process(&self) -> String {
        self.registration.runner_process_id.clone()
    }

    async fn rpc(&self, msg: Q) -> A {
        self.client
            .call(RunnerRequest { msg: Some(msg) })
            .await
            .unwrap()
            .msg
            .unwrap()
    }

    async fn poll(&self, position: Option<CapacityPosition>) -> PollRunnerResponse {
        let A::PollRunner(page) = self
            .rpc(Q::PollRunner(PollRunnerRequest {
                runner_process_id: self.process(),
                wait_ms: if position.is_some() { 0 } else { 1000 },
                ledger_epoch: position.map_or(REGISTERED_LEDGER, |p| p.ledger_epoch),
                position,
                ..Default::default()
            }))
            .await
        else {
            panic!("expected poll response")
        };
        page
    }

    async fn queue(&self, op: OperationSubmission) {
        let A::Submit(reply) = self
            .rpc(Q::Submit(SubmitRequest {
                target_runner_process_id: self.process(),
                items: vec![op],
                ..Default::default()
            }))
            .await
        else {
            panic!("expected submit response")
        };
        assert_eq!(reply.outcomes, [SubmitOutcome::Queued as i32]);
    }

    async fn submit_and_wait(
        &self,
        op: &OperationSubmission,
        seq: u64,
    ) -> (ExecutionResult, Option<CapacityEvent>) {
        self.queue(op.clone()).await;
        let occupy = matches!(op.kind(), Kind::Create | Kind::Start);
        let mut accepted = false;
        let mut event = None;
        loop {
            let page = self.poll(None).await;
            for receipt in page.receipts {
                assert_eq!(receipt.operation_id, op.operation_id);
                assert_eq!(receipt.outcome(), AdmissionOutcome::Accepted, "{receipt:?}");
                assert_eq!(receipt.event_seq, if occupy { seq } else { 0 });
                assert!(!accepted);
                accepted = true;
            }
            if let Some(e) = page
                .capacity_events
                .into_iter()
                .find(|e| e.event_seq == seq)
            {
                event = Some(e);
            }
            if let Some(result) = page.results.into_iter().next() {
                assert!(accepted);
                assert_eq!(result.operation_id, op.operation_id);
                assert_eq!(result.runner_process_id, self.process());
                return (result, event);
            }
        }
    }

    async fn execute(&self, op: OperationSubmission, expected: Resources) -> ExecutionResult {
        let seq = self.peer.ack.load(Ordering::SeqCst) + 1;
        let occupy = matches!(op.kind(), Kind::Create | Kind::Start);
        let (result, event) = self.submit_and_wait(&op, seq).await;
        assert_eq!(result.outcome(), ExecutionOutcome::Succeeded, "{result:?}");
        assert_eq!(result.released, (!occupy).then_some(expected));
        // A quick restart can land inside the attach cooldown. In that
        // case the API receives the event on the reporting connection.
        let event = match event {
            Some(event) => event,
            None => timeout(Duration::from_secs(4), async {
                loop {
                    if let Some(e) = self
                        .peer
                        .reports
                        .lock()
                        .unwrap()
                        .iter()
                        .flat_map(|r| &r.events)
                        .find(|e| e.event_seq == seq)
                        .cloned()
                    {
                        break e;
                    }
                    self.peer.reported.notified().await;
                }
            })
            .await
            .expect("missing capacity report"),
        };
        assert_eq!(event.operation_id, result.operation_id);
        assert_eq!(event.stream_epoch, self.registration.stream_epoch);
        assert_eq!(event.resources, Some(expected));
        assert_eq!(
            event.kind(),
            if occupy {
                CapacityEventKind::Occupy
            } else {
                CapacityEventKind::Release
            }
        );
        if op.kind() == Kind::Create {
            assert_eq!(self.peer.commit_create(&event, Some(&result)), Some(201));
        } else {
            self.peer.ack.store(seq, Ordering::SeqCst);
        }
        self.ack(seq).await;
        self.confirm_result(&result).await;
        result
    }

    async fn check_inventory(
        &self,
        result: &ExecutionResult,
        state: Option<InstanceState>,
        amount: Resources,
    ) {
        let A::ListInstances(page) = self
            .rpc(Q::ListInstances(ListInstancesRequest {
                runner_process_id: self.process(),
                limit: 10,
                ..Default::default()
            }))
            .await
        else {
            panic!("expected inventory")
        };
        assert_eq!(page.entries.len(), usize::from(state.is_some()));
        if let Some(state) = state {
            let entry = &page.entries[0];
            assert_eq!(entry.instance_id, result.instance_id);
            assert_eq!(entry.run_epoch, result.run_epoch);
            assert_eq!(entry.state(), state);
            assert_eq!(entry.allocated, Some(amount));
        }
    }

    async fn lifecycle(
        &self,
        home: &std::path::Path,
        engine: Option<&boxlite::BoxliteRuntime>,
        probe: Probe,
    ) {
        let (mut op, _) = lifecycle_create("lifecycle", probe);
        if engine.is_some() && probe == Probe::Disk {
            op.traceparent = "00-00000000000000000000000000000001-0000000000000001-01".into();
        }
        let all = op.reserved.unwrap();
        if probe == Probe::Denied {
            // Omit required_caps so the request reaches Runtime's own policy check.
            let (result, _) = self.submit_and_wait(&op, 1).await;
            assert_eq!(result.outcome(), ExecutionOutcome::Failed, "{result:?}");
            assert_eq!(result.error_code, "CREATE_FAILED");
            assert_eq!(result.released, Some(all));
            self.check_inventory(&result, None, Resources::default())
                .await;
            assert!(engine.unwrap().get("lifecycle").await.unwrap().is_none());
            self.ack(2).await;
            self.confirm_result(&result).await;
            println!("Unauthorized nested Create rejected; reservation released");
            return;
        }
        let first = self.execute(op, all).await;
        assert_eq!(first.run_epoch, 1);
        assert!(!first.instance_id.is_empty());
        self.check_inventory(&first, Some(InstanceState::Started), all)
            .await;
        if probe == Probe::Disk {
            self.exec_checks(&first, engine.is_some()).await;
        }
        let first_boot = match engine {
            Some(engine) => guest_boot(engine, &first, None, probe).await,
            None => None,
        };
        let compute = Resources {
            disk_bytes: 0,
            ..all
        };
        let disk = Resources {
            disk_bytes: all.disk_bytes,
            ..Default::default()
        };
        for (kind, box_op_seq, epoch, resources, state, allocated) in [
            (
                Kind::Stop,
                2,
                1,
                compute,
                Some(InstanceState::Stopped),
                disk,
            ),
            (
                Kind::Start,
                3,
                1,
                compute,
                Some(InstanceState::Started),
                all,
            ),
            (Kind::Destroy, 4, 2, all, None, Resources::default()),
        ] {
            let mut op = target(&first.box_id, kind, box_op_seq, epoch);
            op.payload = Some(Payload::Target(InstanceTarget {
                instance_id: first.instance_id.clone(),
                run_epoch: epoch,
            }));
            let result = self.execute(op, resources).await;
            assert_eq!(result.instance_id, first.instance_id);
            assert_eq!(result.run_epoch, if kind == Kind::Stop { 1 } else { 2 });
            self.check_inventory(&result, state, allocated).await;
            if probe == Probe::Disk {
                self.stale_exec(&first, &result, kind, engine.is_some())
                    .await;
            }
            if let Some(engine) = engine {
                let path = home.join("boxes").join(&first.instance_id);
                if kind == Kind::Stop {
                    use tokio::io::AsyncReadExt;
                    let layout = boxlite::runtime::layout::BoxFilesystemLayout::new(
                        path,
                        Default::default(),
                        false,
                    );
                    let mut file = tokio::fs::File::open(layout.disk_path()).await.unwrap();
                    let mut header = [0; 8];
                    file.read_exact(&mut header).await.unwrap();
                    assert_eq!(&header, b"QFI\xfb\x00\x00\x00\x03");
                } else if kind == Kind::Start {
                    guest_boot(engine, &result, first_boot, probe).await;
                } else if kind == Kind::Destroy {
                    assert!(!tokio::fs::try_exists(path).await.unwrap());
                }
            }
        }
        let A::ListUnconfirmedResults(page) = self
            .rpc(Q::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
                runner_process_id: self.process(),
                limit: 10,
                ..Default::default()
            }))
            .await
        else {
            panic!("expected result page")
        };
        assert!(page.results.is_empty());
    }
}

async fn exercise(
    dir: &TempDir,
    peer: Arc<Peer>,
    native: Option<(PathBuf, PathBuf)>,
    probe: Probe,
) {
    let api = serve_api(peer.clone()).await;
    let client = DispatchClient::new(api.addr(), Default::default()).unwrap();
    let mut config = cfg(dir);
    if probe != Probe::Disk {
        config.host.nested_virtualization_enabled = true;
        config.registration.capabilities = vec!["kvm".into(), "nested-virtualization-extra".into()];
        if probe != Probe::Denied {
            config
                .registration
                .capabilities
                .push("nested-virtualization".into());
        }
    }
    config.report_interval = Duration::from_millis(100);
    let home = dir.path().join("runtime");
    let native = native.map(|(groups, kernel)| {
        LocalRuntime::open_for_runner(&config, home.clone(), groups, kernel)
    });
    let real = native.is_some();
    let mut engine = None;
    let runtime = async {
        let rt: Arc<dyn InstanceRuntime> = match native {
            None => Arc::new(Runtime(peer.clone())),
            Some(local) => {
                let local = local.await?;
                engine = Some(local.test_engine().clone());
                Arc::new(local)
            }
        };
        Ok(rt)
    };
    let runner = Runner::register(
        config,
        runtime,
        Arc::new(client),
        peer.clone(),
        peer.clone(),
    )
    .await
    .unwrap();
    let server = runner.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
    runner.recover().await.unwrap();
    let registration = peer.registrations.lock().unwrap()[0].clone();
    let mock = ApiMock {
        client: DispatchClient::new(server.addr(), Default::default()).unwrap(),
        peer,
        registration,
    };
    // A failed assertion must not leave a detached VM running on the host.
    use futures::FutureExt;
    let limit = Duration::from_secs(if real { 600 } else { 10 });
    let result = std::panic::AssertUnwindSafe(async {
        timeout(limit, mock.lifecycle(&home, engine.as_ref(), probe))
            .await
            .expect("lifecycle timed out");
    })
    .catch_unwind()
    .await;
    runner.shutdown().await;
    server.shutdown().await.unwrap();
    api.shutdown().await.unwrap();
    if real
        && result.is_err()
        && let Ok(vm) = runner.0.runtime.get("lifecycle".into(), true).await
    {
        let id = vm.id();
        drop(vm);
        if let Err(error) = runner.0.runtime.remove(id.clone()).await {
            eprintln!("failed to remove test instance {id}: {error:?}");
        }
    }
    if let Err(cause) = result {
        std::panic::resume_unwind(cause);
    }
    let stats = runner.progress();
    let events = if probe == Probe::Denied { 2 } else { 4 };
    assert_eq!(
        (stats.event_seq, stats.acked_seq, stats.pending_results),
        (events, events, 0)
    );
    assert_eq!(stats.allocated, Resources::default());
    balanced(&runner);
}

#[tokio::test]
async fn destroy_epoch_after_restart() {
    check_destroy_epoch(false).await;
}

#[tokio::test]
async fn destroy_epoch_with_residual_disk() {
    check_destroy_epoch(true).await;
}

async fn check_destroy_epoch(residual: bool) {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let server = runner.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let api = ApiMock {
        client: DispatchClient::new(server.addr(), Default::default()).unwrap(),
        registration: peer.registrations.lock().unwrap()[0].clone(),
        peer: peer.clone(),
    };
    let create = create("box");
    let all = create.reserved.unwrap();
    let compute = Resources {
        disk_bytes: 0,
        ..all
    };
    let first = api.execute(create, all).await;
    api.execute(target("box", Kind::Stop, 2, 1), compute).await;
    let second = api.execute(target("box", Kind::Start, 3, 1), compute).await;
    assert_eq!(first.instance_id, second.instance_id);
    assert_eq!((second.box_op_seq, second.run_epoch), (3, 2));

    let box_op_seq = if residual {
        peer.remaining_disk.store(true, Ordering::SeqCst);
        let partial = run(&runner, target("box", Kind::Destroy, 4, 2)).await;
        assert_eq!(partial.released, Some(compute));
        assert_eq!(
            partial.residual.unwrap().retained_disk_bytes,
            all.disk_bytes
        );
        5
    } else {
        4
    };
    let before = inventory(&runner).await;
    assert_eq!(before[0].cleanup_pending, residual);
    let stats = runner.progress();
    let db = rusqlite::Connection::open(&runner.0.cfg.journal).unwrap();
    let journal = || {
        db.query_row(
            "SELECT (SELECT box_version FROM instance), count(*) FROM cleanup_intent",
            [],
            |row| Ok((row.get::<_, Option<u64>>(0)?, row.get::<_, u64>(1)?)),
        )
        .unwrap()
    };
    let expected = if residual { (None, 1) } else { (Some(3), 0) };
    assert_eq!(journal(), expected);
    for epoch in [1, 3, cp_contracts::types::MAX_LUA] {
        let mut wrong = target("box", Kind::Destroy, box_op_seq, epoch);
        wrong.operation_id = format!("wrong-{epoch}");
        api.queue(wrong.clone()).await;
        let receipt = api.poll(None).await.receipts.pop().unwrap();
        assert_eq!(receipt.outcome(), AdmissionOutcome::Rejected, "{receipt:?}");
        assert_eq!(receipt.reason(), Reject::VersionMismatch);
        assert_eq!(
            status(&runner, &wrong).await,
            OperationProgressState::NotFound
        );
    }
    assert_eq!(inventory(&runner).await, before);
    assert_eq!(journal(), expected);
    assert_eq!(runner.progress().event_seq, stats.event_seq);
    assert_eq!(runner.progress().allocated, stats.allocated);
    assert_eq!(peer.removes.load(Ordering::SeqCst), usize::from(residual));
    if !residual {
        let vm = peer.instances.lock().unwrap()["box"].clone();
        assert!(matches!(vm.info().await.unwrap(), Observation::Running(_)));
    }

    peer.remaining_disk.store(false, Ordering::SeqCst);
    let current = target("box", Kind::Destroy, box_op_seq, 2);
    let result = run(&runner, current.clone()).await;
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    assert_eq!(result.released, Some(stats.allocated));
    api.queue(current).await;
    assert_eq!(
        api.poll(None).await.receipts[0].outcome(),
        AdmissionOutcome::Duplicate
    );
    assert_eq!(runner.progress().event_seq, stats.event_seq + 1);
    assert_eq!(runner.progress().allocated, Resources::default());
    assert_eq!(peer.removes.load(Ordering::SeqCst), 1);
    assert!(inventory(&runner).await.is_empty());
    runner.shutdown().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn destroy_epoch_must_be_in_range() {
    let dir = TempDir::new().unwrap();
    let runner = open(cfg(&dir), &Arc::new(Peer::default())).await;
    let A::Submit(reply) = call(
        &runner.session(),
        Q::Submit(SubmitRequest {
            target_runner_process_id: runner.process_id().into(),
            items: vec![
                target("zero", Kind::Destroy, 2, 0),
                target("large", Kind::Destroy, 2, cp_contracts::types::MAX_LUA + 1),
            ],
            ..Default::default()
        }),
    )
    .await
    else {
        panic!("expected submit response")
    };
    assert_eq!(reply.outcomes, [SubmitOutcome::Malformed as i32; 2]);
    runner.shutdown().await;
}

#[tokio::test]
async fn reconnect_finds_unconfirmed_work_without_resubmitting() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    peer.block.store(true, Ordering::SeqCst);
    let runner = open(cfg(&dir), &peer).await;
    let server = runner.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr = server.addr();
    // Cut just the established socket. Keep both listeners bound so a
    // parallel test cannot claim the client's port during reconnection.
    let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    let relay = || {
        let listener = listener.clone();
        tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut upstream = tokio::net::TcpStream::connect(addr).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await
        })
    };
    let first = relay();
    let api = ApiMock {
        client: DispatchClient::new(listener.local_addr().unwrap(), Default::default()).unwrap(),
        registration: peer.registrations.lock().unwrap()[0].clone(),
        peer: peer.clone(),
    };
    let item = create("interrupted");
    api.queue(item.clone()).await;
    wait_for(|| peer.starts.load(Ordering::SeqCst) == 1).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    peer.release.notify_one();
    wait_for(|| runner.progress().pending_results == 1).await;
    // Reuse the same client. A call racing EOF can fail on the old channel.
    let second = relay();
    let poll = RunnerRequest {
        msg: Some(Q::PollRunner(PollRunnerRequest {
            runner_process_id: api.process(),
            ..Default::default()
        })),
    };
    let page = timeout(Duration::from_secs(4), async {
        loop {
            if let Ok(response) = api.client.call(poll.clone()).await {
                break response.msg;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(page, Some(A::PollRunner(Default::default())));
    let A::QueryOperationProgress(status) = api
        .rpc(Q::QueryOperationProgress(QueryOperationProgressRequest {
            runner_process_id: api.process(),
            org_id: item.org_id,
            operation_id: item.operation_id.clone(),
            attempt_no: item.attempt_no,
        }))
        .await
    else {
        panic!()
    };
    assert_eq!(status.state(), OperationProgressState::Finished);
    let A::ListUnconfirmedResults(page) = api
        .rpc(Q::ListUnconfirmedResults(ListUnconfirmedResultsRequest {
            runner_process_id: api.process(),
            limit: 10,
            ..Default::default()
        }))
        .await
    else {
        panic!()
    };
    let [result]: [ExecutionResult; 1] = page.into_typed().unwrap().results.try_into().unwrap();
    assert_eq!(
        status.progress.unwrap().decode_result().unwrap().as_ref(),
        Some(&result)
    );
    assert_eq!(result.operation_id, item.operation_id);
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);
    let A::ConfirmResult(reply) = api
        .rpc(Q::ConfirmResult(ConfirmResultRequest {
            runner_process_id: api.process(),
            org_id: result.org_id,
            operation_id: result.operation_id,
            attempt_no: result.attempt_no,
            result_version: result.result_version,
        }))
        .await
    else {
        panic!()
    };
    assert_eq!(reply.outcome(), ConfirmOutcome::Confirmed);
    assert_eq!(runner.progress().pending_results, 0);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    second.abort();
    let _ = second.await;
    server.shutdown().await.unwrap();
    runner.shutdown().await;
}

#[tokio::test]
async fn api_mock_tcp_create_stop_start_destroy() {
    let peer = Arc::new(Peer::default());
    exercise(&TempDir::new().unwrap(), peer.clone(), None, Probe::Disk).await;
    assert_eq!(peer.starts.load(Ordering::SeqCst), 2);
    assert_eq!(peer.removes.load(Ordering::SeqCst), 1);
    assert!(peer.instances.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux x86_64, KVM, native boxlite-shim, VMM_KERNEL and writable cgroup v2"]
async fn api_mock_tcp_native_shim_qcow2() {
    if tracing_export::run_isolated("api::api_mock_tcp_native_shim_qcow2") {
        return;
    }
    let capture = tracing_export::Capture::start().await;
    exercise_native(Probe::Disk).await;
    let spans = capture.finish().await;
    let find = |name: &str| {
        spans
            .iter()
            .find(|s| s["name"] == name && s["traceId"] == "00000000000000000000000000000001")
            .unwrap_or_else(|| {
                panic!(
                    "missing Create span {name}: {:?}",
                    spans.iter().map(|s| &s["name"]).collect::<Vec<_>>()
                )
            })
    };
    for (child, parent) in [
        ("inventory.persist", "inventory.get_or_create"),
        ("box.boot_assets", "runner.boot_box"),
        ("kernel.copy", "kernel.publish"),
        ("box.guest_rootfs", "runner.boot_box"),
        ("guest_disk.ext4", "guest_disk.prepare"),
        ("box.container_rootfs", "runner.boot_box"),
        ("registry.get_manifest", "image.pull_registry"),
        ("registry.get_layer", "image.download_layer"),
        ("image.extract_layer", "image.extract_layers"),
        ("container_disk.ext4", "container_disk.build"),
        ("container_disk.create_cow", "box.container_rootfs"),
        ("vmm.launch_shim", "box.vmm_spawn"),
        ("vmm.stage_shim", "vmm.launch_shim"),
        ("vmm.prepare_jail", "vmm.launch_shim"),
        ("vmm.journal_spawn", "vmm.launch_shim"),
        ("vmm.spawn_process", "vmm.launch_shim"),
        ("vmm.write_config", "vmm.launch_shim"),
        ("runner.read_box_state", "runner.operation"),
        ("guest.wait_ready", "box.guest_connect"),
        ("guest.connect", "box.guest_init"),
        ("guest.bootstrap", "box.guest_init"),
        ("box.publish_ports", "runner.boot_box"),
        ("box.persist_running", "runner.boot_box"),
        ("runner.journal.complete", "runner.operation"),
    ] {
        assert_eq!(
            find(child)["parentSpanId"],
            find(parent)["spanId"],
            "{child}"
        );
    }
    for (before, after) in [
        ("box.boot_assets", "vmm.launch_shim"),
        ("box.guest_rootfs", "vmm.launch_shim"),
        ("box.container_rootfs", "vmm.launch_shim"),
        ("vmm.launch_shim", "guest.wait_ready"),
        ("guest.wait_ready", "guest.bootstrap"),
        ("box.persist_running", "runner.journal.complete"),
    ] {
        let nanos = |name, field: &str| find(name)[field].as_str().unwrap().parse::<u64>().unwrap();
        assert!(
            nanos(before, "endTimeUnixNano") <= nanos(after, "startTimeUnixNano"),
            "{before} must finish before {after}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Linux x86_64 nested KVM; run make cp-runner-nested-kvm"]
async fn api_mock_tcp_nested_kvm() {
    scenarios::revocation().await;
    for probe in [Probe::Denied, Probe::Ordinary, Probe::Nested] {
        exercise_native(probe).await;
    }
}

async fn exercise_native(probe: Probe) {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL");
    let groups = std::env::var_os("RUNNER_CGROUP_PARENT").expect("set RUNNER_CGROUP_PARENT");
    let dir = TempDir::new().unwrap();
    exercise(
        &dir,
        Arc::new(Peer::default()),
        Some((groups.into(), kernel.into())),
        probe,
    )
    .await;
}

// Exercise the real adapter on development Macs. The ARM Runtime rejects
// the host's x86 ELF configuration before handing anything to a shim.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn runner_releases_reservation_on_native_runtime_rejection() {
    let dir = TempDir::new().unwrap();
    let kernel = dir.path().join("vmlinux");
    std::fs::write(&kernel, b"\x7fELF").unwrap();
    let peer = Arc::new(Peer::default());
    let runtime = async {
        let rt = LocalRuntime::open(
            boxlite::BoxliteOptions {
                home_dir: dir.path().join("runtime"),
                ..Default::default()
            },
            dir.path().join("groups"),
            kernel,
        )
        .await?;
        Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>)
    };
    let runner = Runner::register(cfg(&dir), runtime, peer.clone(), peer.clone(), peer)
        .await
        .unwrap();
    runner.recover().await.unwrap();
    let request = create("native-reject");
    let reserved = request.reserved;
    let result = run(&runner, request).await;
    assert_eq!(result.outcome(), ExecutionOutcome::Failed);
    assert_eq!(result.error_code, "CREATE_FAILED");
    assert_eq!(result.released, reserved);
    assert_eq!(runner.progress().allocated, Resources::default());
    assert_eq!(runner.progress().event_seq, 2);
    assert!(inventory(&runner).await.is_empty());
    runner.shutdown().await;
}
