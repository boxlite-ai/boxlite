#[path = "../../../crates/clients/http/tests/support/mod.rs"]
mod support;

use base64::{Engine, engine::general_purpose::STANDARD};
use cp_audit::Client;
use cp_common::error::Kind;
use cp_http::Client as Http;
use cp_pubsub::{Client as PubSub, Message};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{Server, reply};

const FIXTURE: &[u8] = include_bytes!("../../../crates/contracts/tests/fixtures/v1/audit.json");
const USAGE: &[u8] = include_bytes!("../../../crates/contracts/tests/fixtures/v1/usage.json");

fn sample() -> Message {
    let mut body: Value = serde_json::from_slice(FIXTURE).unwrap();
    body["org_id"] = "tenant-secret".into();
    body["operation_id"] = "tenant-command".into();
    body["fact"]["raw_args"] = "do-not-log".into();
    body["credentials"] = "private-key".into();
    Message {
        event_id: "event-1".into(),
        data: body.to_string().into_bytes(),
    }
}

#[tokio::test]
async fn audit_payload_is_projected_and_deterministic_on_redelivery() {
    let mut server = Server::start(|_| reply(200, "{}")).await;
    let http = Http::authenticated(
        &server.url,
        Default::default(),
        Arc::new(|| Ok("ephemeral-token".into())),
    )
    .unwrap();
    assert!(Client::new(http.clone(), "bad/target").is_err());
    let client = Client::new(http, "local-project").unwrap();
    assert!(!format!("{client:?}").contains("ephemeral-token"));
    for invalid in [
        Message {
            event_id: "event-2".into(),
            data: USAGE.to_vec(),
        },
        Message {
            event_id: "event-2".into(),
            data: FIXTURE.to_vec(),
        },
        Message {
            event_id: "event-1".into(),
            data: b"invalid".to_vec(),
        },
    ] {
        assert_eq!(
            client.write(&invalid).await.unwrap_err().kind(),
            Kind::Rejected
        );
    }
    for field in ["action", "outcome"] {
        let mut bad = sample();
        let mut body: Value = serde_json::from_slice(&bad.data).unwrap();
        body["fact"][field] = "tenant-secret".into();
        bad.data = body.to_string().into_bytes();
        let error = client.write(&bad).await.unwrap_err();
        assert_eq!(error.kind(), Kind::Rejected);
        assert!(!format!("{error:?}").contains("tenant-secret"));
    }
    client.write(&sample()).await.unwrap();
    client.write(&sample()).await.unwrap();
    let (id, request) = server.next().await;
    let (next, repeated) = server.next().await;
    assert_eq!(id, next);
    assert_eq!(request.method(), "POST");
    assert_eq!(request.uri(), "/v2/entries:write");
    assert_eq!(request.headers()["authorization"], "Bearer ephemeral-token");
    assert_eq!(request.headers()["content-type"], "application/json");
    assert_eq!(request.body(), repeated.body());
    let raw = std::str::from_utf8(request.body()).unwrap();
    for secret in [
        "ephemeral-token",
        "tenant-secret",
        "tenant-command",
        "do-not-log",
        "private-key",
    ] {
        assert!(!raw.contains(secret));
    }
    let payload: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(
        payload["logName"],
        "projects/local-project/logs/boxlite-audit"
    );
    assert_eq!(payload["resource"]["labels"]["project_id"], "local-project");
    assert_eq!(payload["partialSuccess"], false);
    assert_eq!(payload["dryRun"], false);
    let entry = &payload["entries"][0];
    assert_eq!(entry["timestamp"], "1970-01-01T00:00:05.000Z");
    assert_eq!(entry["insertId"], "event-1");
    assert_eq!(entry["jsonPayload"]["action"], "create");
    assert_eq!(entry["jsonPayload"]["outcome"], "accepted");
    client.close().await.unwrap();
    assert!(client.write(&sample()).await.is_err());
}

#[tokio::test]
async fn only_a_confirmed_write_allows_the_broker_ack() {
    let writes = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let mut server = Server::start(move |req| {
        let path = req.uri().path();
        if path.ends_with(":pull") {
            return reply(
                200,
                json!({"receivedMessages":[{"ackId":"delivery","message":{
                    "attributes":{"event_id":"event-1"},"data":STANDARD.encode(FIXTURE)
                }}]})
                .to_string(),
            );
        }
        if path.ends_with(":acknowledge") {
            return reply(200, "{}");
        }
        assert_eq!(path, "/v2/entries:write");
        match count.fetch_add(1, Ordering::SeqCst) {
            0 => reply(503, "unknown"),
            1 => reply(200, "{"),
            2 => reply(200, r#"{"error":"unexpected"}"#),
            3 => reply(202, "{}"),
            4 => reply(403, "forbidden"),
            _ => reply(200, ""),
        }
    })
    .await;
    let http = Http::local(&server.url, Default::default()).unwrap();
    let broker = PubSub::new(http.clone(), "local-project", Default::default()).unwrap();
    let client = Client::new(http, "local-project").unwrap();
    for i in 0..6 {
        let delivery = broker.pull("audit").await.unwrap().pop().unwrap();
        let result = client.consume(&broker, delivery).await;
        assert!(server.next().await.1.uri().path().ends_with(":pull"));
        let request = server.next().await.1;
        assert_eq!(request.uri(), "/v2/entries:write");
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        assert_eq!(body["entries"][0]["insertId"], "event-1");
        match i {
            0..=3 => assert_eq!(result.unwrap_err().kind(), Kind::UnknownWrite),
            4 => assert_eq!(result.unwrap_err().kind(), Kind::Rejected),
            _ => result.unwrap(),
        }
    }
    let ack = server.next().await.1;
    assert!(ack.uri().path().ends_with("/audit:acknowledge"));
    assert_eq!(
        serde_json::from_slice::<Value>(ack.body()).unwrap(),
        json!({"ackIds":["delivery"]})
    );
    assert_eq!(writes.load(Ordering::SeqCst), 6);
    client.close().await.unwrap();
}
