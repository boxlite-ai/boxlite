use super::*;
use cp_contracts::redis::native::RunnerSnapshot;
use cp_contracts::redis::{Fields, HashRecord};

pub(super) fn snapshot(peer: &Peer) -> Fields {
    let beats = peer.beats.lock().unwrap();
    let beat = beats.last().unwrap();
    let mut lines = beat.split("\r\n").skip_while(|s| *s != "HSET").skip(3);
    let mut fields = Fields::new();
    while lines.next().is_some_and(|l| l.starts_with('$')) {
        let name = lines.next().unwrap();
        assert!(lines.next().unwrap().starts_with('$'));
        assert!(
            fields
                .insert(name.to_owned(), lines.next().unwrap().to_owned())
                .is_none()
        );
    }
    fields
}

#[tokio::test]
async fn native_snapshot_decodes_without_synthetic_disk_fields() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    let fields = snapshot(&peer);
    let sample = RunnerSnapshot::read(&fields).unwrap();
    assert_eq!(fields.len(), 60);
    assert_eq!(sample.heartbeat_at_ms, sample.snapshot_at_ms);
    assert_eq!(
        sample.heartbeat_valid_until_ms,
        sample.snapshot_at_ms + 60_000
    );
    assert_eq!(sample.ledger_epoch, 8);
    for field in [
        "host_overhead_disk_bytes",
        "reserved_disk_bytes",
        "host_epoch",
    ] {
        assert!(!fields.contains_key(field));
    }
    let mut incomplete = fields;
    incomplete.insert("orphan_candidates".into(), "7".into());
    assert_eq!(
        RunnerSnapshot::read(&incomplete).unwrap().orphan_candidates,
        None
    );
    incomplete.remove("usage_disk_bytes");
    assert!(RunnerSnapshot::read(&incomplete).is_err());
    runner.shutdown().await;
}

#[tokio::test]
async fn native_heartbeat_sends_one_bounded_pipeline_and_checks_middle_replies() {
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let sink = RedisHeartbeat::connect(&url).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    let batch = |count| {
        (0..count)
            .map(|i| {
                let mut cmd = redis::cmd("ZREM");
                cmd.arg("index").arg(i);
                cmd
            })
            .collect()
    };
    let error = sink.send(batch(260)).await.unwrap_err();
    assert!(matches!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<cp_valkey::Error>()),
        Some(cp_valkey::Error::InvalidCommand)
    ));

    // Withhold every reply until all commands arrive. Splitting the batch would stall.
    let server = async {
        let mut decoder = Default::default();
        for i in 0..259 {
            let frame = redis::parse_redis_value_async(&mut decoder, &mut stream)
                .await
                .unwrap();
            let args: Vec<String> = redis::from_redis_value(&frame).unwrap();
            assert_eq!(args, ["ZREM", "index", &i.to_string()]);
        }
        let replies = format!(":1\r\n-WRONGTYPE invalid index\r\n{}", ":1\r\n".repeat(257));
        stream.write_all(replies.as_bytes()).await.unwrap();
    };
    let (result, served) = tokio::join!(
        sink.send(batch(259)),
        timeout(Duration::from_secs(3), server)
    );
    served.unwrap();
    let error = result.unwrap_err();
    let cause = error
        .get_ref()
        .unwrap()
        .downcast_ref::<redis::RedisError>()
        .unwrap();
    assert_eq!(cause.code(), Some("WRONGTYPE"));
}

