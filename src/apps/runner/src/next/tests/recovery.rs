use super::*;

pub(super) async fn prewrite(r: &Runner, op: OperationSubmission) -> Work {
    let settings = r.0.cfg.clone();
    let runtime = r.0.runtime.clone();
    r.0.db
        .run(false, move |tx| {
            let store::Decision::Accepted(work, _) = tx.accept(
                op,
                &settings,
                settings.registration.physical.unwrap(),
                true,
                |name| runtime.mint_id(name),
            )?
            else {
                panic!("expected a new journal entry")
            };
            Ok(work)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn start_interrupted_before_runtime_call_resumes_once() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let work = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    db.execute(
        "UPDATE operation SET last_fail_status='START_FAILED' WHERE operation_id=?",
        [&work.item.operation_id],
    )
    .unwrap();
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(
        peer.starts.load(Ordering::SeqCst),
        2,
        "accepted restart never ran"
    );
    assert_eq!(
        status(&r, &work.item).await,
        OperationProgressState::Finished
    );
    assert_eq!(r.progress().event_seq, 3);
    assert_eq!(
        db.query_row(
            "SELECT last_fail_status FROM operation WHERE operation_id=?",
            [&work.item.operation_id],
            |row| row.get::<_, Option<String>>(0)
        )
        .unwrap(),
        None
    );
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn start_committed_by_runtime_then_exited_is_not_run_again() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let mut work = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    assert!(matches!(
        r.0.execute(&mut work, false).await,
        Some(Finish::Running(_))
    ));
    let vm = peer.instances.lock().unwrap()["a"].clone();
    vm.stop().await.unwrap();
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(peer.starts.load(Ordering::SeqCst), 2);
    assert_eq!(
        status(&r, &work.item).await,
        OperationProgressState::Finished
    );
    assert_eq!(r.progress().event_seq, 4);
    assert_eq!(r.progress().allocated.cpu_milli, 0);
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn ambiguous_spawn_holds_the_reservation_until_the_epoch_is_verified() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let work = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    let vm = peer.instances.lock().unwrap()["a"].clone();
    vm.epoch.store(work.epoch, Ordering::SeqCst);
    vm.status.store(3, Ordering::SeqCst);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(
        status(&r, &work.item).await,
        OperationProgressState::Accepted
    );
    assert_eq!(r.progress().allocated.cpu_milli, 2000);
    assert_eq!(r.progress().pending_start, work.resources);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().event_seq, 3);
    vm.status.store(1, Ordering::SeqCst);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(
        status(&r, &work.item).await,
        OperationProgressState::Finished
    );
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().event_seq, 3);
    assert_eq!(r.progress().pending_start, Resources::default());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn failure_before_spawn_releases_compute_and_keeps_disk() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    peer.fail_before_spawn.store(true, Ordering::SeqCst);
    peer.missing_evidence.store(true, Ordering::SeqCst);
    let result = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(result.error_code, "START_FAILED");
    assert_eq!(r.progress().allocated.cpu_milli, 0);
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    assert_eq!(peer.removes.load(Ordering::SeqCst), 0);
    balanced(&r);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Stopped);
    peer.fail_before_spawn.store(false, Ordering::SeqCst);
    let started = run(&r, target("a", Kind::Start, 4, 2)).await;
    assert_eq!(started.run_epoch, 3);
    assert_eq!(started.outcome(), ExecutionOutcome::Succeeded);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn create_journals_identity_before_calling_runtime() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let work = prewrite(&r, create("new")).await;
    assert!(!work.id.is_empty(), "missing preassigned instance ID");
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(inventory(&r).await[0].instance_id, work.id);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    r.shutdown().await;
}

