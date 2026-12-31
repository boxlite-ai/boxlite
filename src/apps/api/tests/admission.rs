use cp_api::backend::admission::*;
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::{CapacityBatch, CapacityEvent, CapacityKind, Item, ReservationRef},
    samples::{State, host, queued, unit},
    scheduling::CreateOperation,
};
use cp_valkey::{Config, Effect, Valkey};
use redis::cmd;
use serde_json::json;
use uuid::Uuid;

fn order(org: &str, runner: &str) -> Item {
    Item {
        reservation: Some(ReservationRef {
            org_id: org.into(),
            runner_id: runner.into(),
            operation_id: Uuid::new_v4().to_string(),
            box_id: "box-a".into(),
            attempt_no: 1,
            hold_id: "hold-a".into(),
            host_epoch: 1,
            stream_epoch: 1,
            ledger_epoch: 1,
            policy_version: 1,
            region_id: "us-east5".into(),
            requested: Some(unit()),
            startup_estimate: Some(unit()),
        }),
        request_hash: "test".into(),
        control_rev: 1,
        required_caps: vec!["isolation".into()],
        ..Default::default()
    }
}

async fn write(cache: &Valkey, key: Key<'_>, fields: Fields) {
    let mut write = cmd("HSET");
    write.arg(key.name("local").unwrap());
    for (name, value) in fields {
        write.arg(name).arg(value);
    }
    cache
        .pipeline(vec![write], Effect::Write)
        .await
        .unwrap()
        .remove(0)
        .extract_error()
        .unwrap();
}

