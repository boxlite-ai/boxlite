use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use cp_contracts::rpc::*;
use cp_rpc::{Config, Pool, Server};

const LOCAL: &str = "127.0.0.1:0";

#[test]
fn plaintext_dispatch_rejects_remote_destinations_before_connect() {
    use cp_contracts::dispatch::RunnerRequest;
    for ip in [[10, 0, 1, 8], [192, 0, 2, 1]] {
        let client =
            cp_rpc::DispatchClient::<RunnerRequest>::new((ip, 50051).into(), Config::default());
        assert!(
            client.is_err(),
            "accepted a non-loopback plaintext dispatch target"
        );
    }
}

#[tokio::test]
async fn plaintext_dispatch_cannot_listen_on_all_interfaces() {
    use cp_contracts::dispatch::{RunnerRequest, RunnerResponse};
    let result = Server::dispatch(([0, 0, 0, 0], 0).into(), Config::default(), || {
        |_: RunnerRequest| async { Ok(RunnerResponse::default()) }
    })
    .await;
    assert!(
        matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied),
        "plaintext dispatch was allowed to listen outside loopback"
    );
}

fn item(id: &str) -> Item {
    Item {
        reservation: Some(ReservationRef {
            org_id: "o".to_owned(),
            operation_id: id.to_owned(),
            attempt_no: 1,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn event(id: &str, status: &str) -> Event {
    Event {
        org_id: "o".to_owned(),
        operation_id: id.to_owned(),
        attempt_no: 1,
        status: status.to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn one_poll_and_one_connection_for_mixed_batch() -> io::Result<()> {
    let sessions = Arc::new(AtomicUsize::new(0));
    let polls = Arc::new(AtomicUsize::new(0));
    let count = sessions.clone();
    let seen = polls.clone();
    let server = Server::bind_with(LOCAL.parse().unwrap(), Config::default(), move || {
        count.fetch_add(1, Ordering::SeqCst);
        let seen = seen.clone();
        let ready = Arc::new(tokio::sync::Notify::new());
        move |call| {
            let seen = seen.clone();
            let ready = ready.clone();
            async move {
                let events = match call.method() {
                    Method::Submit => {
                        ready.notify_one();
                        vec![]
                    }
                    Method::Events => match seen.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            ready.notified().await;
                            vec![event("b", "ACK"), event("a", "ACK"), event("b", "ACK")]
                        }
                        1 => vec![
                            event("c", "REJECTED"),
                            event("a", "STARTED"),
                            event("a", "FAILED"),
                            event("b", "FAILED"),
                        ],
                        _ => panic!("unnecessary events call"),
                    },
                    _ => vec![],
                };
                Ok(Reply {
                    events,
                    ..Default::default()
                })
            }
        }
    })
    .await?;
    let pool = Pool::new(Config {
        connections: 1,
        in_flight: 3,
        ..Default::default()
    })?;
    let (left, right) = tokio::try_join!(
        pool.connection(server.addr()),
        pool.connection(server.addr())
    )?;
    assert!(Arc::ptr_eq(&left, &right));
    assert_eq!(
        pool.connection("127.0.0.1:1".parse().unwrap())
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        left.create(vec![item("a"), item("a")], None)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    let rows = right
        .create(vec![item("a"), item("b"), item("c")], None)
        .await?;
    assert_eq!(rows[0], [event("a", "ACK"), event("a", "STARTED")]);
    assert_eq!(rows[1], [event("b", "ACK"), event("b", "FAILED")]);
    assert_eq!(rows[2], [event("c", "REJECTED")]);
    assert_eq!(sessions.load(Ordering::SeqCst), 1);
    assert_eq!(polls.load(Ordering::SeqCst), 2);
    pool.close().await;
    assert!(pool.connection(server.addr()).await.is_err());
    assert!(right.call(read()).await.is_err());
    server.shutdown().await
}

fn read() -> Call {
    Call {
        method: Method::GetResults as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn frames_deadline_and_reconnection() -> io::Result<()> {
    let addr: SocketAddr = LOCAL.parse().unwrap();
    assert!(
        Pool::new(Config {
            in_flight: 2,
            ..Default::default()
        })
        .is_err()
    );
    let config = Config {
        timeout: Duration::from_millis(250),
        frame_bytes: 1024,
        reconnect: Duration::from_millis(10),
        ..Default::default()
    };
    let pool = Pool::new(config.clone())?;
    let server = Server::bind(addr, config.clone(), |call| async move {
        if call.method() == Method::GetResults {
            std::future::pending::<()>().await;
        }
        Ok(Reply::default())
    })
    .await?;
    let addr = server.addr();
    let link = pool.connection(addr).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), link.call(read()))
            .await?
            .is_err()
    );
    let mut oversized = read();
    oversized.items.push(Item {
        payload: vec![0; 2048],
        ..Default::default()
    });
    assert!(link.call(oversized).await.is_err());
    server.shutdown().await?;
    assert!(link.call(read()).await.is_err());
    let replacement = Server::bind(addr, config, |_| async { Ok(Reply::default()) }).await?;
    link.call(read()).await?;
    pool.close().await;
    replacement.shutdown().await
}

#[tokio::test]
async fn query_requires_each_original_attempt_exactly_once() -> io::Result<()> {
    let server = Server::bind(
        LOCAL.parse().unwrap(),
        Config::default(),
        |call| async move {
            let reply = match call.method() {
                Method::GetResults => {
                    let first = &call.items[0].reservation.as_ref().unwrap().operation_id;
                    let other = if first == "a" { "b" } else { first };
                    Reply {
                        events: vec![event(other, "EXPIRED"), event(first, "UNKNOWN")],
                        ..Default::default()
                    }
                }
                Method::ReportCapacity => Reply {
                    capacity_ack: Some(CapacityAck::default()),
                    ..Default::default()
                },
                _ => Reply {
                    error: "stale_control".into(),
                    ..Default::default()
                },
            };
            Ok(reply)
        },
    )
    .await?;
    let pool = Pool::new(Default::default())?;
    let link = pool.connection(server.addr()).await?;
    let result = link.get_results(vec![item("a"), item("b")]).await?;
    assert_eq!(result, [event("a", "UNKNOWN"), event("b", "EXPIRED")]);
    assert!(link.get_results(vec![item("c"), item("d")]).await.is_err());
    assert!(link.get_results(vec![item("b"), item("b")]).await.is_err());
    assert!(
        link.report_capacity(CapacityBatch {
            runner_id: "r7".into(),
            ..Default::default()
        })
        .await
        .is_err()
    );
    assert!(link.control(Control::default()).await.is_err());
    pool.close().await;
    server.shutdown().await
}
