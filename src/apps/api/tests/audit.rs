#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod support;

use cp_api::audit::{Audit, RequestAudit};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use support::{Server, reply};
use uuid::Uuid;

async fn emit(server: &Server, id: Uuid) -> u64 {
    let (audit, drained) = Audit::otlp(&server.url).unwrap();
    let stats = audit.stats.clone();
    audit.record(
        RequestAudit {
            id,
            action: "admission",
            org_id: None,
            operation_id: None,
            box_id: None,
            execution: None,
        },
        403,
    );
    drop(audit);
    drained.await.unwrap();
    assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    stats.write_errors.load(Ordering::Relaxed)
}

#[tokio::test]
async fn retries_preserve_request_identity_and_time() {
    let attempts = AtomicUsize::new(0);
    let mut server = Server::start(move |_| {
        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            reply(503, "")
        } else {
            reply(200, "{}")
        }
    })
    .await;
    let id = Uuid::new_v4();
    assert_eq!(emit(&server, id).await, 0);
    let (_, req) = server.next().await;
    assert_eq!(req.uri().path(), "/v1/logs");
    assert_eq!(req.body(), server.next().await.1.body());
    let payload: serde_json::Value = serde_json::from_slice(req.body()).unwrap();
    let scope = &payload["resourceLogs"][0]["scopeLogs"][0];
    assert_eq!(scope["scope"]["name"], "cp.audit");
    let attrs = scope["logRecords"][0]["attributes"].as_array().unwrap();
    for (key, expected) in [("event_id", id.to_string()), ("outcome", "denied".into())] {
        assert!(
            attrs
                .iter()
                .any(|a| a["key"] == key && a["value"]["stringValue"] == expected)
        );
    }
    assert!(!attrs.iter().any(|a| a["key"] == "org_id"));
}

#[tokio::test]
async fn partial_acceptance_and_permanent_errors_never_replay_the_batch() {
    for (status, body) in [
        (200, r#"{"partialSuccess":{"rejectedLogRecords":"1"}}"#),
        (400, "{}"),
        (200, "broken"),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let server = Server::start(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            reply(status, body)
        })
        .await;
        assert_eq!(emit(&server, Uuid::new_v4()).await, 1);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
    }
}
