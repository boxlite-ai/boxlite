use bytes::Bytes;
use cp_common::telemetry::{Latency, Service, Span, Telemetry};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{process::Command, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

async fn receiver(status: u16, reply: &'static str) -> (String, mpsc::UnboundedReceiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/agent/", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let tx = tx.clone();
            let service = service_fn(move |request: Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let bytes = body.collect().await?.to_bytes();
                    assert_eq!(parts.uri.path(), "/agent/v1/metrics");
                    assert_eq!(parts.headers["content-type"], "application/json");
                    tx.send(serde_json::from_slice(&bytes).unwrap()).unwrap();
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(status)
                            .body(Full::new(Bytes::from_static(reply.as_bytes())))
                            .unwrap(),
                    )
                }
            });
            tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(socket), service));
        }
    });
    (url, rx)
}

fn resource(batch: &Value, key: &str) -> String {
    let attrs = batch["resourceMetrics"][0]["resource"]["attributes"]
        .as_array()
        .unwrap();
    attrs.iter().find(|a| a["key"] == key).unwrap()["value"]["stringValue"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn metric<'a>(batch: &'a Value, name: &str) -> &'a Value {
    let scopes = batch["resourceMetrics"][0]["scopeMetrics"]
        .as_array()
        .unwrap();
    assert_eq!(scopes.len(), 1);
    let matches: Vec<_> = scopes[0]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["name"] == name)
        .collect();
    assert_eq!(matches.len(), 1);
    matches[0]
}

fn count(batch: &Value) -> i64 {
    let sum = &metric(batch, "test.calls")["sum"];
    assert_eq!(sum["aggregationTemporality"], 2);
    assert_eq!(sum["isMonotonic"], true);
    assert_eq!(sum["dataPoints"].as_array().unwrap().len(), 1);
    let value = &sum["dataPoints"][0]["asInt"];
    value
        .as_i64()
        .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
}