#[tokio::test]
async fn create_without_reserved_id_stays_pending() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let w = prewrite(&r, create("legacy")).await;
    r.shutdown().await;
    drop(r);
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    db.execute(
        "UPDATE operation SET instance_id=NULL WHERE operation_id=?",
        [&w.item.operation_id],
    )
    .unwrap();
    let r = open(cfg(&dir), &p).await;
    assert_eq!(status(&r, &w.item).await, OperationProgressState::Accepted);
    assert_eq!(p.starts.load(Ordering::SeqCst), 0);
    assert_eq!(r.progress().allocated.cpu_milli, 2000);
    assert!(!r.0.accepting());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn recovery_does_not_adopt_a_foreign_running_namesake() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    prewrite(&r, create("foreign")).await;
    prewrite(&r, create("inactive")).await;
    r.shutdown().await;
    drop(r);
    peer.instances.lock().unwrap().insert(
        "foreign".into(),
        Arc::new(Vm {
            id: "foreign-id".into(),
            status: AtomicUsize::new(1),
            ..Default::default()
        }),
    );
    peer.instances.lock().unwrap().insert(
        "inactive".into(),
        Arc::new(Vm {
            id: "other-id".into(),
            ..Default::default()
        }),
    );
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(
        replay(&r, String::new()).await.results[0].error_code,
        "NAME_CONFLICT"
    );
    assert!(inventory(&r).await.is_empty());
    assert_eq!(peer.removes.load(Ordering::SeqCst), 0);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 0);
    assert_eq!(peer.instances.lock().unwrap().len(), 2);
    assert_eq!(r.progress().pending_results, 2);
    r.shutdown().await;
}

#[tokio::test]
async fn create_failed_before_jail_needs_directory_proof_but_no_process_file() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    p.missing_evidence.store(true, Ordering::SeqCst);
    p.fail_before_spawn.store(true, Ordering::SeqCst);
    let failed = run(&r, create("early")).await;
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, create("early").reserved);
    assert_eq!(r.progress().allocated, Resources::default());
    p.remaining_disk.store(true, Ordering::SeqCst);
    let held = run(&r, create("left")).await;
    assert_eq!(held.released, None);
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn unknown_first_launch_without_process_evidence_keeps_reservation() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    p.missing_evidence.store(true, Ordering::SeqCst);
    p.fail_start.store(true, Ordering::SeqCst);
    let unknown = run(&r, create("unknown")).await;
    assert_eq!(unknown.released, None);
    assert_eq!(r.progress().allocated, create("unknown").reserved.unwrap());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn unsupported_journals_are_rejected_before_registration() {
    for version in [1, 2, 4] {
        let dir = TempDir::new().unwrap();
        let p = Arc::new(Peer::default());
        let r = open(cfg(&dir), &p).await;
        let stream = r.progress().stream_epoch;
        r.shutdown().await;
        drop(r);
        let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
        db.execute("UPDATE host_meta SET schema_version=?", [version])
            .unwrap();
        let attempt = Runner::register(
            cfg(&dir),
            async { Ok(Arc::new(Runtime(p.clone())) as Arc<dyn InstanceRuntime>) },
            p.clone(),
            p.clone(),
            p.clone(),
        )
        .await;
        assert!(attempt.is_err(), "accepted schema version {version}");
        assert_eq!(p.registrations.lock().unwrap().len(), 1);
        assert_eq!(
            db.query_row(
                "SELECT schema_version,stream_epoch FROM host_meta",
                [],
                |r| Ok((r.get::<_, i32>(0)?, r.get::<_, u64>(1)?))
            )
            .unwrap(),
            (version, stream)
        );
    }
}

#[tokio::test]
async fn journal_reopens_and_retries_cleanup_after_restart() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    let created = run(&r, create("a")).await;
    let stream = r.progress().stream_epoch;
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &p).await;
    assert_eq!(r.progress().stream_epoch, stream);
    assert_eq!(replay(&r, String::new()).await.results, [created]);
    p.remaining_disk.store(true, Ordering::SeqCst);
    run(&r, target("a", Kind::Destroy, 2, 1)).await;
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    p.remaining_disk.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().allocated, Resources::default());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn cloud_create_rejects_disabled_jailer() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let mut op = create("unsafe");
    let Some(Payload::Create(input)) = op.payload.as_mut() else {
        unreachable!()
    };
    let mut opts: boxlite::BoxOptions = serde_json::from_slice(&input.runtime_spec).unwrap();
    opts.advanced.security.jailer_enabled = false;
    input.runtime_spec = serde_json::to_vec(&opts).unwrap();
    let result = run(&r, op).await;
    assert_eq!(result.error_code, "INVALID_INPUT");
    assert!(peer.instances.lock().unwrap().is_empty());
    assert_eq!(r.progress().allocated, Resources::default());
    r.shutdown().await;
}

