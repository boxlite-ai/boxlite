use super::*;
use tokio::time::Instant;

fn command(script: &str) -> Command {
    Command {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        working_dir: Some("/tmp".into()),
        env: [
            ("BOXLITE_EXECUTOR".into(), "guest".into()),
            ("MSG".into(), "hello".into()),
        ]
        .into(),
        timeout_us: 5_000_000,
        max_output_bytes: 1024,
        ..Default::default()
    }
}

impl ApiMock {
    fn exec_request(&self, bx: &ExecutionResult, cmd: Command) -> ExecRequest {
        ExecRequest {
            runner_id: self.registration.runner_id.clone(),
            runner_process_id: self.process(),
            request_id: uuid::Uuid::new_v4().to_string(),
            org_id: bx.org_id.clone(),
            box_id: bx.box_id.clone(),
            instance_id: bx.instance_id.clone(),
            owner_version: 1,
            box_op_seq: bx.box_op_seq,
            run_epoch: bx.run_epoch,
            accept_until_ms: now() + 5000,
            command: Some(cmd),
            session: None,
            traceparent: String::new(),
        }
    }

    pub(super) async fn exec_checks(&self, bx: &ExecutionResult, real: bool) {
        let mut link = self.client.connect_exec().await.unwrap();
        let cmd = command(
            r#"cat; printf '%s:%s' "$MSG" "$PWD"; printf %s "$BOXLITE_EXECUTOR" >&2; exit 17"#,
        );
        let request = self.exec_request(bx, cmd);
        let reply = submit(&mut link, request.clone()).await;
        if real {
            let out = reply.output.as_ref().unwrap_or_else(|| panic!("{reply:?}"));
            assert_eq!(out.exit_code, 17);
            assert_eq!(out.stdout, "hello:/tmp");
            assert!(out.stderr.starts_with("container="), "{out:?}");
            assert!(!out.stdout_truncated && !out.stderr_truncated);
            let large = self.exec_request(bx, command("head -c 3000 /dev/zero; printf end >&2"));
            let out = submit(&mut link, large).await.output.unwrap();
            assert_eq!(out.stdout.len(), 1024);
            assert_eq!(out.stderr, "end");
            assert!(out.stdout_truncated && !out.stderr_truncated);
            let mut slow = command("sleep 10");
            slow.timeout_us = 300_000;
            let reply = submit(&mut link, self.exec_request(bx, slow)).await;
            assert_eq!(reply.stage(), ExecStage::TimedOut, "{reply:?}");
        } else {
            assert_eq!(reply.error, "unsupported", "{reply:?}");
        }
        for field in 0..8 {
            let mut wrong = request.clone();
            wrong.accept_until_ms = now() + 5000;
            match field {
                0 => wrong.runner_id.push('x'),
                1 => wrong.runner_process_id.push('x'),
                2 => wrong.org_id.push('x'),
                3 => wrong.instance_id.push('x'),
                4 => wrong.owner_version += 1,
                5 => wrong.box_op_seq += 1,
                6 => wrong.run_epoch += 1,
                _ => wrong.accept_until_ms = now() - 1,
            }
            let reply = submit(&mut link, wrong.clone()).await;
            assert_eq!(reply.stage(), ExecStage::Rejected);
            assert_eq!(reply.error, "invalid_state", "{field}: {reply:?}");
            wrong.command = None;
            for action in [SessionAction::Attach(false), SessionAction::List(())] {
                wrong.session = Some(SessionRequest {
                    execution_id: String::new(),
                    action: Some(action),
                });
                let reply = submit(&mut link, wrong.clone()).await;
                assert_eq!(reply.stage(), ExecStage::Rejected);
                assert_eq!(
                    reply.error, "invalid_state",
                    "{action:?} {field}: {reply:?}"
                );
            }
        }
    }

    pub(super) async fn stale_exec(
        &self,
        first: &ExecutionResult,
        current: &ExecutionResult,
        kind: Kind,
        real: bool,
    ) {
        let mut link = self.client.connect_exec().await.unwrap();
        let old = self.exec_request(first, command("touch /tmp/stale"));
        let reply = submit(&mut link, old).await;
        assert_eq!(reply.error, "invalid_state", "{kind:?}: {reply:?}");
        if kind == Kind::Start {
            let check =
                self.exec_request(current, command("test ! -e /tmp/stale && printf restarted"));
            let reply = submit(&mut link, check).await;
            if real {
                assert_eq!(
                    reply.output.as_ref().expect("restarted VM").stdout,
                    "restarted"
                );
            } else {
                assert_eq!(reply.error, "unsupported");
            }
        }
    }
}

