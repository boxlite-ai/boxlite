use cp_rpc::{DispatchClient, Server};
#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod recorder;
use cp_runner::next::{
    ControlPlane,
    protocol::{
        ControlPlaneRequest, ControlPlaneResponse, RegisterRunnerRequest, RegisterRunnerResponse,
        control_plane_request::Msg as Request, control_plane_response::Msg as Reply,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};

#[tokio::test]
async fn registration_retry_refreshes_only_the_gce_proof() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let listener = Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), move || {
        let tx = tx.clone();
        move |req: ControlPlaneRequest| {
            let Request::RegisterRunner(r) = req.msg.unwrap() else {
                panic!("expected RegisterRunner")
            };
            let fresh = r.identity_proof == b"new.token.signed";
            tx.send(r).unwrap();
            async move {
                let response = if fresh {
                    Reply::RegisterRunner(RegisterRunnerResponse::default())
                } else {
                    Reply::Error("runner_forbidden".into())
                };
                Ok(ControlPlaneResponse {
                    msg: Some(response),
                })
            }
        }
    })
    .await
    .unwrap();

    let metadata = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/identity", metadata.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = metadata.accept().await.unwrap();
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            buf.push(socket.read_u8().await.unwrap());
            assert!(buf.len() < 4096);
        }
        let head = String::from_utf8(buf).unwrap();
        assert!(head.contains("audience=https%3A%2F%2Fapi.ultra.internal%2Frunner"));
        assert!(head.contains("format=full"));
        assert!(
            head.to_ascii_lowercase()
                .contains("metadata-flavor: google")
        );
        socket.write_all(b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 16\r\n\r\nnew.token.signed").await.unwrap();
    });
    let transport =
        DispatchClient::<ControlPlaneRequest>::new(listener.addr(), Default::default()).unwrap();
    let client = super::native::NativeControl::new(transport, "ultra", url).unwrap();
    let registration = RegisterRunnerRequest {
        runner_id: "runner".into(),
        runner_process_id: "same-process".into(),
        identity_proof: b"expired.token.signed".to_vec(),
        boot_seq: 3,
        stream_epoch: 9,
        event_seq: 42,
        acked_seq: 40,
        ..Default::default()
    };
    assert!(client.register(registration.clone()).await.is_err());
    assert_eq!(seen.recv().await.unwrap(), registration);
    let retry = client.register(registration.clone()).await;
    assert!(
        retry.is_ok(),
        "registration kept sending the expired boot proof"
    );
    let mut expected = registration;
    expected.identity_proof = b"new.token.signed".to_vec();
    assert_eq!(seen.recv().await.unwrap(), expected);
    server.await.unwrap();
    // The metadata listener has closed. Never fall back to the boot proof.
    assert!(client.register(expected).await.is_err());
    assert!(seen.try_recv().is_err());
    listener.shutdown().await.unwrap();
}

#[tokio::test]
async fn registration_retry_rejects_invalid_metadata_before_submitting() {
    let listener = Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), || {
        |_: ControlPlaneRequest| async {
            Ok(ControlPlaneResponse {
                msg: Some(Reply::RegisterRunner(RegisterRunnerResponse::default())),
            })
        }
    })
    .await
    .unwrap();
    let mut metadata = recorder::Server::start(|request| {
        let path = request.uri().path();
        let mut reply = match path {
            "/redirect" => {
                let mut redirect = recorder::reply(302, "");
                redirect
                    .headers_mut()
                    .insert("location", "/valid".parse().unwrap());
                redirect
            }
            "/malformed" => recorder::reply(200, "two.parts"),
            "/oversize" => recorder::reply(200, format!("a.b.{}", "x".repeat(16381))),
            _ => recorder::reply(200, "new.token.signed"),
        };
        if path != "/missing" {
            reply
                .headers_mut()
                .insert("metadata-flavor", "Google".parse().unwrap());
        }
        reply
    })
    .await;
    for path in ["/redirect", "/malformed", "/oversize", "/missing", "/valid"] {
        let transport = DispatchClient::new(listener.addr(), Default::default()).unwrap();
        let url = format!("{}{path}", metadata.url);
        let client = super::native::NativeControl::new(transport, "ultra", url).unwrap();
        client.register(Default::default()).await.unwrap();
        assert_eq!(
            client.register(Default::default()).await.is_ok(),
            path == "/valid"
        );
        assert_eq!(metadata.next().await.1.uri().path(), path);
    }
    listener.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_logs_are_batched_redacted_and_flushed() {
    use tracing_subscriber::prelude::*;
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let exporter = super::otlp::Export::start(&server.url).unwrap();
    let subscriber = tracing_subscriber::registry().with(exporter.logs.clone());
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(error = "private-detail", "runner maintenance failed");
        tracing::info!("user-provided-data");
        tracing::error!(box_id = "sensitive-id", "executor panicked");
    });
    exporter.shutdown().await;
    let (_, request) = server.next().await;
    assert_eq!(request.uri().path(), "/v1/logs");
    let body = std::str::from_utf8(request.body()).unwrap();
    for private in ["private-detail", "user-provided-data", "sensitive-id"] {
        assert!(!body.contains(private));
    }
    let data: serde_json::Value = serde_json::from_str(body).unwrap();
    let resource = &data["resourceLogs"][0];
    assert_eq!(
        resource["resource"]["attributes"][0]["value"]["stringValue"],
        "cp-runner"
    );
    let logs = resource["scopeLogs"][0]["logRecords"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0]["severityNumber"], 13);
    assert_eq!(logs[1]["severityNumber"], 17);
    assert_eq!(logs[1]["body"]["stringValue"], "executor panicked");
}

