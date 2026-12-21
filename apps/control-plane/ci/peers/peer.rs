//! Compiled as a temporary cp-runner binary in each version's workspace.
use cp_contracts::rpc::{Call, Item, Method, ReservationRef, Resources, RunnerResult};
use cp_rpc::{Config, Pool};
use cp_runner::{Runner, Settings};
use prost::Message;
use std::{env, io, net::SocketAddr, time::Duration};
use tokio::{process::Command, time::timeout};

const NAME: &str = env!("CARGO_BIN_NAME");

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

async fn client(address: SocketAddr) -> io::Result<()> {
    assert!(address.ip().is_loopback());
    let pool = Pool::new(Config::default())?;
    let link = pool.connection(address).await?;
    let mut failure = order("B");
    failure.payload = b"fail".to_vec();
    let items = vec![order("A"), failure];
    let first = link.create(items.clone(), None).await?;
    assert_eq!(first.len(), 2);
    for (events, (id, terminal)) in first.iter().zip([("A", "STARTED"), ("B", "FAILED")]) {
        assert_eq!(events.len(), 2);
        for (event, kind) in events.iter().zip(["ACK", terminal]) {
            assert_eq!(event.operation_id, id);
            assert_eq!(event.status, kind);
            let result = RunnerResult::decode(event.result_bytes.as_slice())?;
            assert_eq!(result.operation_id, id);
            assert_eq!(result.kind, kind);
            assert_eq!(result.attempt_no, 1);
            assert!(!result.result_id.is_empty());
        }
    }

    #[cfg(cp_current)]
    {
        // A timeout or a dead socket is not evidence that the old peer rejected the RPC.
        let err = link.list_inventory(None, 1).await.unwrap_err();
        let remote = err.get_ref().and_then(|e| e.source()).unwrap();
        assert_eq!(remote.to_string(), "Other: remote RPC failure");
        println!("{NAME}: baseline rejected ListInventory");
    }

    let results = link
        .call(Call {
            method: Method::GetResults as i32,
            items: items.clone(),
            ..Default::default()
        })
        .await?;
    assert!(results.error.is_empty());
    assert_eq!(results.events.len(), 2);
    let replay = link.create(items, None).await?;
    assert_eq!(replay.len(), 2);
    for i in 0..2 {
        assert_eq!(results.events[i].result_bytes, first[i][1].result_bytes);
        assert_eq!(replay[i].len(), 2);
        for (original, repeated) in first[i].iter().zip(&replay[i]) {
            assert_eq!(original.status, repeated.status);
            assert_eq!(original.result_bytes, repeated.result_bytes);
        }
    }
    pool.close().await;
    println!("{NAME}: ACK/STARTED, ACK/FAILED, query and replay bytes matched");
    Ok(())
}

async fn serve(peer: &str) -> io::Result<()> {
    let runner = Runner::open(format!("{NAME}.sqlite"), Settings::default()).await?;
    let server = runner.serve(([127, 0, 0, 1], 0).into()).await?;
    let mut command = Command::new(peer);
    command
        .args(["client", &server.addr().to_string(), NAME])
        .kill_on_drop(true);
    let status = timeout(Duration::from_secs(30), command.status()).await??;
    assert!(status.success(), "client exited with {status}");
    // Two acceptances and one failure release, including after the duplicate batch.
    let progress = runner.progress().await?;
    assert_eq!(progress.event_seq, 3);
    assert_eq!(
        progress.allocated,
        order("A").reservation.unwrap().requested.unwrap()
    );
    server.shutdown().await?;
    runner.shutdown().await;
    Ok(())
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().collect();
    match args[1].as_str() {
        "serve" => serve(&args[2]).await,
        "client" => {
            assert_ne!(NAME, args[3], "peers must be different builds");
            client(args[2].parse().unwrap()).await
        }
        _ => panic!("expected serve or client"),
    }
}
