use cp_api::backend::admission::*;
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::{CapacityBatch, CapacityEvent, CapacityKind, Item, ReservationRef},
    samples::{State, host, queued, unit},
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

#[tokio::test]
#[ignore = "requires isolated CP_VALKEY_URL"]
async fn admission_queue_rebind_and_reconcile() -> Result<(), Box<dyn std::error::Error>> {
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
            ("granted".into(), "2".into()),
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
