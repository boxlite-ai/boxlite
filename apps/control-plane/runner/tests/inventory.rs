use cp_contracts::{rpc::*, samples::unit};
use cp_rpc::{Config, Connection, Pool};
use cp_runner::{Runner, Settings};
use prost::Message;
use std::{io, time::Duration};

const PRIVATE: &[u8] = b"tenant-supplied-command";
fn order(op: &str) -> Item {
    Item {
        reservation: Some(ReservationRef {
            org_id: "org".into(),
            operation_id: op.to_owned(),
            attempt_no: 1,
            box_id: format!("box-{op}"),
            hold_id: format!("hold-{op}"),
            region_id: "us-east5".into(),
            runner_id: "r7".into(),
            host_epoch: 1,
            ledger_epoch: 1,
            policy_version: 1,
            stream_epoch: 1,
            requested: Some(unit()),
            startup_estimate: Some(unit()),
        }),
        request_hash: "sample".into(),
        payload: PRIVATE.to_vec(),
        control_rev: 1,
        ..Default::default()
    }
}

async fn stop(link: &Connection, e: &Event) -> io::Result<()> {
    let r = RunnerResult::decode(e.result_bytes.as_slice())?;
    let route = RouteRef {
        org_id: r.org_id,
        box_id: r.box_id,
        runner_id: r.runner_id,
        host_epoch: r.host_epoch,
        owner_version: 1,
        box_version: 1,
        instance_id: r.instance_id,
        run_epoch: r.run_epoch.unwrap(),
        execution_id: None,
    };
    let reply = link
        .call(Call {
            method: Method::Stop as i32,
            items: vec![Item {
                route: Some(route),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await?;
    assert_eq!(reply.events[0].status, "STOPPED");
    Ok(())
}

#[tokio::test]
async fn paged_inventory_is_scoped_to_one_runner_incarnation() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("inventory.sqlite");
    let addr = ([127, 0, 0, 1], 0).into();
    let settings = Settings {
        startup: Duration::ZERO,
        ..Default::default()
    };
    let runner = Runner::open(&path, settings.clone()).await?;
    let server = runner.serve(addr).await?;
    let pool = Pool::new(Config::default())?;
    let link = pool.connection(server.addr()).await?;
    let empty = link.list_inventory(None, 512).await?;
    assert!(empty.entries.is_empty() && empty.next_cursor.is_none());
    for invalid in [0, 513, u32::MAX] {
        assert!(link.list_inventory(None, invalid).await.is_err());
    }
    assert!(
        link.list_inventory(Some("invalid".into()), 1)
            .await
            .is_err()
    );

    let a = link.create(vec![order("a")], None).await?;
    stop(&link, &a[0][1]).await?;
    let mut reject = order("reject");
    reject.required_caps = vec!["unknown".into()];
    assert_eq!(
        link.create(vec![reject], None).await?[0][0].status,
        "REJECTED"
    );
    let mut failure = order("fail");
    failure.payload = b"fail".to_vec();
    assert_eq!(
        link.create(vec![failure], None).await?[0][1].status,
        "FAILED"
    );
    let mut diskless = order("diskless");
    diskless
        .reservation
        .as_mut()
        .unwrap()
        .requested
        .as_mut()
        .unwrap()
        .disk_bytes = 0;
    let diskless = link.create(vec![diskless], None).await?;
    stop(&link, &diskless[0][1]).await?;
    link.create(vec![order("b")], None).await?;
    let first = link.list_inventory(None, 1).await?;
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries[0].state, "STOPPED");
    let cursor = first.next_cursor.unwrap();
    link.create(vec![order("c")], None).await?;
    let second = link.list_inventory(Some(cursor.clone()), 2).await?;
    assert_eq!(second, link.list_inventory(Some(cursor.clone()), 2).await?);
    assert!(second.next_cursor.is_none());
    assert_eq!(second.entries.len(), 1);
    let b = &second.entries[0];
    assert!(b.accepted_seq > first.entries[0].accepted_seq);
    assert_eq!(b.state, "STARTED");
    assert_eq!(b.reservation.as_ref().unwrap().operation_id, "b");
    assert!(
        !second
            .encode_to_vec()
            .windows(PRIVATE.len())
            .any(|bytes| bytes == PRIVATE)
    );
    assert_eq!(link.list_inventory(None, 512).await?.entries.len(), 3);

    let other = Runner::open(
        dir.path().join("other"),
        Settings {
            runner_id: "other".into(),
            ..settings.clone()
        },
    )
    .await?;
    let other_server = other.serve(addr).await?;
    let other_link = pool.connection(other_server.addr()).await?;
    assert!(
        other_link
            .list_inventory(Some(cursor.clone()), 1)
            .await
            .is_err()
    );
    other_server.shutdown().await?;
    other.shutdown().await;
    server.shutdown().await?;
    runner.shutdown().await;
    drop(runner);

    let restarted = Runner::open(
        &path,
        Settings {
            host_epoch: 2,
            ..settings
        },
    )
    .await?;
    let server = restarted.serve(addr).await?;
    let link = pool.connection(server.addr()).await?;
    assert!(link.list_inventory(Some(cursor), 1).await.is_err());
    let all = link.list_inventory(None, 512).await?;
    assert_eq!(all.host_epoch, 2);
    assert_eq!(all.entries.len(), 3);
    assert_eq!(all.entries[0].reservation.as_ref().unwrap().host_epoch, 1);
    assert_eq!(all.entries[1], *b);
    server.shutdown().await?;
    restarted.shutdown().await;
    pool.close().await;
    Ok(())
}