#[tokio::test]
async fn panic_outside_journal_boundaries_does_not_start_another_vm() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let scheduler = &r.0.scheduler;
    // Exercise the waiting path before acceptance, then the uncontended
    // Create path after commit. Both must release the same Box claim.
    let guard = scheduler.owner("before").claim().unwrap();
    scheduler
        .panic_before_admission
        .store(true, Ordering::SeqCst);
    submit(&r, &r.session(), vec![create("before")]).await;
    wait_for(|| !scheduler.idle()).await;
    drop(guard);
    wait_for(|| !scheduler.panic_before_admission.load(Ordering::SeqCst) && scheduler.idle()).await;
    assert_eq!(
        status(&r, &create("before")).await,
        OperationProgressState::NotFound
    );
    assert_eq!(peer.starts.load(Ordering::SeqCst), 0);
    scheduler.panic_after_commit.store(true, Ordering::SeqCst);
    let result = run(&r, create("before")).await;
    wait_for(|| !scheduler.panic_after_commit.load(Ordering::SeqCst)).await;
    assert!(r.shutdown().await);
    assert_eq!(replay(&r, String::new()).await.results, [result]);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().event_seq, 1);
    assert!(scheduler.idle());
}

#[tokio::test]
async fn panic_after_launch_reconciles_immediately_without_a_second_start() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    peer.panic_after_start.store(true, Ordering::SeqCst);
    let session = r.session();
    submit(&r, &session, vec![create("panic")]).await;
    assert_eq!(
        poll(&r, &session, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Accepted
    );
    wait_for(|| r.progress().pending_results == 1).await;
    assert_eq!(r.progress().inflight, 0);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().event_seq, 1);
    assert!(r.0.scheduler.idle());
    assert_eq!(
        run(&r, create("next")).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    balanced(&r);
    r.shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn cleanup_retries_actual_residual_without_restarting() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    *peer.next_id.lock().unwrap() = Some(boxlite::BoxIDMint::mint().to_string());
    let created = run(&r, create("cleanup")).await;
    peer.remaining_disk.store(true, Ordering::SeqCst);
    let mut destroy = target("cleanup", Kind::Destroy, 2, 1);
    let Some(Payload::Target(t)) = &mut destroy.payload else {
        unreachable!()
    };
    t.instance_id = created.instance_id.clone();
    run(&r, destroy).await;
    r.shutdown().await;
    drop(r);
    let home = dir.path().join("runtime");
    let own = home.join("boxes").join(&created.instance_id);
    let other = home.join("boxes").join(format!("{}2", created.instance_id));
    let kernel = dir.path().join("kernel");
    let group = dir.path().join("cgroups").join(&created.instance_id);
    for path in [&own, &other, &group] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(&kernel, b"\x7fELF").unwrap();
    std::fs::write(own.join("disk"), "residual").unwrap();
    let rt = LocalRuntime::open(
        boxlite::BoxliteOptions {
            home_dir: home,
            ..Default::default()
        },
        dir.path().join("cgroups"),
        kernel,
    )
    .await
    .unwrap();
    let r = Runner::register(
        cfg(&dir),
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer,
    )
    .await
    .unwrap();
    // The sweep must not delete the pending target without exit evidence.
    r.recover().await.unwrap();
    assert!(own.exists());
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(group.join("cgroup.procs"), "").unwrap();
    r.0.observe(true, false).await.unwrap();
    assert!(!own.exists(), "retry left the orphan directory in place");
    assert!(other.exists());
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().event_seq, 3);
    assert_eq!(r.progress().allocated, Resources::default());
    r.shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_shim_before_runtime_start_commit_is_not_a_success() {
    use boxlite::experimental::native_vmm;
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let c = cfg(&dir);
    let home = dir.path().join("runtime");
    let kernel = dir.path().join("kernel");
    std::fs::write(&kernel, b"\x7fELF").unwrap();
    let open_runtime = || {
        LocalRuntime::open(
            boxlite::BoxliteOptions {
                home_dir: home.clone(),
                ..Default::default()
            },
            dir.path().join("cgroups"),
            kernel.clone(),
        )
    };
    let rt = open_runtime().await.unwrap();
    let mut opts = boxlite::BoxOptions {
        detach: true,
        auto_delete: Some(0),
        ..Default::default()
    };
    native_vmm::configure(&mut opts);
    let (bx, _) = rt
        .test_engine()
        .get_or_create(opts, Some("early".into()))
        .await
        .unwrap();
    let id = bx.id().to_string();
    drop(bx);
    drop(rt);
    let r = open(c.clone(), &peer).await;
    let settings = c.clone();
    let reserved = id.clone();
    r.0.db
        .run(false, move |tx| {
            assert!(matches!(
                tx.accept(
                    create("early"),
                    &settings,
                    settings.registration.physical.unwrap(),
                    true,
                    |_| reserved
                )?,
                store::Decision::Accepted(..)
            ));
            Ok(())
        })
        .await
        .unwrap();
    r.shutdown().await;
    drop(r);
    let mut shim = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let layout = boxlite::runtime::layout::BoxFilesystemLayout::new(
        home.join("boxes").join(&id),
        Default::default(),
        false,
    );
    std::fs::create_dir_all(layout.root()).unwrap();
    std::fs::write(layout.pid_file_path(), shim.id().unwrap().to_string()).unwrap();
    let rt = open_runtime().await.unwrap();
    let info = rt.test_engine().get_info(&id).await.unwrap().unwrap();
    assert_eq!(info.status, boxlite::BoxStatus::Running);
    assert_eq!(info.started_at, None);
    let r = Runner::register(
        c,
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer,
    )
    .await
    .unwrap();
    r.recover().await.unwrap();
    assert_eq!(
        status(&r, &create("early")).await,
        OperationProgressState::Accepted
    );
    assert_eq!(r.progress().pending_results, 0);
    balanced(&r);
    shim.kill().await.unwrap();
    r.shutdown().await;
}