#[tokio::test]
#[ignore = "requires isolated loopback CP_VALKEY_URL through Envoy"]
async fn native_pipeline_replaces_process_evidence_in_valkey() {
    use cp_contracts::redis::Key;
    use redis::AsyncCommands;
    let url = std::env::var("CP_VALKEY_URL").unwrap();
    let endpoint: std::net::SocketAddr = url.strip_prefix("redis://").unwrap().parse().unwrap();
    assert!(endpoint.ip().is_loopback() && endpoint.port() > 0);
    let mut cache = redis::Client::open(url.as_str())
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let mut settings = cfg(&dir);
    settings.environment = uuid::Uuid::new_v4().to_string();
    let key = Key::Snapshot(&settings.registration.runner_id)
        .name(&settings.environment)
        .unwrap();
    let index = Key::AutoStop(&settings.registration.runner_id)
        .name(&settings.environment)
        .unwrap();
    cache
        .hset_multiple::<_, _, _, ()>(
            &key,
            &[
                ("draining_reason", "retire"),
                ("applied_control_rev", "99"),
                ("runner_process_id", "old"),
                ("reserved_disk_bytes", "7"),
                ("orphan_candidates", "7"),
            ],
        )
        .await
        .unwrap();
    let runner = Runner::register(
        settings,
        async { Ok(Arc::new(Runtime(peer.clone())) as Arc<dyn InstanceRuntime>) },
        peer.clone(),
        Arc::new(RedisHeartbeat::connect(&url).await.unwrap()),
        peer.clone(),
    )
    .await
    .unwrap();
    let fields: Fields = cache.hgetall(&key).await.unwrap();
    let s = RunnerSnapshot::read(&fields).unwrap();
    assert_eq!(s.runner_process_id, runner.process_id());
    assert_eq!(
        s.applied_control_rev,
        Some(runner.progress().control.control_version)
    );
    assert!(!fields.contains_key("draining_reason"));
    assert_eq!(s.orphan_candidates, None);
    assert_eq!(s.reserved.disk_bytes, 0);
    assert!(!s.accepting_create);

    // Fail ZADD while the snapshot still succeeds. Acknowledging that batch loses box-000.
    let pending = |i| {
        runner.activity().running(&Work {
            item: create(&format!("box-{i:03}")),
            id: format!("instance-{i}"),
            epoch: 1,
            before: String::new(),
            resources: Resources::default(),
            idle_ms: 30_000,
        });
    };
    pending(0);
    cache.set::<_, _, ()>(&index, "wrong type").await.unwrap();
    assert!(runner.0.publish(2, false).await.is_err());
    assert_eq!(
        cache
            .hget::<_, _, u64>(&key, "heartbeat_seq")
            .await
            .unwrap(),
        2
    );
    for i in 1..=256 {
        pending(i);
    }
    // DEL + 256 deadlines + HSET + HDEL. The final deadline belongs to the next batch.
    runner.0.publish(3, true).await.unwrap();
    assert_eq!(cache.zcard::<_, usize>(&index).await.unwrap(), 256);
    runner.0.publish(4, false).await.unwrap();
    assert_eq!(cache.zcard::<_, usize>(&index).await.unwrap(), 257);
    runner.shutdown().await;
    cache.del::<_, ()>(&index).await.unwrap();
    cache.del::<_, ()>(&key).await.unwrap();
}

fn position(stream_epoch: u64, ledger_epoch: u64, acked_seq: u64) -> CapacityPosition {
    CapacityPosition {
        stream_epoch,
        acked_seq,
        ledger_epoch,
    }
}

