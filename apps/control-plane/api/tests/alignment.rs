use cp_api::backend::{
    admission::{apply, reserve},
    alignment::adopt,
};
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::{CapacityBatch, CapacityEvent, CapacityKind, Item, ReservationRef},
    runner::RunnerLedger,
    samples::{State, host, unit},
    types::Resources,
};
use cp_valkey::{Effect, Valkey};
use uuid::Uuid;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn put(cache: &Valkey, key: Key<'_>, fields: Fields) -> Test {
    let cmd = redis::cmd("HSET")
        .arg(key.name("local")?)
        .arg(fields)
        .clone();
    cache
        .pipeline(vec![cmd], Effect::Write)
        .await?
        .remove(0)
        .extract_error()?;
    Ok(())
}

async fn ledger(cache: &Valkey, runner: &str) -> Test<RunnerLedger> {
    let cmd = redis::cmd("HGETALL")
        .arg(Key::Ledger(runner).name("local")?)
        .clone();
    let rows = cache.pipeline(vec![cmd], Effect::Read).await?;
    Ok(RunnerLedger::read(&redis::from_redis_value(&rows[0])?)?)
}

fn estimate() -> Resources {
    Resources {
        cpu_milli: 500,
        memory_mib: 256,
        disk_bytes: 256,
    }
}

async fn hold(cache: &Valkey, runner: &str, org: &str, seq: u64) -> Test<CapacityEvent> {
    let r = ReservationRef {
        org_id: org.into(),
        operation_id: Uuid::new_v4().to_string(),
        attempt_no: 1,
        box_id: format!("box-{seq}"),
        hold_id: format!("hold-{seq}"),
        region_id: "us-east5".into(),
        runner_id: runner.into(),
        host_epoch: 1,
        stream_epoch: 1,
        ledger_epoch: 1,
        policy_version: 1,
        requested: Some(unit()),
        startup_estimate: Some(estimate()),
    };
    let item = Item {
        reservation: Some(r.clone()),
        request_hash: "test".into(),
        control_rev: 1,
        ..Default::default()
    };
    assert!(reserve(cache, &item, true).await?.is_none());
    Ok(CapacityEvent {
        event_seq: seq,
        operation_id: r.operation_id,
        attempt_no: r.attempt_no,
        hold_id: r.hold_id,
        box_id: r.box_id,
        org_id: r.org_id,
        resources: r.requested,
        origin_host_epoch: r.host_epoch,
        origin_ledger_epoch: r.ledger_epoch,
        kind: CapacityKind::Accept as i32,
    })
}