#[tokio::test]
async fn create_without_an_owner_establishes_version_one() {
    let dir = TempDir::new().unwrap();
    let r = open(cfg(&dir), &Arc::new(Peer::default())).await;
    let mut submission = create("a");
    submission.owner_version = 1;
    let A::Submit(response) = call(
        &r.session(),
        Q::Submit(SubmitRequest {
            target_runner_process_id: r.process_id().into(),
            items: vec![submission.clone()],
            ..Default::default()
        }),
    )
    .await
    else {
        panic!("expected submit response")
    };
    assert_eq!(response.outcomes, [SubmitOutcome::Malformed as i32]);
    submission.owner_version = 0;
    let result = run(&r, submission).await;
    assert_eq!(result.outcome(), ExecutionOutcome::Succeeded);

    let mut stop = target("a", Kind::Stop, 2, 1);
    stop.owner_version = 2;
    let session = r.session();
    submit(&r, &session, vec![stop.clone()]).await;
    assert_eq!(
        poll(&r, &session, 1000).await.receipts[0].reason(),
        Reject::VersionMismatch
    );
    stop.owner_version = 1;
    assert_eq!(run(&r, stop).await.outcome(), ExecutionOutcome::Succeeded);
    r.shutdown().await;
}

#[tokio::test]
async fn failed_epoch_waits_for_process_exit_and_clears_only_retry_status() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let w = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    let vm = p.instances.lock().unwrap()["a"].clone();
    vm.epoch.store(w.epoch, Ordering::SeqCst);
    vm.status.store(5, Ordering::SeqCst);
    p.missing_evidence.store(true, Ordering::SeqCst);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &p).await;
    let failed = replay(&r, String::new()).await.results.remove(0);
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, None);
    assert!(inventory(&r).await[0].cleanup_pending);
    p.missing_evidence.store(false, Ordering::SeqCst);
    p.processes_alive.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        r.0.observe(true, false).await.unwrap();
        assert_eq!(r.progress().allocated.cpu_milli, 2000);
        assert_eq!(r.progress().event_seq, 3);
    }
    let db = rusqlite::Connection::open(cfg(&dir).journal).unwrap();
    let flags = || {
        db.query_row(
            "SELECT o.last_fail_status,c.state,c.last_fail_status FROM operation o
         JOIN cleanup_intent c USING(org_id,operation_id) WHERE o.operation_id=?",
            [&w.item.operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(
        flags(),
        (
            "START_FAILED".into(),
            "PENDING".into(),
            Some("START_FAILED".into())
        )
    );
    p.processes_alive.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        r.0.observe(true, false).await.unwrap();
        assert_eq!(
            r.progress().allocated,
            Resources {
                disk_bytes: 8000,
                ..Default::default()
            }
        );
        assert_eq!(r.progress().event_seq, 4);
    }
    assert_eq!(flags(), ("START_FAILED".into(), "DONE".into(), None));
    assert_eq!(replay(&r, String::new()).await.results, [failed]);
    assert_eq!(p.removes.load(Ordering::SeqCst), 0);
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Stopped);
    balanced(&r);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &p).await;
    assert_eq!(inventory(&r).await[0].state(), InstanceState::Stopped);
    assert_eq!(
        run(&r, target("a", Kind::Start, 4, 2)).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    assert_eq!(r.progress().event_seq, 5);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn failed_epoch_foreground_keeps_live_processes_charged() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    p.fail_after_spawn.store(true, Ordering::SeqCst);
    p.processes_alive.store(true, Ordering::SeqCst);
    let failed = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, None);
    assert_eq!(r.progress().allocated.cpu_milli, 2000);
    p.processes_alive.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    let failed = run(&r, target("a", Kind::Start, 4, 2)).await;
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released.unwrap().cpu_milli, 2000);
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    assert_eq!(r.progress().event_seq, 6);
    assert!(!inventory(&r).await[0].cleanup_pending);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn failed_epoch_already_empty_settles_in_result_commit() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let w = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    let vm = p.instances.lock().unwrap()["a"].clone();
    vm.epoch.store(w.epoch, Ordering::SeqCst);
    vm.status.store(5, Ordering::SeqCst);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &p).await;
    let failed = replay(&r, String::new()).await.results.remove(0);
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(
        failed.released,
        Some(Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 0
        })
    );
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    assert!(!inventory(&r).await[0].cleanup_pending);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn create_recovers_reserved_instance_without_another_create() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let w = prewrite(&r, create("new")).await;
    let vm = Arc::new(Vm {
        id: w.id.clone(),
        peer: Arc::downgrade(&peer),
        ..Default::default()
    });
    peer.instances
        .lock()
        .unwrap()
        .insert("new".into(), vm.clone());
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(inventory(&r).await[0].instance_id, w.id);
    assert_eq!(vm.epoch.load(Ordering::SeqCst), w.epoch);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(peer.removes.load(Ordering::SeqCst), 0);
    r.shutdown().await;
}