async fn submit(link: &mut cp_rpc::ExecLink, request: ExecRequest) -> ExecResponse {
    let start = Instant::now();
    let id = request.request_id.clone();
    let reply = link
        .execute(
            request,
            start + Duration::from_secs(5),
            start + Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(reply.request_id, id);
    reply
}

#[tokio::test]
async fn cancellation_before_and_after_runner_handoff() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let bx = run(&runner, create("busy")).await;
    let request = ExecRequest {
        request_id: "request".into(),
        runner_id: runner.0.cfg.registration.runner_id.clone(),
        runner_process_id: runner.process_id().into(),
        org_id: bx.org_id,
        box_id: bx.box_id,
        instance_id: bx.instance_id,
        owner_version: 1,
        box_op_seq: bx.box_op_seq,
        run_epoch: bx.run_epoch,
        accept_until_ms: now() + 5000,
        command: Some(command("true")),
        session: None,
        traceparent: String::new(),
    };
    let memory = runner.0.output.available_permits();
    peer.block.store(true, Ordering::SeqCst);
    // A single-threaded runtime cannot poll the worker before this drop.
    let mut early = Box::pin(runner.0.exec(request.clone()));
    assert!(futures::poll!(&mut early).is_pending());
    drop(early);
    tokio::task::yield_now().await;
    assert_eq!(peer.exec_started.load(Ordering::SeqCst), 0);

    let mut late = Box::pin(runner.0.exec(request.clone()));
    assert!(futures::poll!(&mut late).is_pending());
    wait_for(|| peer.exec_started.load(Ordering::SeqCst) == 1).await;
    drop(late);
    assert!(!runner.activity().try_stop("busy", 1, u64::MAX));
    let held = runner
        .0
        .output
        .try_acquire_many(runner.0.output.available_permits() as u32)
        .unwrap();
    assert_eq!(runner.0.exec(request).await.error, "resource_exhausted");
    drop(held);
    let stop = run(&runner, target("busy", Kind::Stop, 2, 1)).await;
    assert_eq!(stop.outcome(), ExecutionOutcome::Succeeded);
    peer.exec_resume.notify_one();
    wait_for(|| peer.exec_done.load(Ordering::SeqCst)).await;
    assert_eq!(runner.0.output.available_permits(), memory);
    assert_eq!(peer.exec_started.load(Ordering::SeqCst), 1);
    runner.shutdown().await;
}

fn binding(runner: &Runner, bx: &ExecutionResult) -> ExecRequest {
    ExecRequest {
        runner_id: runner.0.cfg.registration.runner_id.clone(),
        runner_process_id: runner.process_id().into(),
        request_id: uuid::Uuid::new_v4().to_string(),
        org_id: bx.org_id.clone(),
        box_id: bx.box_id.clone(),
        instance_id: bx.instance_id.clone(),
        owner_version: 1,
        box_op_seq: bx.box_op_seq,
        run_epoch: bx.run_epoch,
        accept_until_ms: now() + 5000,
        ..Default::default()
    }
}

#[tokio::test]
async fn concurrent_commands_exceed_host_and_box_counts_and_keep_activity() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let bx = run(&runner, create("busy")).await;
    let memory = runner.0.output.available_permits();
    peer.block.store(true, Ordering::SeqCst);
    let mut commands = Vec::new();
    for count in 1..=65 {
        let request = ExecRequest {
            command: Some(command("true")),
            ..binding(&runner, &bx)
        };
        let mut pending = Box::pin(runner.0.exec(request));
        assert!(futures::poll!(&mut pending).is_pending());
        wait_for(|| peer.exec_started.load(Ordering::SeqCst) == count).await;
        commands.push(pending);
    }
    assert!(!runner.activity().try_stop("busy", 1, u64::MAX));
    assert!(runner.0.output.available_permits() < memory);
    peer.block.store(false, Ordering::SeqCst);
    peer.exec_resume.notify_waiters();
    for pending in commands {
        // The test runtime returns Unsupported after the command reaches it.
        assert_eq!(pending.await.error, "unsupported");
    }
    assert_eq!(runner.0.output.available_permits(), memory);
    assert!(runner.activity().try_stop("busy", 1, u64::MAX));
    runner.shutdown().await;
}