#[tokio::test]
async fn delayed_ack_does_not_prune_the_new_ledger() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    run(&runner, create("box")).await;
    let stream = runner.progress().stream_epoch;
    let session = runner.session();
    let poll = |epoch, ack| {
        Q::PollRunner(PollRunnerRequest {
            runner_process_id: runner.process_id().into(),
            ledger_epoch: epoch,
            position: Some(position(stream, ack, 1)),
            ..Default::default()
        })
    };
    call(&session, poll(12, 8)).await;
    assert_eq!(runner.progress().acked_seq, 0);
    call(
        &session,
        Q::Submit(SubmitRequest {
            target_runner_process_id: runner.process_id().into(),
            position: Some(position(stream, 8, 1)),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(runner.progress().acked_seq, 0);
    let events = runner.0.attach(true, 0).await.unwrap();
    assert_eq!(events[0].ledger_epoch, 12);
    assert_eq!(events[0].runner_process_id, runner.process_id());
    peer.ack.store(1, Ordering::SeqCst);
    assert!(!runner.0.report().await.unwrap());
    assert_eq!(runner.progress().ledger_epoch, 12);
    assert_eq!(runner.progress().acked_seq, 0);
    call(&session, poll(12, 12)).await;
    assert_eq!(runner.progress().acked_seq, 1);
    runner.shutdown().await;
}

#[tokio::test]
async fn retry_registration_keeps_the_boot_identity_and_unpaid_events() {
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    run(&r, create("box")).await;
    r.shutdown().await;
    drop(r);
    peer.stale_registration.store(true, Ordering::SeqCst);
    let r = timeout(Duration::from_secs(5), open(cfg(&dir), &peer))
        .await
        .unwrap();
    let registrations = peer.registrations.lock().unwrap().clone();
    assert_eq!(registrations.len(), 3);
    assert_eq!(registrations[0].boot_seq, 1);
    assert_eq!(registrations[1].boot_seq, 2);
    assert_eq!(registrations[1], registrations[2]);
    assert_eq!(r.progress().acked_seq, 0);
    r.shutdown().await;
}

#[tokio::test]
async fn initialized_volume_cannot_reset_a_missing_journal() {
    let dir = TempDir::new().unwrap();
    let settings = cfg(&dir);
    let p = Arc::new(Peer::default());
    let r = open(settings.clone(), &p).await;
    r.shutdown().await;
    drop(r);
    std::fs::rename(&settings.journal, dir.path().join("saved.sqlite")).unwrap();
    let result = Runner::register(
        settings.clone(),
        async { panic!("opened runtime") },
        p.clone(),
        p.clone(),
        p.clone(),
    )
    .await;
    assert!(result.is_err());
    assert!(!settings.journal.exists());
    assert_eq!(p.registrations.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_load_invalidates_an_inflight_heartbeat() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    assert!(r.0.accepting());
    p.pause_host_read.store(true, Ordering::SeqCst);
    let mut publication = std::pin::pin!(r.0.publish(10, false));
    assert!(futures::poll!(&mut publication).is_pending());
    p.missing_load.store(true, Ordering::SeqCst);
    r.0.refresh_load().await;
    assert!(!r.0.accepting());
    p.resume_host_read.notify_one();
    let result = publication.await;
    assert!(!r.0.accepting());
    assert!(result.is_err());
    p.missing_load.store(false, Ordering::SeqCst);
    r.0.refresh_load().await;
    r.0.publish(11, false).await.unwrap();
    assert!(r.0.accepting());
    r.shutdown().await;
}

#[tokio::test]
async fn missing_load_blocks_admission_and_disk_growth_preserves_compute_limits() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    p.missing_load.store(true, Ordering::SeqCst);
    let r = open(cfg(&dir), &p).await;
    assert!(p.beats.lock().unwrap().is_empty());
    assert!(!r.0.accepting());
    p.missing_load.store(false, Ordering::SeqCst);
    wait_for(|| !p.beats.lock().unwrap().is_empty()).await;
    assert!(p.beats.lock().unwrap()[0].contains("\r\nDEL\r\n"));
    assert!(r.0.accepting());
    let before = RunnerSnapshot::read(&snapshot(&p)).unwrap();
    assert_eq!(before.physical.disk_bytes, 1 << 40);
    p.disk_expanded.store(true, Ordering::SeqCst);
    r.0.refresh_load().await;
    r.0.publish(10, false).await.unwrap();
    let after = RunnerSnapshot::read(&snapshot(&p)).unwrap();
    assert_eq!(before.runner_id, after.runner_id);
    assert_eq!(before.runner_process_id, after.runner_process_id);
    assert_eq!(after.physical.disk_bytes, 2 << 40);
    assert_eq!(
        (after.physical.cpu_milli, after.physical.memory_mib),
        (before.physical.cpu_milli, before.physical.memory_mib)
    );
    assert!(r.0.accepting());
    let session = r.session();
    let mut oversized = create("oversized");
    oversized.reserved.as_mut().unwrap().cpu_milli = before.physical.cpu_milli;
    submit(&r, &session, vec![oversized]).await;
    assert_eq!(
        poll(&r, &session, 1000).await.receipts[0].reason(),
        Reject::PhysicalExceeded
    );
    p.missing_load.store(true, Ordering::SeqCst);
    r.0.refresh_load().await;
    assert!(r.0.publish(11, false).await.is_err());
    assert!(!r.0.accepting());
    r.shutdown().await;
}

#[tokio::test]
async fn sample_keeps_the_launch_totals_and_event_position_from_collection() {
    let dir = TempDir::new().unwrap();
    let p = Arc::new(Peer::default());
    let r = open(cfg(&dir), &p).await;
    run(&r, create("a")).await;
    run(&r, target("a", Kind::Stop, 2, 1)).await;
    p.block.store(true, Ordering::SeqCst);
    let session = r.session();
    submit(&r, &session, vec![target("a", Kind::Start, 3, 1)]).await;
    wait_for(|| r.progress().event_seq == 3).await;
    r.0.refresh_load().await;
    submit(&r, &session, vec![create("b")]).await;
    wait_for(|| r.progress().event_seq == 4).await;
    r.0.publish(10, false).await.unwrap();
    let snap = RunnerSnapshot::read(&snapshot(&p)).unwrap();
    assert_eq!((snap.sampled_through, snap.event_seq), (3, 4));
    assert_eq!(snap.pending_start.cpu_milli, 2000);
    assert_eq!(snap.pending_start.memory_mib, 4096);
    assert_eq!(snap.pending_start.disk_bytes, 0);
    r.0.refresh_load().await;
    r.0.publish(11, false).await.unwrap();
    let snap = RunnerSnapshot::read(&snapshot(&p)).unwrap();
    assert_eq!(snap.sampled_through, 4);
    assert_eq!(snap.pending_start.cpu_milli, 4000);
    assert_eq!(snap.pending_start.memory_mib, 8192);
    p.block.store(false, Ordering::SeqCst);
    p.release.notify_waiters();
    wait_for(|| r.progress().inflight == 0).await;
    assert_eq!(r.progress().pending_start, Resources::default());
    r.shutdown().await;
}