#[tokio::test]
async fn failed_launch_recovery_never_stops_a_different_epoch() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    let work = prewrite(&r, target("a", Kind::Start, 3, 1)).await;
    let vm = peer.instances.lock().unwrap()["a"].clone();
    vm.epoch.store(work.epoch, Ordering::SeqCst);
    vm.status.store(5, Ordering::SeqCst);
    peer.missing_evidence.store(true, Ordering::SeqCst);
    r.shutdown().await;
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(
        status(&r, &work.item).await,
        OperationProgressState::Finished
    );
    let results = replay(&r, String::new()).await.results;
    let failed = results
        .iter()
        .find(|r| r.operation_id == work.item.operation_id)
        .unwrap();
    assert_eq!(failed.error_code, "START_FAILED");
    assert_eq!(failed.released, None);
    assert!(inventory(&r).await[0].cleanup_pending);
    vm.epoch.store(work.epoch + 1, Ordering::SeqCst);
    vm.status.store(1, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    assert_eq!(vm.status.load(Ordering::SeqCst), 1);
    assert_eq!(r.progress().allocated.cpu_milli, 2000);
    assert_eq!(r.progress().event_seq, 3);
    assert_eq!(peer.starts.load(Ordering::SeqCst), 1);
    assert_eq!(peer.removes.load(Ordering::SeqCst), 0);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn partial_destroy_after_failed_start_releases_the_remaining_disk_once() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    peer.fail_start.store(true, Ordering::SeqCst);
    let failed = run(&r, target("a", Kind::Start, 3, 1)).await;
    assert!(inventory(&r).await[0].cleanup_pending);
    peer.remaining_disk.store(true, Ordering::SeqCst);
    run(&r, target("a", Kind::Destroy, 4, 2)).await;
    assert_eq!(r.progress().allocated.disk_bytes, 8000);
    assert_eq!(r.progress().allocated.cpu_milli, 0);
    peer.remaining_disk.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().allocated, Resources::default());
    assert_eq!(r.progress().event_seq, 5);
    let request = QueryOperationProgressRequest {
        runner_process_id: r.process_id().into(),
        org_id: failed.org_id.clone(),
        operation_id: failed.operation_id.clone(),
        attempt_no: failed.attempt_no,
    };
    let A::QueryOperationProgress(reply) =
        call(&r.session(), Q::QueryOperationProgress(request)).await
    else {
        panic!("expected progress for the failed Start")
    };
    assert_eq!(
        reply.progress.unwrap().decode_result().unwrap(),
        Some(failed)
    );
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn cleanup_cannot_claim_a_residual_after_partial_destroy() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("other")).await;
    peer.fail_start.store(true, Ordering::SeqCst);
    peer.remove_failed.store(true, Ordering::SeqCst);
    let failure = run(&r, create("a")).await;
    assert_eq!(failure.released, None);
    let scan =
        r.0.db
            .run(false, |tx| Ok(tx.observations(true)?.pop().unwrap()))
            .await
            .unwrap();

    // Destroy wins the Box between the maintenance scan and its claim.
    peer.remove_failed.store(false, Ordering::SeqCst);
    peer.remaining_disk.store(true, Ordering::SeqCst);
    let destroyed = run(&r, target("a", Kind::Destroy, 2, 1)).await;
    assert_eq!(destroyed.released.unwrap().disk_bytes, 0);
    let stale =
        r.0.db
            .run(false, move |tx| tx.claim_cleanup(scan))
            .await
            .unwrap();
    assert!(
        stale.is_none(),
        "stale scan still owns the released CPU and memory"
    );
    peer.remaining_disk.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    r.0.observe(true, false).await.unwrap();
    assert_eq!(Some(r.progress().allocated), create("other").reserved);
    assert_eq!(r.progress().event_seq, 4);
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn destroy_waits_for_process_evidence_before_releasing_once() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("a")).await;
    peer.missing_evidence.store(true, Ordering::SeqCst);
    let result = run(&r, target("a", Kind::Destroy, 2, 1)).await;
    assert_eq!(result.released, None);
    assert_eq!(Some(r.progress().allocated), create("a").reserved);
    peer.missing_evidence.store(false, Ordering::SeqCst);
    peer.processes_alive.store(true, Ordering::SeqCst);
    // Paused Tokio time can jump to the 30s maintenance sweep while SQLite
    // runs on its writer thread. Exercise the real 5s process-exit timeout.
    let owner = r.0.scheduler.owner("a");
    wait_for(|| owner.claim().is_some()).await;
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().event_seq, 1);
    assert_eq!(Some(r.progress().allocated), create("a").reserved);
    assert!(inventory(&r).await[0].cleanup_pending);
    peer.processes_alive.store(false, Ordering::SeqCst);
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().event_seq, 2);
    r.0.observe(true, false).await.unwrap();
    assert_eq!(r.progress().event_seq, 2);
    assert_eq!(r.progress().allocated, Resources::default());
    balanced(&r);
    r.shutdown().await;
}