#[tokio::test]
async fn registration_exports_rpc_telemetry_without_identity_and_survives_collector_loss() {
    use cp_common::telemetry::{Service, Telemetry};
    use std::time::Duration;
    let listener = Server::dispatch(([127, 0, 0, 1], 0).into(), Default::default(), || {
        |_: ControlPlaneRequest| async {
            Ok(ControlPlaneResponse {
                msg: Some(Reply::RegisterRunner(RegisterRunnerResponse::default())),
            })
        }
    })
    .await
    .unwrap();
    let collector = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let url = collector.url.clone();
    let mut collector = Some(collector);
    for online in [true, false] {
        let (telemetry, worker) = Telemetry::init(Service::Runner, &url, 1000, 4).unwrap();
        let transport = DispatchClient::new(listener.addr(), Default::default()).unwrap();
        let mut client =
            super::native::NativeControl::new(transport, "ultra", String::new()).unwrap();
        client.telemetry = Some(telemetry.clone());
        let request = RegisterRunnerRequest {
            identity_proof: b"private-evidence".to_vec(),
            ..Default::default()
        };
        client.register(request).await.unwrap();
        worker.shutdown(Duration::from_secs(3)).await.unwrap();
        if !online {
            assert_eq!(telemetry.stats().failed_exports, 3);
            break;
        }
        let mut signals = std::collections::BTreeSet::new();
        let mut server = collector.take().unwrap();
        for _ in 0..3 {
            let (_, req) = server.next().await;
            signals.insert(req.uri().path().to_string());
            let body = std::str::from_utf8(req.body()).unwrap();
            assert!(body.contains("cp-runner") && body.contains("cp.rpc.duration"));
            assert!(!body.contains("private-evidence"));
        }
        assert_eq!(
            signals,
            ["/v1/logs", "/v1/metrics", "/v1/traces"]
                .map(String::from)
                .into()
        );
        drop(server);
        tokio::task::yield_now().await;
    }
    listener.shutdown().await.unwrap();
}

#[tokio::test]
async fn diagnostic_inside_native_span_has_correlated_ids() {
    use cp_runner::next::trace::Traces;
    use opentelemetry::trace::TraceContextExt;
    use tracing_subscriber::{filter::Targets, prelude::*};
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let traces = Traces::start(&server.url).unwrap();
    let exporter = super::otlp::Export::start(&server.url).unwrap();
    let runner = Targets::new().with_target("cp_runner", tracing::Level::INFO);
    let subscriber = tracing_subscriber::registry()
        .with(exporter.logs.clone().with_filter(runner))
        .with(traces.layer());
    let ids = tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!(target:"cp.operation","runner.boot_box");
        let ids = span.in_scope(|| {
            opentelemetry::Context::current()
                .span()
                .span_context()
                .clone()
        });
        span.in_scope(|| tracing::warn!(error = "private-detail", "runner maintenance failed"));
        ids
    });
    assert!(ids.is_valid());
    exporter.shutdown().await;
    traces.shutdown().await;
    let (_, mut req) = server.next().await;
    if req.uri().path() == "/v1/traces" {
        req = server.next().await.1;
    }
    assert_eq!(req.uri().path(), "/v1/logs");
    let body: serde_json::Value = serde_json::from_slice(req.body()).unwrap();
    let record = &body["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(record["traceId"], ids.trace_id().to_string());
    assert_eq!(record["spanId"], ids.span_id().to_string());
    assert!(!record.to_string().contains("private-detail"));
}