#[tokio::test]
async fn same_total_across_sampling_and_collection_periods() {
    let (url, mut rx) = receiver(200, "{}").await;
    let mut run = async |service, sampling, seconds, expected| {
        let (t, export) =
            Telemetry::init_with_interval(service, &url, sampling, 8, Duration::from_secs(seconds))
                .unwrap();
        let calls = t.meter().u64_counter("test.calls").build();
        calls.add(6, &[]);
        let first = timeout(Duration::from_secs(seconds + 5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resource(&first, "service.name"), expected);
        let instance = resource(&first, "service.instance.id");
        assert!(!instance.is_empty());
        assert_eq!(count(&first), 6);
        let shared = t.clone();
        shared.meter().u64_counter("test.calls").build().add(4, &[]);
        let duration = Latency::Rpc.histogram(shared.meter(), "test.duration");
        duration.record(0.25, &[]);
        duration.record(3.5, &[]);
        let active = shared.meter().u64_gauge("test.active").build();
        active.record(2, &[]);
        active.record(0, &[]);
        export.shutdown(Duration::from_secs(3)).await.unwrap();
        let last = rx.try_recv().unwrap();
        assert_eq!(resource(&last, "service.instance.id"), instance);
        assert_eq!(count(&last), 10);
        let histogram = metric(&last, "test.duration");
        assert_eq!(histogram["unit"], "ms");
        assert_eq!(histogram["histogram"]["aggregationTemporality"], 2);
        let point = &histogram["histogram"]["dataPoints"][0];
        assert_eq!(point["sum"], 3.75);
        assert_eq!(point["explicitBounds"][1], 0.25);
        assert_eq!(
            metric(&last, "test.active")["gauge"]["dataPoints"][0]["asInt"]
                .to_string()
                .trim_matches('"'),
            "0"
        );
        assert!(rx.try_recv().is_err());
        instance
    };
    let first = run(Service::Api, 0, 1, "cp-api").await;
    let second = run(Service::Api, 1000, 5, "cp-api").await;
    assert_ne!(first, second);
    assert_ne!(second, run(Service::Runner, 0, 1, "cp-runner").await);
}

#[tokio::test]
async fn final_export_failure_is_visible_locally() {
    for (status, reply) in [
        (503, "{}"),
        (307, "{}"),
        (200, r#"{"partialSuccess":{"rejectedDataPoints":"1"}}"#),
    ] {
        let (url, mut rx) = receiver(status, reply).await;
        let (t, worker) = Telemetry::init(Service::Runner, &url, 0, 4).unwrap();
        t.meter().u64_counter("test.calls").build().add(1, &[]);
        assert!(worker.shutdown(Duration::from_secs(3)).await.is_err());
        assert_eq!(count(&rx.try_recv().unwrap()), 1);
        assert_eq!(t.stats().failed_exports, 1);
    }
}

#[tokio::test]
async fn blocked_exports_share_one_deadline_without_stalling_the_runtime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (t, worker) = Telemetry::init(Service::Api, &url, 1000, 4).unwrap();
    t.meter().u64_counter("test.calls").build().add(1, &[]);
    Span::trace(Some(&t), "test.span", None).finish(cp_common::telemetry::Outcome::Ok);
    let start = std::time::Instant::now();
    let flush = tokio::spawn(worker.shutdown(Duration::from_secs(1)));
    // Neither connection gets a reply. Both must start before the deadline.
    let (_first, _second) = timeout(Duration::from_millis(900), async {
        (
            listener.accept().await.unwrap(),
            listener.accept().await.unwrap(),
        )
    })
    .await
    .unwrap();
    assert!(flush.await.unwrap().is_err());
    assert!(start.elapsed() < Duration::from_millis(1800));
    let (t, worker) = Telemetry::init(Service::Api, &url, 0, 4).unwrap();
    t.meter().u64_counter("test.calls").build().add(1, &[]);
    let start = std::time::Instant::now();
    assert!(worker.shutdown(Duration::ZERO).await.is_err());
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn cancelling_startup_collects_without_blocking_the_executor() {
    let (url, mut rx) = receiver(200, "{}").await;
    let (ready, started) = tokio::sync::oneshot::channel();
    let startup = tokio::spawn(async move {
        let (t, _owner) =
            Telemetry::init_with_interval(Service::Api, &url, 0, 4, Duration::from_secs(60))
                .unwrap();
        t.meter().u64_counter("test.calls").build().add(300, &[]);
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    let start = std::time::Instant::now();
    startup.abort();
    assert!(startup.await.unwrap_err().is_cancelled());
    let last = timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count(&last), 300);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn three_second_cap_applies_even_with_multiple_pending_batches() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (t, worker) = Telemetry::init(Service::Api, &url, 1000, 256).unwrap();
    // Two full trace batches each need the two-second HTTP timeout.
    for _ in 0..256 {
        Span::trace(Some(&t), "test.span", None).finish(cp_common::telemetry::Outcome::Ok);
    }
    let start = std::time::Instant::now();
    let result = worker.shutdown(Duration::from_secs(30)).await;
    assert!(result.unwrap_err().to_string().contains("timed out"));
    assert!(start.elapsed() < Duration::from_millis(3800));
    assert_eq!(t.stats().failed_exports, 1);
}

#[tokio::test]
async fn invalid_settings_fail_before_export() {
    if std::env::var_os("CP_TEST_BAD_INTERVAL").is_some() {
        assert!(Telemetry::init(Service::Api, "http://127.0.0.1:1", 0, 4).is_err());
        return;
    }
    for value in ["0", "-1", "1s", "", "18446744073709551616"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "invalid_settings_fail_before_export"])
            .env("CP_TEST_BAD_INTERVAL", "1")
            .env("OTEL_METRIC_EXPORT_INTERVAL", value)
            .status()
            .unwrap();
        assert!(status.success(), "accepted interval {value:?}");
    }
    for url in [
        "file:///tmp",
        "http://host/?token=private",
        "https://name:pass@host/",
    ] {
        assert!(Telemetry::init(Service::Api, url, 0, 8).is_err());
    }
    assert!(
        Telemetry::init_with_interval(Service::Api, "http://127.0.0.1:1", 0, 1, Duration::ZERO)
            .is_err()
    );
}