#[tokio::test]
async fn inventory_lookup_cannot_take_over_a_command_awaiting_started() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let bx = run(&runner, create("launch")).await;
    let mut launch = binding(&runner, &bx);
    launch.command = Some(Command {
        program: "cat".into(),
        streaming: true,
        ..Default::default()
    });
    let mut start = Box::pin(runner.0.exec(launch));
    assert!(futures::poll!(&mut start).is_pending());
    wait_for(|| peer.exec_started.load(Ordering::SeqCst) == 1).await;

    // Guest publishes metadata before returning the first ExecStream frame.
    let mut status = binding(&runner, &bx);
    status.session = Some(SessionRequest {
        execution_id: "in-flight".into(),
        action: Some(SessionAction::Status(())),
    });
    let lookup = runner.0.session_request(status);
    let release = async {
        peer.exec_resume.notify_one();
        start.await
    };
    let ((status, _), started) = tokio::join!(biased; lookup, release);
    assert_eq!(started.stage(), ExecStage::Started, "{started:?}");
    assert_eq!(status.stage(), ExecStage::Session, "{status:?}");
    assert_eq!(status.execution_id, started.execution_id);
    assert_eq!(peer.exec_started.load(Ordering::SeqCst), 1);
    runner.shutdown().await;
}

#[tokio::test]
async fn first_main_attach_conflicts_with_a_cold_delete_and_survives_cancellation() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let bx = run(&runner, create("recover")).await;
    let request = |action, execution_id| ExecRequest {
        session: Some(SessionRequest {
            execution_id,
            action: Some(action),
        }),
        ..binding(&runner, &bx)
    };
    let kill = request(SessionAction::Kill(()), bx.instance_id.clone());
    let mut deleting = Box::pin(runner.0.session_request(kill.clone()));
    assert!(futures::poll!(&mut deleting).is_pending());
    let main = request(SessionAction::Attach(false), String::new());
    let (refused, reader) = runner.0.session_request(main.clone()).await;
    assert!(reader.is_none(), "attached during SIGKILL");
    assert_eq!(refused.error, "invalid_state");
    drop(deleting);
    let (reply, reader) = runner.0.session_request(main.clone()).await;
    assert_eq!(reply.stage(), ExecStage::Attached, "{reply:?}");
    assert_eq!(reply.execution_id, bx.instance_id);
    drop(reader);
    peer.exec_resume.notify_one();
    assert_eq!(
        runner.0.session_request(kill).await.0.stage(),
        ExecStage::Session
    );
    assert_eq!(runner.0.session_request(main).await.0.error, "not_found");
    runner.shutdown().await;
}

#[tokio::test]
async fn recovered_exec_uses_current_binding_and_probes_guest_before_idle_stop() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let bx = run(&runner, create("busy")).await;
    let stop = run(
        &runner,
        OperationSubmission {
            auto_stop: true,
            ..target("busy", Kind::Stop, 2, 1)
        },
    )
    .await;
    assert_eq!(stop.error_code, "NOT_IDLE");
    runner.shutdown().await;
    drop(runner);
    let runner = open(cfg(&dir), &peer).await;
    let mut request = ExecRequest {
        runner_id: runner.0.cfg.registration.runner_id.clone(),
        runner_process_id: runner.process_id().into(),
        request_id: "probe".into(),
        org_id: bx.org_id,
        box_id: bx.box_id,
        instance_id: bx.instance_id,
        run_epoch: bx.run_epoch,
        owner_version: 1,
        box_op_seq: bx.box_op_seq,
        accept_until_ms: now() + 5000,
        command: Some(command("true")),
        session: None,
        traceparent: String::new(),
    };
    assert_eq!(runner.0.exec(request.clone()).await.error, "invalid_state");
    request.box_op_seq = stop.box_op_seq;
    // This mock VM returns Unsupported only after entering Instance::exec.
    assert_eq!(runner.0.exec(request).await.error, "unsupported");
    assert_eq!(peer.exec_started.load(Ordering::SeqCst), 1);
    let recovered = runner
        .0
        .db
        .run(false, |tx| tx.observations(false))
        .await
        .unwrap()
        .pop()
        .unwrap()
        .work;
    assert!(runner.activity().try_stop("busy", 1, u64::MAX));
    assert!(!runner.0.confirm_idle(&recovered).await);
    peer.guest_idle.store(true, Ordering::SeqCst);
    assert!(runner.0.confirm_idle(&recovered).await);
    runner.shutdown().await;
}

