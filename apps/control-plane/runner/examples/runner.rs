//! Local API stand-in exercising a real tarpc session and a file-backed Runner restart.
use cp_contracts::rpc::*;
use cp_rpc::{Config, Pool, Server};
use cp_runner::{Runner, Settings};
use prost::Message;
use std::{io, net::SocketAddr};

fn order(id: &str) -> Item {
    let resources = Resources {
        cpu_milli: 1000,
        memory_mib: 128,
        disk_bytes: 1024,
    };
    Item {
        reservation: Some(ReservationRef {
            org_id: "org".into(),
            operation_id: id.into(),
            box_id: format!("box-{id}"),
            attempt_no: 1,
            hold_id: format!("hold-{id}"),
            region_id: "us-east5".into(),
            runner_id: "r7".into(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            policy_version: 1,
            requested: Some(resources),
            startup_estimate: Some(resources),
        }),
        request_hash: format!("hash-{id}"),
        control_rev: 1,
        required_caps: vec!["isolation".into()],
        ..Default::default()
    }
}

fn rpc(method: Method, item: Item) -> Call {
    Call {
        method: method as i32,
        items: vec![item],
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("runner.sqlite");
    let runner = Runner::open(&file, Settings::default()).await?;
    let server = runner.serve(addr).await?;
    let pool = Pool::new(Config::default())?;
    let link = pool.connection(server.addr()).await?;

    let first = order("A");
    let mut second = order("B");
    second.payload = b"fail".to_vec();
    let batches = link.create(vec![first.clone(), second], None).await?;
    assert_eq!(batches[0][0].status, "ACK");
    assert_eq!(batches[0][1].status, "STARTED");
    assert_eq!(batches[1][0].status, "ACK");
    assert_eq!(batches[1][1].status, "FAILED");
    let raw = &batches[0][1].result_bytes;
    let result = RunnerResult::decode(raw.as_slice())?;
    let session = Item {
        route: Some(RouteRef {
            org_id: result.org_id,
            box_id: result.box_id,
            runner_id: result.runner_id,
            host_epoch: result.host_epoch,
            instance_id: result.instance_id,
            run_epoch: result.run_epoch.unwrap(),
            owner_version: 1,
            box_version: 1,
            execution_id: Some("e1".into()),
        }),
        payload: b"hello".to_vec(),
        ..Default::default()
    };
    assert_eq!(
        link.call(rpc(Method::Exec, session.clone())).await?.events[0].payload,
        b"hello"
    );
    assert_eq!(
        link.call(rpc(Method::Stop, session.clone())).await?.events[0].status,
        "STOPPED"
    );
    assert_eq!(
        link.call(rpc(Method::Stop, session)).await?.events[0].status,
        "STOPPED"
    );
    assert_eq!(runner.progress().await?.event_seq, 4);
    println!("A ACK STARTED, B ACK FAILED, exec hello, stop once");
    server.shutdown().await?;
    runner.shutdown().await;
    drop(runner);

    let restarted = Runner::open(&file, Settings::default()).await?;
    let server = restarted.serve(addr).await?;
    let link = pool.connection(server.addr()).await?;
    let replay = link.create(vec![first], None).await?;
    assert_eq!(replay[0][1].result_bytes, *raw);
    let api = Server::bind(addr, Config::default(), |call| async move {
        assert_eq!(call.method(), Method::ReportCapacity);
        let batch = call.capacity_batch.unwrap();
        assert_eq!(
            batch.events.iter().map(|e| e.event_seq).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        Ok(Reply {
            capacity_ack: Some(CapacityAck {
                runner_id: batch.runner_id,
                host_epoch: batch.host_epoch,
                ledger_epoch: batch.ledger_epoch,
                stream_epoch: batch.stream_epoch,
                applied_through: 4,
            }),
            ..Default::default()
        })
    })
    .await?;
    assert!(restarted.report_capacity(&pool, api.addr()).await?);
    assert!(!restarted.report_capacity(&pool, api.addr()).await?);
    let progress = restarted.progress().await?;
    assert_eq!(progress.acked_seq, 4);
    assert_eq!(
        progress.allocated,
        Resources {
            cpu_milli: 0,
            memory_mib: 0,
            disk_bytes: 1024
        }
    );
    println!("restart replay exact, capacity confirmed 4/4, stopped disk retained");
    pool.close().await;
    api.shutdown().await?;
    server.shutdown().await?;
    restarted.shutdown().await;
    directory.close()?;
    Ok(())
}
