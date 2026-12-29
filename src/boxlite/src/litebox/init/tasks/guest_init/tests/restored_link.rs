use super::super::super::guest_connect::{GuestConnectTask, tests::test_connect_ctx};
use super::*;
use crate::net::{NetworkBackendConfig, gvproxy};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Response, body::Bytes, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::time::Duration;
use tokio::net::UnixListener;

#[tokio::test]
async fn restored_guest_link_handshake() {
    // Scope the host opt-in to this test process, including on parallel runs.
    const CHILD: &str = "BOXLITE_TEST_RESTORED_LINK";
    if std::env::var_os(CHILD).is_none() {
        let name = module_path!().split_once("::").unwrap().1;
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{name}::restored_guest_link_handshake"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("BOXLITE_GCP_NETWORK")
            .env("BOXLITE_GUEST_DUAL_STACK", "1")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for case in ["confirmed", "lost-ack", "missing", "stale", "timeout"] {
        tokio::time::timeout(Duration::from_secs(6), run_restore(case))
            .await
            .unwrap_or_else(|_| panic!("restore did not finish: {case}"));
    }
}

async fn run_restore(case: &'static str) {
    let (dir, ctx, _guard, [_, socket]) = test_connect_ctx(false);
    let data = ctx
        .lock()
        .await
        .layout
        .as_ref()
        .unwrap()
        .net_backend_socket_path();
    let control = UnixListener::bind(gvproxy::control_socket_path(&data)).unwrap();
    let backend = gvproxy::GvproxyBackend::from_config(&NetworkBackendConfig {
        socket_path: data,
        outbound_disabled: false,
        allow_net: vec![],
        secrets: vec![],
        ca_dir: dir.path().into(),
        rate_limit: Default::default(),
    });
    {
        let mut ctx = ctx.lock().await;
        ctx.checkpoint_restore = true;
        ctx.network_backend = Some(Box::new(backend));
    }

    let mut guest = guest_that("0.15.0", true);
    let mut proof = gvproxy::link::PendingLink::for_test("unused".into()).request();
    let launch = json!({"challenge": proof.challenge, "plan": {
        "interface": proof.interface, "guest": proof.guest, "gateway": proof.gateway
    }});
    if case == "stale" {
        proof.challenge = "b".repeat(32);
    }
    guest.confirmation = (case != "missing").then_some(proof);
    guest.stall_link_ping = case == "timeout";
    let guest_socket = UnixListener::bind(socket).unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(guest.clone()))
            .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(
                guest_socket,
            )),
    );

    let calls = std::cell::RefCell::new(Vec::new());
    let serve = async {
        loop {
            let stream = TokioIo::new(control.accept().await.unwrap().0);
            let handler = service_fn(|req: hyper::Request<hyper::body::Incoming>| {
                let method = req.method().clone();
                assert_eq!(req.uri().path(), "/network/guest-link");
                calls.borrow_mut().push(method.clone());
                let launch = launch.clone();
                async move {
                    if method == Method::GET {
                        let status = json!({"confirmed":false, "launch":launch});
                        return Ok(Response::new(Full::new(Bytes::from(status.to_string()))));
                    }
                    assert_eq!(method, Method::POST);
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                        launch
                    );
                    if case == "lost-ack" {
                        return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
                    }
                    Ok(Response::builder()
                        .status(204)
                        .body(Full::new(Bytes::new()))
                        .unwrap())
                }
            });
            let served = http1::Builder::new()
                .keep_alive(false)
                .serve_connection(stream, handler)
                .await;
            if let Err(err) = served {
                assert!(
                    case == "lost-ack" && err.is_user(),
                    "control peer failed: {err}"
                );
            }
        }
    };
    tokio::select! {
        result = Box::new(GuestConnectTask).run(ctx.clone()) => result.unwrap(),
        _ = serve => unreachable!(),
    }
    server.abort();
    let mut expected = vec![Method::GET];
    if matches!(case, "confirmed" | "lost-ack") {
        expected.push(Method::POST);
    }
    assert_eq!(calls.into_inner(), expected, "{case}");
    assert_eq!(guest.ping_calls.load(Ordering::SeqCst), 2, "{case}");
    assert!(ctx.lock().await.guest_session.is_some(), "{case}");
    assert_eq!(*guest.guest_init_calls.lock().unwrap(), 0);
    assert_eq!(*guest.container_init_calls.lock().unwrap(), 0);
}