#[tokio::test]
async fn writer_panic_ends_the_service_without_waiting_for_sigterm() {
    use tokio::signal::unix::{SignalKind, signal};
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let rt = Runtime(peer.clone());
    let r = Runner::register(
        cfg(&dir),
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer,
    )
    .await
    .unwrap();
    let service = r.clone();
    let term = signal(SignalKind::terminate()).unwrap();
    let task = tokio::spawn(async move { service.run_until_termination(term).await });
    wait_for(|| r.0.accepting()).await;
    assert!(
        r.0.db
            .run::<()>(false, |_| panic!("injected writer panic"))
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_secs(2), task)
            .await
            .expect("service still running")
            .unwrap()
            .is_err()
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_protects_a_bound_directory_missing_from_runtime() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let created = run(&r, create("a")).await;
    r.shutdown().await;
    drop(r);

    let home = dir.path().join("runtime");
    let bound = home.join("boxes").join(created.instance_id);
    let orphan = home.join("boxes/orphan");
    std::fs::create_dir_all(&bound).unwrap();
    std::fs::create_dir_all(&orphan).unwrap();
    let kernel = dir.path().join("kernel");
    std::fs::write(&kernel, b"\x7fELF").unwrap();
    let rt = LocalRuntime::open(
        boxlite::BoxliteOptions {
            home_dir: home,
            ..Default::default()
        },
        dir.path().join("cgroups"),
        kernel,
    )
    .await
    .unwrap();
    let r = Runner::register(
        cfg(&dir),
        async { Ok(Arc::new(rt) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        peer.clone(),
        peer,
    )
    .await
    .unwrap();
    assert!(bound.exists() && orphan.exists());
    r.recover().await.unwrap();
    assert!(bound.exists() && !orphan.exists());
    assert_eq!(inventory(&r).await[0].state(), InstanceState::PendingVerify);
    r.shutdown().await;
}
