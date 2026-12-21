use cp_contracts::rpc::*;
use cp_rpc::{Config, Pool};
use cp_runner::{Runner, Settings};
use std::io;
use std::time::Duration;

#[tokio::test]
async fn lost_terminal_recovered_after_disconnect() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("db");
    let runner = Runner::open(
        &path,
        Settings {
            startup: Duration::from_millis(50),
            ..Default::default()
        },
    )
    .await?;
    let pool = Pool::new(Config::default())?;
    let server = runner.serve(([127, 0, 0, 1], 0).into()).await?;
    let link = pool.connection(server.addr()).await?;
    let amount = Resources {
        cpu_milli: 1,
        memory_mib: 1,
        disk_bytes: 0,
    };
    let item = Item {
        reservation: Some(ReservationRef {
            org_id: "o".into(),
            operation_id: "op".into(),
            box_id: "box".into(),
            attempt_no: 1,
            hold_id: "h".into(),
            region_id: "us-east5".into(),
            runner_id: "r7".into(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            requested: Some(amount),
            startup_estimate: Some(amount),
        }),
        request_hash: "hash".into(),
        control_rev: 1,
        ..Default::default()
    };
    link.call(Call {
        method: Method::Submit as i32,
        items: vec![item.clone()],
        ..Default::default()
    })
    .await?;
    let ack = link
        .call(Call {
            method: Method::Events as i32,
            ..Default::default()
        })
        .await?;
    assert_eq!(ack.events[0].status, "ACK");
    assert_eq!(
        ack.events[0].capacity_batch.as_ref().unwrap().events.len(),
        1
    );
    server.shutdown().await?;
    runner.shutdown().await;
    drop(runner);
    let runner = Runner::open(&path, Settings::default()).await?;
    let server = runner.serve(([127, 0, 0, 1], 0).into()).await?;
    let link = pool.connection(server.addr()).await?;
    let recovered = link
        .call(Call {
            method: Method::GetResults as i32,
            items: vec![item.clone()],
            ..Default::default()
        })
        .await?;
    assert_eq!(recovered.events[0].status, "STARTED");
    let replay = link.create(vec![item], None).await?;
    assert_eq!(replay[0][1].result_bytes, recovered.events[0].result_bytes);
    assert_eq!(runner.progress().await?.event_seq, 1);
    server.shutdown().await?;
    runner.shutdown().await;
    pool.close().await;
    Ok(())
}