#[tokio::test]
#[ignore = "requires an isolated Envoy CP_VALKEY_URL"]
async fn physical_samples_never_skip_events_or_retire_in_flight_holds() -> Test {
    let url = url::Url::parse(&std::env::var("CP_VALKEY_URL")?)?;
    assert_eq!(url.scheme(), "redis");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none() && url.fragment().is_none());
    let c = Valkey::connect(url.as_str(), &Default::default()).await?;
    let org = Uuid::new_v4().to_string();
    let id = Uuid::new_v4().to_string();
    let runner = id.as_str();
    let snapshot = Key::Snapshot(runner);
    let (mut i, mut s, mut l) = host(chrono::Utc::now().timestamp_millis() as u64, State::Ready);
    i.runner_id = id.clone();
    s.runner_id = id.clone();
    l.runner_id = id.clone();
    put(&c, Key::Registration(runner), i.fields()?).await?;
    put(&c, snapshot, s.fields()?).await?;
    put(&c, Key::Ledger(runner), l.fields()?).await?;
    put(
        &c,
        Key::Quota("07", &org),
        Fields::from([
            ("granted".into(), "3".into()),
            ("held".into(), "0".into()),
            ("used".into(), "0".into()),
            ("quota_version".into(), "1".into()),
        ]),
    )
    .await?;
    let first = hold(&c, runner, &org, 1).await?;
    let second = hold(&c, runner, &org, 2).await?;
    let _in_flight = hold(&c, runner, &org, 3).await?;
    let before = ledger(&c, runner).await?;

    s.snapshot_seq = 2;
    s.heartbeat_seq = 2;
    s.event_seq = 2;
    s.sampled_through = 1;
    s.allocated = unit();
    put(&c, snapshot, s.fields()?).await?;
    assert_eq!(
        adopt(&c, runner).await.unwrap_err().code,
        "capacity_events_pending"
    );
    let mut batch = CapacityBatch {
        runner_id: id.clone(),
        host_epoch: 1,
        stream_epoch: 1,
        ledger_epoch: 1,
        events: vec![second.clone()],
    };
    assert_eq!(apply(&c, &batch).await?.applied_through, 0);
    assert_eq!(ledger(&c, runner).await?, before);
    batch.events.insert(0, first.clone());
    assert_eq!(apply(&c, &batch).await?.applied_through, 2);
    let after = ledger(&c, runner).await?;
    assert_eq!(after.held_estimate, before.held_estimate);
    let (a, b) = tokio::join!(adopt(&c, runner), adopt(&c, runner));
    assert_eq!((a?, b?), (2, 2));
    let aligned = ledger(&c, runner).await?;
    assert_eq!(aligned.revision, after.revision + 1);
    assert_eq!(aligned.held, unit());
    assert_eq!(aligned.allocated, unit().checked_add(unit()).unwrap());
    assert_eq!(
        aligned.held_estimate,
        estimate().checked_add(estimate()).unwrap()
    );
    assert_eq!(apply(&c, &batch).await?.applied_through, 2);
    assert_eq!(ledger(&c, runner).await?, aligned);

    for (field, value) in [
        ("snapshot_seq", "1"),
        ("sampled_through", "0"),
        ("sampled_through", "2"),
        ("applied_control_rev", "2"),
        ("host_epoch", "2"),
        ("stream_epoch", "2"),
        ("ledger_epoch", "2"),
        ("snapshot_valid_until_ms", "1"),
    ] {
        let mut wrong = s.fields()?;
        wrong.insert(field.into(), value.into());
        put(&c, snapshot, wrong).await?;
        assert!(adopt(&c, runner).await.is_err());
        assert_eq!(ledger(&c, runner).await?, aligned);
    }

    // A partial release outside the sample retires CPU and RAM. Releasing a
    // covered allocation must leave the pending disk and in-flight hold intact.
    batch.events = vec![
        CapacityEvent {
            event_seq: 3,
            kind: CapacityKind::Release as i32,
            resources: Some(Resources {
                disk_bytes: 0,
                ..unit()
            }),
            ..second
        },
        CapacityEvent {
            event_seq: 4,
            kind: CapacityKind::Release as i32,
            ..first
        },
    ];
    assert_eq!(apply(&c, &batch).await?.applied_through, 4);
    let released = ledger(&c, runner).await?;
    assert_eq!(
        released.held_estimate,
        Resources {
            disk_bytes: 512,
            ..estimate()
        }
    );
    s.heartbeat_seq = 3;
    s.snapshot_seq = 3;
    s.event_seq = 4;
    s.sampled_through = 4;
    put(&c, snapshot, s.fields()?).await?;
    assert!(adopt(&c, runner).await.is_err());
    assert_eq!(ledger(&c, runner).await?, released);
    s.allocated = Resources {
        disk_bytes: 1024,
        ..Default::default()
    };
    put(&c, snapshot, s.fields()?).await?;
    assert_eq!(adopt(&c, runner).await?, 3);
    let done = ledger(&c, runner).await?;
    assert_eq!(done.held_estimate, estimate());
    assert_eq!(done.held, unit());
    assert_eq!(done.allocated, released.allocated);
    assert_eq!(done.applied_through, 4);
    assert!(i.can_create(&s, &done, chrono::Utc::now().timestamp_millis() as u64));
    c.close().await?;
    Ok(())
}
