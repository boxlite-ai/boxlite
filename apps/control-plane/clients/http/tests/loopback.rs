mod support;
use cp_common::{error::Kind, telemetry::Stage};
use cp_http::{Client, Config};
use reqwest::Method;
use std::{sync::Arc, time::Duration};
use support::{Server, reply};

#[tokio::test]
async fn streams_hold_permits_and_reuse_connections() {
    let mut server = Server::start(|_| reply(200, br#"{"limit":10}"#.as_slice())).await;
    let config = Config {
        max_in_flight: 1,
        ..Config::default()
    };
    let client =
        Client::authenticated(&server.url, config, Arc::new(|| Ok("test-token".into()))).unwrap();
    let response = client.get(&["commerce"]).await.unwrap();
    let (socket, request) = server.next().await;
    assert_eq!(request.headers()["authorization"], "Bearer test-token");
    assert_eq!(
        client.get(&["commerce"]).await.unwrap_err().kind(),
        Kind::Rejected
    );
    let json: serde_json::Value = response.json().await.unwrap();
    assert_eq!(json["limit"], 10);
    let mut repeat = client.get(&["commerce"]).await.unwrap();
    assert_eq!(server.next().await.0, socket);
    assert!(repeat.chunk().await.unwrap().is_some());
    drop(repeat);
    client.close().await.unwrap();
    assert!(client.get(&["commerce"]).await.is_err());
}

#[tokio::test]
async fn timeout_classification_no_replay_and_cancel() {
    let mut server = Server::start(|req| {
        if req.uri().path() == "/rate" {
            reply(429, "busy")
        } else {
            reply(200, "ok")
        }
    })
    .await;
    let config = Config {
        max_in_flight: 1,
        request: Duration::from_millis(300),
        ..Config::default()
    };
    let client = Client::local(&server.url, config).unwrap();
    let e = client
        .send(
            Method::POST,
            &["stall"],
            &[],
            Some(("test".into(), "text/plain")),
            Stage::Http,
        )
        .await
        .unwrap_err();
    assert_eq!(e.kind(), Kind::UnknownWrite);
    assert_eq!(server.next().await.1.method(), Method::POST);
    let retry = client.get(&["rate"]).await.unwrap_err();
    assert_eq!(retry.kind(), Kind::RetryableRead);
    assert_eq!(server.next().await.1.uri().path(), "/rate");
    let other = client.clone();
    let pending = tokio::spawn(async move { other.get(&["stall"]).await });
    assert_eq!(server.next().await.1.uri().path(), "/stall");
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(client.get(&["ok"]).await.unwrap().status(), 200);
}

#[test]
fn local_mode_never_follows_ambient_endpoints() {
    for origin in [
        "http://example.com",
        "https://example.com",
        "http://token@127.0.0.1",
        "file:///tmp/file",
    ] {
        assert!(Client::local(origin, Config::default()).is_err());
    }
}