/// Exercise the same epoch-bound Runtime and guest on development hosts
/// without a Linux KVM device or the Runner's cgroup hierarchy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local VM runtime, hardware virtualization and Alpine"]
async fn local_vm_sync_exec() -> Result<(), Box<dyn std::error::Error>> {
    use boxlite::{BoxCommand, BoxOptions, BoxliteOptions, experimental::RuntimeBuilder};
    let dir = TempDir::new()?;
    let (rt, sweep) = RuntimeBuilder::new(BoxliteOptions {
        home_dir: dir.path().into(),
        ..Default::default()
    })
    .build_with_deferred_sweep()?;
    let inventory = sweep.inventory();
    let id = boxlite::BoxIDMint::mint();
    let (bx, _) = inventory
        .get_or_create(
            id.clone(),
            "exec".into(),
            BoxOptions {
                auto_delete: Some(0),
                detach: false,
                ..Default::default()
            },
        )
        .await?;
    bx.start_for_epoch(1).await?;
    let bx = inventory.instance(&id).await?.unwrap();
    let run = async |epoch, script: &str, ms| {
        let budget = Duration::from_millis(ms);
        let command = BoxCommand::new("sh")
            .args(["-c", script])
            .timeout(budget)
            .env("BOXLITE_EXECUTOR", "guest")
            .env("MSG", "ok")
            .working_dir("/tmp");
        bx.exec_for_epoch(epoch, command, 1024, Instant::now() + budget)
            .await
    };
    let out = run(
        1,
        r#"cat; printf '%s:%s' "$MSG" "$PWD"; printf %s "$BOXLITE_EXECUTOR" >&2; exit 17"#,
        5000,
    )
    .await
    .result?;
    assert_eq!(out.exit_code, 17);
    assert_eq!(out.stdout, "ok:/tmp");
    assert!(out.stderr.starts_with("container="), "{out:?}");
    assert!(!out.stdout_truncated && !out.stderr_truncated);
    let out = run(1, "head -c 4096 /dev/zero; printf last >&2", 5000)
        .await
        .result?;
    assert_eq!(out.stdout.len(), 1024);
    assert_eq!(out.stderr, "last");
    assert!(out.stdout_truncated && !out.stderr_truncated);
    let out = run(1, "(sleep 0.2; printf late) & exit 3", 5000)
        .await
        .result?;
    assert_eq!((out.exit_code, out.stdout.as_str()), (3, "late"));
    assert_eq!(run(1, "kill -TERM $$", 5000).await.result?.exit_code, -15);
    assert!(run(1, "sleep 10", 300).await.timed_out);
    // The main process exits immediately. A descendant can otherwise hold
    // open a pipe and the guest's execution record indefinitely.
    assert!(
        run(1, "(sleep 60; echo unreachable) & exit 0", 300)
            .await
            .timed_out
    );
    timeout(Duration::from_secs(7), async {
        while !bx.idle_for_epoch(1).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    let missing = bx
        .exec_for_epoch(
            1,
            BoxCommand::new("/does-not-exist"),
            1024,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .result?;
    assert_eq!(missing.exit_code, 127);
    let denied = bx
        .exec_for_epoch(
            1,
            BoxCommand::new("/tmp"),
            1024,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .result?;
    assert_eq!(denied.exit_code, 126);
    let invalid = run(
        1,
        r#"printf '\377'; head -c 2048 /dev/zero; head -c 2048 /dev/zero >&2"#,
        5000,
    )
    .await
    .result?;
    assert!(
        invalid.stdout.starts_with('\u{fffd}')
            && invalid.stdout_truncated
            && invalid.stderr_truncated
    );
    for _ in 0..16 {
        let rejected = bx
            .exec_for_epoch(
                1,
                BoxCommand::new("touch")
                    .arg("/should-not-run")
                    .working_dir("/no-such-directory"),
                1024,
                Instant::now() + Duration::from_secs(5),
            )
            .await;
        assert!(rejected.result.is_err() && !rejected.submitted);
    }
    assert_eq!(
        run(1, "test ! -e /should-not-run", 5000)
            .await
            .result?
            .exit_code,
        0
    );
    timeout(Duration::from_secs(2), async {
        while !bx.idle_for_epoch(1).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    bx.stop().await?;
    assert!(!run(1, "touch /tmp/stale", 5000).await.submitted);
    let bx = inventory.instance(&id).await?.unwrap();
    let check = |epoch, script: &'static str| {
        bx.exec_for_epoch(
            epoch,
            BoxCommand::new("sh").args(["-c", script]),
            1024,
            Instant::now() + Duration::from_secs(5),
        )
    };
    assert!(!check(1, "touch /tmp/stale").await.submitted);
    bx.start_for_epoch(2).await?;
    assert!(!check(1, "touch /tmp/stale").await.submitted);
    assert_eq!(check(2, "test ! -e /tmp/stale").await.result?.exit_code, 0);
    assert_eq!(bx.exec_sync(BoxCommand::new("pwd")).await?.exit_code, 0);
    bx.stop().await?;
    rt.remove(id.as_str(), true).await?;
    Ok(())
}