async fn counter(cache: &Valkey, key: Key<'_>, field: &str) -> u64 {
    let value = cache
        .pipeline(
            vec![
                cmd("HGET")
                    .arg(key.name("local").unwrap())
                    .arg(field)
                    .clone(),
            ],
            Effect::Read,
        )
        .await
        .unwrap();
    redis::from_redis_value(&value[0]).unwrap()
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn setup(granted: u64) -> Result<(Valkey, String, String, String)> {
    let url = url::Url::parse(&std::env::var("CP_VALKEY_URL")?)?;
    assert_eq!(url.scheme(), "redis");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    let cache = Valkey::connect(url.as_str(), &Config::default()).await?;
    let org = Uuid::new_v4().to_string();
    let runner = Uuid::new_v4().to_string();
    let quota = Key::Quota("07", &org);
    let limit = Key::QueueLimit("07", &org);
    write(
        &cache,
        quota,
        Fields::from([
            ("granted".into(), granted.to_string()),
            ("held".into(), "0".into()),
            ("used".into(), "0".into()),
            ("quota_version".into(), "1".into()),
        ]),
    )
    .await;
    write(
        &cache,
        limit,
        Fields::from([
            ("limit_version".into(), "1".into()),
            ("queue_granted".into(), "1".into()),
            ("queued_count".into(), "0".into()),
        ]),
    )
    .await;
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let (mut i, mut s, mut l) = host(now, State::Ready);
    i.runner_id = runner.clone();
    s.runner_id = runner.clone();
    l.runner_id = runner.clone();
    write(&cache, Key::Registration(&runner), i.fields()?).await;
    write(&cache, Key::Snapshot(&runner), s.fields()?).await;
    write(&cache, Key::Ledger(&runner), l.fields()?).await;

    Ok((cache, org, runner, url.to_string()))
}

fn waiting(item: &Item) -> CreateOperation {
    let r = item.reservation.as_ref().unwrap();
    let mut op = queued(0, chrono::Utc::now().timestamp_millis() as u64);
    op.org_id = r.org_id.clone();
    op.operation_id = r.operation_id.clone();
    op.box_id = r.box_id.clone();
    op.request_hash = item.request_hash.clone();
    op.deadline_ms = None;
    op
}

async fn saved(cache: &Valkey, key: Key<'_>) -> Result<CreateOperation> {
    let rows = cache
        .pipeline(
            vec![cmd("HGETALL").arg(key.name("local")?).clone()],
            Effect::Read,
        )
        .await?;
    Ok(CreateOperation::read(&redis::from_redis_value(&rows[0])?)?)
}

async fn ttl(cache: &Valkey, key: Key<'_>) -> Result<i64> {
    let reply = cache
        .eval(
            "return redis.call('PTTL',KEYS[1])",
            &[&key.name("local")?],
            &[],
        )
        .await?;
    Ok(redis::from_redis_value(&reply)?)
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn admission_queue_rebind_and_reconcile() -> Result<()> {
    let (cache, org, runner, _) = setup(2).await?;
    let quota = Key::Quota("07", &org);
    let limit = Key::QueueLimit("07", &org);
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let (_, mut s, _) = host(now, State::Ready);
    s.runner_id = runner.clone();
    for (cpu, disk) in [(s.physical.cpu_milli, 0), (0, s.physical.disk_bytes)] {
        let mut busy = s.clone();
        busy.pending_start.cpu_milli = cpu;
        busy.pending_write_bytes = disk;
        write(&cache, Key::Snapshot(&runner), busy.fields()?).await;
        let error = reserve(&cache, &order(&org, &runner), true)
            .await
            .unwrap_err();
        assert_eq!(error.code, "host_unavailable");
        assert_eq!(counter(&cache, quota, "held").await, 0);
    }
    write(&cache, Key::Snapshot(&runner), s.fields()?).await;

    let mut queue = queued(1, now);
    queue.org_id = org.clone();
    queue.operation_id = Uuid::new_v4().to_string();
    enqueue(&cache, queue.clone(), true, &org, 5000, 10).await?;
    assert_eq!(counter(&cache, quota, "held").await, 0);
    assert_eq!(counter(&cache, limit, "queued_count").await, 1);
    assert!(cancel(&cache, &queue, "not-owner").await.is_err());
    cancel(&cache, &queue, &org).await?;
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);

    let mut first = order(&org, &Uuid::new_v4().to_string());
    let mut next = first.clone();
    let r = next.reservation.as_mut().unwrap();
    r.runner_id = runner.clone();
    r.attempt_no = 2;
    r.hold_id = "hold-b".into();
    let event = CapacityEvent {
        event_seq: 1,
        operation_id: r.operation_id.clone(),
        attempt_no: r.attempt_no,
        hold_id: r.hold_id.clone(),
        box_id: r.box_id.clone(),
        org_id: org.clone(),
        resources: r.requested,
        origin_host_epoch: 1,
        origin_ledger_epoch: 1,
        kind: CapacityKind::Accept as i32,
    };
    let (winner, _) = reserve_candidates(&cache, &[first.clone(), next.clone()], true).await?;
    assert_eq!(winner, 1);
    assert_eq!(counter(&cache, quota, "held").await, 1);
    assert_eq!(
        reserve(&cache, &first, true).await.unwrap_err().code,
        "idempotency_in_progress"
    );
    first.request_hash = "different".into();
    assert_eq!(
        reserve(&cache, &first, true).await.unwrap_err().code,
        "idempotency_request_mismatch"
    );
    let ledger = Key::Ledger(&runner);
    assert_eq!(counter(&cache, ledger, "held_cpu_milli").await, 1000);
    let mut batch = CapacityBatch {
        runner_id: runner.clone(),
        host_epoch: 1,
        stream_epoch: 1,
        ledger_epoch: 1,
        events: vec![CapacityEvent {
            event_seq: 2,
            ..event.clone()
        }],
    };
    assert_eq!(apply(&cache, &batch).await?.applied_through, 0);
    batch.events.insert(0, event);
    assert!(apply(&cache, &batch).await.is_err());
    assert_eq!(counter(&cache, ledger, "applied_through").await, 0);
    batch.events.truncate(1);
    assert_eq!(apply(&cache, &batch).await?.applied_through, 1);
    assert_eq!(apply(&cache, &batch).await?.applied_through, 1);
    assert_eq!(counter(&cache, ledger, "held_cpu_milli").await, 0);
    assert_eq!(counter(&cache, ledger, "allocated_cpu_milli").await, 1000);
    let response = json!({"box_id":"box-a"});
    settle(&cache, &next, &response, true).await?;
    settle(&cache, &next, &response, true).await?;
    assert_eq!(reserve(&cache, &next, true).await?, Some(response));
    assert_eq!(counter(&cache, quota, "used").await, 1);
    assert_eq!(counter(&cache, quota, "held").await, 0);

    let second = order(&org, &runner);
    let r = second.reservation.as_ref().unwrap();
    queue.operation_id = r.operation_id.clone();
    queue.box_id = r.box_id.clone();
    enqueue(&cache, queue.clone(), true, &org, 5000, 10).await?;
    assert_eq!(counter(&cache, quota, "held").await, 0);
    assert!(dequeue(&cache, &second, &org, 2).await.is_err());
    dequeue(&cache, &second, &org, 1).await?;
    assert_eq!(counter(&cache, quota, "held").await, 1);
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    assert!(settle(&cache, &second, &json!({}), false).await.is_err());
    assert_eq!(counter(&cache, quota, "held").await, 1);
    batch.events = vec![CapacityEvent {
        event_seq: 2,
        operation_id: r.operation_id.clone(),
        hold_id: r.hold_id.clone(),
        attempt_no: 1,
        ..batch.events[0].clone()
    }];
    batch.events.push(CapacityEvent {
        event_seq: 3,
        kind: CapacityKind::Release as i32,
        ..batch.events[0].clone()
    });
    assert_eq!(apply(&cache, &batch).await?.applied_through, 3);
    settle(&cache, &second, &json!({}), false).await?;
    assert_eq!(counter(&cache, quota, "held").await, 0);
    assert_eq!(counter(&cache, quota, "used").await, 1);
    cache.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn last_grant_and_last_queue_position_have_one_winner() -> Result<()> {
    let (a, org, runner, url) = setup(1).await?;
    let b = Valkey::connect(&url, &Config::default()).await?;
    let quota = Key::Quota("07", &org);
    let limit = Key::QueueLimit("07", &org);
    let x = order(&org, &runner);
    let y = order(&org, &runner);
    let (left, right) = tokio::join!(
        enqueue(&a, waiting(&x), true, "pod-a", 5000, 0),
        enqueue(&b, waiting(&y), true, "pod-b", 5000, 0)
    );
    let (queued, pod) = match (left, right) {
        (Ok(None), Err(e)) if e.code == "resource_exhausted" => (waiting(&x), "pod-a"),
        (Err(e), Ok(None)) if e.code == "resource_exhausted" => (waiting(&y), "pod-b"),
        other => panic!("queue contention {other:?}"),
    };
    assert_eq!(counter(&a, limit, "queued_count").await, 1);
    assert_eq!(counter(&b, quota, "held").await, 0);
    assert_eq!(
        enqueue(&b, queued.clone(), true, "pod-c", 0, 0)
            .await
            .unwrap_err()
            .code,
        "idempotency_in_progress"
    );
    cancel(&a, &queued, pod).await?;
    assert_eq!(counter(&a, limit, "queued_count").await, 0);

    let x = order(&org, &runner);
    let y = order(&org, &runner);
    let (left, right) = tokio::join!(reserve(&a, &x, true), reserve(&b, &y, true));
    let winner = match (left, right) {
        (Ok(None), Err(e)) if e.code == "resource_exhausted" => x,
        (Err(e), Ok(None)) if e.code == "resource_exhausted" => y,
        other => panic!("quota contention {other:?}"),
    };
    let wait = waiting(&winner);
    let key = Key::Operation("07", &wait.operation_id);
    assert_eq!(ttl(&b, key).await?, -1);
    assert_eq!(counter(&a, quota, "held").await, 1);
    assert_eq!(
        counter(&a, Key::Ledger(&runner), "held_cpu_milli").await,
        1000
    );
    let response = json!({"box_id":"box-a"});
    settle(&a, &winner, &response, true).await?;
    assert!((86_390_000..=86_400_000).contains(&ttl(&b, key).await?));
    assert_eq!(reserve(&b, &winner, true).await?, Some(response.clone()));
    assert_eq!(
        enqueue(&b, wait, true, "pod-c", 0, 0).await?,
        Some(response)
    );
    assert_eq!(counter(&a, quota, "held").await, 0);
    assert_eq!(counter(&a, quota, "used").await, 1);
    assert_eq!(counter(&a, limit, "queued_count").await, 0);
    a.close().await?;
    b.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn keyed_pods_race_between_enqueue_and_immediate_reservation() -> Result<()> {
    let (a, org, runner, url) = setup(1).await?;
    let b = Valkey::connect(&url, &Config::default()).await?;
    let item = order(&org, &runner);
    let (left, right) = tokio::join!(
        enqueue(&a, waiting(&item), true, "pod-c", 5000, 0),
        reserve(&b, &item, true)
    );
    let held = match (left, right) {
        (Ok(None), Err(e)) if e.code == "idempotency_in_progress" => 0,
        (Err(e), Ok(None)) if e.code == "idempotency_in_progress" => 1,
        other => panic!("same operation {other:?}"),
    };
    assert_eq!(counter(&a, Key::Quota("07", &org), "held").await, held);
    assert_eq!(
        counter(&b, Key::QueueLimit("07", &org), "queued_count").await,
        1 - held
    );
    assert_eq!(
        counter(&a, Key::Ledger(&runner), "held_cpu_milli").await,
        held * 1000
    );
    let mut changed = waiting(&item);
    changed.request_hash = "different".into();
    assert_eq!(
        enqueue(&a, changed, true, "pod-a", 0, 0)
            .await
            .unwrap_err()
            .code,
        "idempotency_request_mismatch"
    );
    a.close().await?;
    b.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn requeue_checks_both_slots_and_preserves_the_first_deadline() -> Result<()> {
    let (cache, org, runner, _) = setup(1).await?;
    let pod = Uuid::new_v4().to_string();
    let previous = order(&org, &Uuid::new_v4().to_string());
    let r = previous.reservation.as_ref().unwrap();
    let quota = Key::Quota("07", &org);
    let limit = Key::QueueLimit("07", &org);
    let key = Key::Operation("07", &r.operation_id);
    let host = Key::Hold(&r.runner_id, &r.operation_id, 1);
    let mut first = waiting(&previous);
    first.deadline_ms = Some(chrono::Utc::now().timestamp_millis() as u64 + 15_000);
    enqueue(&cache, first.clone(), false, &pod, 30_000, 10).await?;
    let initial = saved(&cache, key).await?;
    assert_eq!(initial.deadline_ms, first.deadline_ms);
    assert_eq!(ttl(&cache, key).await?, -1);
    assert_eq!(
        dequeue(&cache, &previous, &pod, 1).await.unwrap_err().code,
        "host_unavailable"
    );
    let released = saved(&cache, key).await?;
    assert_eq!((released.phase.as_str(), released.op_rev), ("release", 3));
    assert_eq!(ttl(&cache, key).await?, -1);
    assert_eq!(counter(&cache, quota, "held").await, 0);
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    assert!(
        requeue(&cache, &previous, &pod, 2, 60_000, 0)
            .await
            .is_err()
    );
    assert!(
        requeue(&cache, &previous, "another", 3, 60_000, 0)
            .await
            .is_err()
    );
    write(
        &cache,
        host,
        Fields::from([("state".into(), "held".into())]),
    )
    .await;
    assert!(
        requeue(&cache, &previous, &pod, 3, 60_000, 0)
            .await
            .is_err()
    );
    write(
        &cache,
        host,
        Fields::from([("state".into(), "closed".into())]),
    )
    .await;
    write(
        &cache,
        key,
        Fields::from([("returned_quota_id".into(), "wrong".into())]),
    )
    .await;
    assert!(
        requeue(&cache, &previous, &pod, 3, 60_000, 0)
            .await
            .is_err()
    );
    write(
        &cache,
        key,
        Fields::from([("returned_quota_id".into(), r.operation_id.clone())]),
    )
    .await;
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    requeue(&cache, &previous, &pod, 3, 60_000, 0).await?;
    assert!(
        requeue(&cache, &previous, &pod, 3, 60_000, 0)
            .await
            .is_err()
    );
    let returned = saved(&cache, key).await?;
    assert_eq!(returned.deadline_ms, initial.deadline_ms);
    assert!(returned.waiting(&pod, chrono::Utc::now().timestamp_millis() as u64));
    assert!(returned.runner_id.is_none() && returned.target_region_id.is_none());
    assert_eq!(
        (returned.op_rev, returned.round_id, returned.attempt_no),
        (4, 2, 1)
    );
    assert_eq!(counter(&cache, limit, "queued_count").await, 1);
    assert_eq!(counter(&cache, quota, "held").await, 0);
    assert!(cancel(&cache, &initial, &pod).await.is_err());
    assert!(dequeue(&cache, &previous, &pod, 4).await.is_err());
    let mut next = previous.clone();
    let binding = next.reservation.as_mut().unwrap();
    binding.attempt_no = 2;
    binding.runner_id = runner;
    binding.hold_id = "hold-b".into();
    dequeue(&cache, &next, &pod, 4).await?;
    let authorized = saved(&cache, key).await?;
    assert_eq!(
        (
            authorized.op_rev,
            authorized.round_id,
            authorized.attempt_no
        ),
        (6, 2, 2)
    );
    assert_eq!(authorized.phase, "authorized");
    assert_eq!(authorized.deadline_ms, initial.deadline_ms);
    assert_eq!(counter(&cache, quota, "held").await, 1);
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    cache.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn expiry_and_cancel_leave_unrelated_unkeyed_reservations_untouched() -> Result<()> {
    let (cache, org, runner, _) = setup(2).await?;
    let pod = Uuid::new_v4().to_string();
    let quota = Key::Quota("07", &org);
    let limit = Key::QueueLimit("07", &org);
    let held = order(&org, &runner);
    reserve(&cache, &held, false).await?;
    assert_eq!(
        reserve(&cache, &held, false).await.unwrap_err().code,
        "idempotency_outcome_unknown"
    );
    let other = order(&org, &runner);
    let waiting = waiting(&other);
    let key = Key::Operation("07", &waiting.operation_id);
    assert_eq!(
        enqueue(&cache, waiting.clone(), false, &pod, 5, 5)
            .await
            .unwrap_err()
            .code,
        "queue_timeout"
    );
    assert_eq!(ttl(&cache, key).await?, -2);
    enqueue(&cache, waiting.clone(), false, &pod, 100, 0).await?;
    assert!(
        enqueue(&cache, waiting.clone(), false, &pod, 100, 0)
            .await
            .is_err()
    );
    assert_eq!(counter(&cache, limit, "queued_count").await, 1);
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        dequeue(&cache, &other, &pod, 1).await.unwrap_err().code,
        "queue_timeout"
    );
    assert!(cancel(&cache, &waiting, &pod).await.is_err());
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    assert_eq!(counter(&cache, quota, "held").await, 1);
    let mut cancelled = waiting;
    cancelled.operation_id = Uuid::new_v4().to_string();
    enqueue(&cache, cancelled.clone(), false, &pod, 5000, 0).await?;
    cancel(&cache, &cancelled, &pod).await?;
    assert!(cancel(&cache, &cancelled, &pod).await.is_err());
    assert_eq!(counter(&cache, limit, "queued_count").await, 0);
    assert_eq!(counter(&cache, quota, "held").await, 1);
    assert_eq!(counter(&cache, quota, "used").await, 0);
    assert_eq!(
        counter(&cache, Key::Ledger(&runner), "held_cpu_milli").await,
        1000
    );
    reserve(&cache, &order(&org, &runner), false).await?;
    assert_eq!(counter(&cache, quota, "held").await, 2);
    cache.close().await?;
    Ok(())
}

// Forward the real connection handshake. Drop the first successful Lua reply
// between Envoy and the caller, after both the operation and counter changed.
async fn lose_reply(url: &str, item: &Item, queue: bool, keyed: bool) -> Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("redis://{}", listener.local_addr()?);
    let upstream = url::Url::parse(url)?.socket_addrs(|| None)?[0];
    assert!(upstream.ip().is_loopback());
    let (arm, armed) = tokio::sync::oneshot::channel();
    let relay = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await?;
        drop(listener);
        let mut server = TcpStream::connect(upstream).await?;
        tokio::select! {
            biased;
            result = armed => result.unwrap(),
            result = tokio::io::copy_bidirectional(&mut client, &mut server) => panic!("early disconnect {result:?}"),
        }
        let (mut rx, mut tx) = client.split();
        let (input, mut output) = server.split();
        let mut input = BufReader::new(input);
        let mut reply = [0; 8];
        tokio::select! {
            result = async {
                // A cache miss precedes execution. Forward it once so the
                // injection still drops precisely the committed write's reply.
                if input.fill_buf().await?.first() == Some(&b'-') {
                    let mut miss = Vec::new();
                    input.read_until(b'\n', &mut miss).await?;
                    assert!(matches!(miss.as_slice(),
                        b"-NOSCRIPT No matching script.\r\n" |
                        b"-NOSCRIPT No matching script. Please use EVAL.\r\n"));
                    tx.write_all(&miss).await?;
                }
                input.read_exact(&mut reply).await
            } => { result?; },
            result = tokio::io::copy(&mut rx, &mut output) => panic!("lost request {result:?}"),
        }
        assert_eq!(&reply, b"$2\r\nok\r\n");
        client.shutdown().await
    });
    let broken = Valkey::connect(&endpoint, &Config::default()).await?;
    arm.send(()).unwrap();
    let result = if queue {
        enqueue(&broken, waiting(item), keyed, "owner", 5000, 0).await
    } else {
        reserve(&broken, item, keyed).await
    };
    relay.await??;
    assert_eq!(result.unwrap_err().code, "idempotency_outcome_unknown");
    broken.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn lost_script_replies_do_not_repeat_either_admission_path() -> Result<()> {
    for (queue, keyed) in [(false, false), (false, true), (true, false), (true, true)] {
        let (cache, org, runner, url) = setup(1).await?;
        let item = order(&org, &runner);
        let r = item.reservation.as_ref().unwrap();
        lose_reply(&url, &item, queue, keyed).await?;
        let operation = Key::Operation("07", &r.operation_id);
        let previous = saved(&cache, operation).await?;
        assert_eq!(previous.phase, if queue { "queued" } else { "bound" });
        let retry = if queue {
            reserve(&cache, &item, keyed).await
        } else {
            enqueue(&cache, waiting(&item), keyed, "replacement", 5000, 0).await
        };
        assert_eq!(
            retry.unwrap_err().code,
            if keyed {
                "idempotency_in_progress"
            } else {
                "idempotency_outcome_unknown"
            }
        );
        assert_eq!(saved(&cache, operation).await?, previous);
        assert_eq!(
            counter(&cache, Key::Quota("07", &org), "held").await,
            u64::from(!queue)
        );
        assert_eq!(
            counter(&cache, Key::QueueLimit("07", &org), "queued_count").await,
            u64::from(queue)
        );
        assert_eq!(
            counter(&cache, Key::Ledger(&runner), "held_cpu_milli").await,
            0
        );
        assert_eq!(ttl(&cache, operation).await?, -1);
        cache.close().await?;
    }
    Ok(())
}
