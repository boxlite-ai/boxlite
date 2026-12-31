#![cfg(feature = "create-traces")]

#[path = "../../clients/http/tests/support/mod.rs"]
mod recorder;

use cp_common::telemetry::{Outcome, Service, Span, Telemetry};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

const PARENT: &str = "00-12345678123456781234567812345678-1234123412341234-01";
const WAIT: Duration = Duration::from_secs(3);

async fn receiver() -> (recorder::Server, Arc<Mutex<Vec<Value>>>) {
    let spans = Arc::new(Mutex::new(Vec::new()));
    let records = spans.clone();
    let sink = recorder::Server::start(move |req| {
        assert_eq!(req.uri().path(), "/v1/traces");
        let body: Value = serde_json::from_slice(req.body()).unwrap();
        assert!(!body.to_string().contains("cp.local.route"));
        for resource in body["resourceSpans"].as_array().unwrap() {
            for scope in resource["scopeSpans"].as_array().unwrap() {
                records
                    .lock()
                    .unwrap()
                    .extend(scope["spans"].as_array().unwrap().iter().cloned());
            }
        }
        recorder::reply(200, "{}")
    })
    .await;
    (sink, spans)
}

#[tokio::test]
async fn independent_sinks_keep_the_same_trace_and_export_each_span_once() {
    let (mut a, api_spans) = receiver().await;
    let (mut b, runner_spans) = receiver().await;
    let (api, api_worker) = Telemetry::init(Service::Api, &a.url, 0, 16).unwrap();
    let (runner, runner_worker) = Telemetry::init(Service::Runner, &b.url, 0, 16).unwrap();
    let root = Span::trace(Some(&api), "api.create", Some(PARENT));
    let rpc = root.child("api.runner_rpc").unwrap();
    let remote = Span::trace(Some(&runner), "runner.operation", Some(&rpc.traceparent()));
    let boot = remote.child("runner.boot_box").unwrap();
    std::thread::spawn(move || boot.finish(Outcome::Ok))
        .join()
        .unwrap();
    remote.finish(Outcome::Ok);
    rpc.finish(Outcome::Timeout);
    drop(root);
    let off = PARENT.replace("-01", "-00");
    let unsampled = Span::trace(Some(&api), "unsampled", Some(&off));
    assert!(unsampled.traceparent().ends_with("-00"));
    assert!(unsampled.child("skipped").is_none());
    drop(unsampled);
    let (first, second) = tokio::join!(api_worker.shutdown(WAIT), runner_worker.shutdown(WAIT));
    first.unwrap();
    second.unwrap();
    a.next().await;
    b.next().await;
    let api = api_spans.lock().unwrap();
    let runner = runner_spans.lock().unwrap();
    assert_eq!((api.len(), runner.len()), (2, 2));
    let find = |name: &str| {
        api.iter()
            .chain(runner.iter())
            .find(|s| s["name"] == name)
            .unwrap()
    };
    assert!(
        api.iter()
            .all(|s| s["name"].as_str().unwrap().starts_with("api."))
    );
    for span in api.iter().chain(runner.iter()) {
        assert_eq!(span["traceId"], &PARENT[3..35]);
        assert_eq!(span["flags"].as_u64().unwrap() & 1, 1);
    }
    assert_eq!(find("api.create")["parentSpanId"], &PARENT[36..52]);
    for (parent, child) in [
        ("api.create", "api.runner_rpc"),
        ("api.runner_rpc", "runner.operation"),
        ("runner.operation", "runner.boot_box"),
    ] {
        assert_eq!(find(child)["parentSpanId"], find(parent)["spanId"]);
    }
    assert!(
        find("api.create")["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["key"] == "outcome" && a["value"]["stringValue"] == "Cancelled")
    );
}

#[tokio::test]
async fn stalled_sink_does_not_hold_the_process_reporter() {
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", stalled.local_addr().unwrap());
    let (api, worker) = Telemetry::init(Service::Api, &url, 1000, 16).unwrap();
    Span::trace(Some(&api), "api.create", None).finish(Outcome::Ok);
    let closing = tokio::spawn(worker.shutdown(WAIT));
    let (_socket, _) = tokio::time::timeout(WAIT, stalled.accept())
        .await
        .unwrap()
        .unwrap();
    let (mut sink, spans) = receiver().await;
    let (runner, worker) = Telemetry::init(Service::Runner, &sink.url, 1000, 16).unwrap();
    Span::trace(Some(&runner), "runner.operation", None).finish(Outcome::Ok);
    worker.shutdown(Duration::from_secs(1)).await.unwrap();
    sink.next().await;
    assert_eq!(spans.lock().unwrap().len(), 1);
    assert!(!closing.is_finished());
    closing.await.unwrap().unwrap();
    assert_eq!(api.stats().failed_exports, 1);
}

#[tokio::test]
async fn collector_partial_rejection_is_visible_to_the_owner() {
    let mut server = recorder::Server::start(|_| {
        recorder::reply(200, r#"{"partialSuccess":{"rejectedSpans":"1"}}"#)
    })
    .await;
    let (api, worker) = Telemetry::init(Service::Api, &server.url, 1000, 16).unwrap();
    Span::trace(Some(&api), "api.create", None).finish(Outcome::Ok);
    worker.shutdown(WAIT).await.unwrap();
    assert_eq!(server.next().await.1.uri().path(), "/v1/traces");
    assert_eq!(api.stats().failed_exports, 1);
}
