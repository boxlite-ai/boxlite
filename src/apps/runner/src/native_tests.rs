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
