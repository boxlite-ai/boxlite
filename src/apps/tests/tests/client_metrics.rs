use cp_common::telemetry::{Service, client::ClientMetrics};
use cp_contracts::dispatch::{
    RunnerRequest, RunnerResponse, SubmitRequest, runner_request, runner_response,
};
use cp_rpc::{DispatchClient, Server};
use cp_valkey::{Effect, Valkey};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};

#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod recorder;

#[path = "../../crates/common/tests/support/dispatch.rs"]
mod capture;

#[tokio::test]
async fn submit_counts_calls_including_cancelled_permit_wait() {
    let (tel, capture) = capture::Capture::start(Service::Api).await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), {
        let signals = (entered.clone(), release.clone());
        move || {
            let signals = signals.clone();
            move |_: RunnerRequest| {
                let (entered, release) = signals.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(RunnerResponse {
                        msg: Some(runner_response::Msg::Submit(Default::default())),
                    })
                }
            }
        }
    })
    .await
    .unwrap();
    let cfg = cp_rpc::Config {
        metrics: ClientMetrics::new(tel.meter()),
        in_flight: 3,
        ..Default::default()
    };
    let client = DispatchClient::new(server.addr(), cfg).unwrap();
    let request = RunnerRequest {
        msg: Some(runner_request::Msg::Submit(SubmitRequest {
            items: vec![Default::default(); 10],
            target_runner_process_id: "private-id".into(),
            ..Default::default()
        })),
    };
    let first = client.call(request.clone());
    tokio::pin!(first);
    tokio::select! {
        _ = entered.notified()=>{},
        result = &mut first=>panic!("early return {result:?}"),
    }
    {
        let mut queued = Box::pin(client.call(request));
        assert!(futures::poll!(&mut queued).is_pending());
    }
    release.notify_one();
    first.await.unwrap();
    server.shutdown().await.unwrap();
    let points = capture.finish().await;
    let method = ("method", "Submit");
    assert_eq!(points.count("cp.rpc.client.calls", &[method]), 2);
    assert_eq!(points.count("cp.rpc.client.inflight", &[method]), 0);
    for result in ["ok", "cancelled"] {
        assert_eq!(
            points.count("cp.rpc.client.duration", &[method, ("result", result)]),
            1
        );
    }
}

#[tokio::test]
async fn valkey_retains_partial_replies_and_unknown_writes() {
    let (tel, capture) = capture::Capture::start(Service::Api).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = Valkey::connect(
        &format!("redis://{}", listener.local_addr().unwrap()),
        &Default::default(),
    )
    .await
    .unwrap()
    .with_metrics(ClientMetrics::new(tel.meter()));
    let (mut socket, _) = listener.accept().await.unwrap();
    let peer = tokio::spawn(async move {
        let mut bytes = vec![0; redis::cmd("PING").get_packed_command().len() * 2];
        socket.read_exact(&mut bytes).await.unwrap();
        socket
            .write_all(b"+PONG\r\n-ERR private-message\r\n")
            .await
            .unwrap();
        socket.read_u8().await.unwrap();
    });
    let replies = db
        .pipeline(vec![redis::cmd("PING"), redis::cmd("PING")], Effect::Read)
        .await
        .unwrap();
    assert!(matches!(
        replies.as_slice(),
        [redis::Value::SimpleString(_), redis::Value::ServerError(_)]
    ));
    assert!(matches!(
        db.eval("private-script", &["private-key"], &[]).await,
        Err(cp_valkey::Error::UnknownWrite(_))
    ));
    peer.await.unwrap();
    let points = capture.finish().await;
    for (op, result, commands) in [("pipeline", "error", 2.), ("eval", "unknown", 1.)] {
        let labels = [("system", "valkey"), ("operation", op)];
        assert_eq!(points.count("cp.db.calls", &labels), 1);
        assert_eq!(
            points.point("cp.db.valkey.batch_size", &labels)["sum"],
            commands
        );
        assert_eq!(
            points.count(
                "cp.db.duration",
                &[labels[0], labels[1], ("result", result)]
            ),
            1
        );
    }
}
