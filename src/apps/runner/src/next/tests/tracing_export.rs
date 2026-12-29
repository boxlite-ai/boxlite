use super::*;
use tracing_subscriber::prelude::*;
#[path = "../../../../crates/clients/http/tests/support/mod.rs"]
mod recorder;

// The binary installs one subscriber before starting any Runner tasks.
// Reproduce that ordering without racing other tests using the same callsites.
fn run_isolated(test: &str) -> bool {
    const CHILD: &str = "CP_RUNNER_TRACE_TEST";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    let name = format!("next::tests::tracing_export::{test}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    true
}

fn traced(id: &str, n: u64) -> OperationSubmission {
    let mut item = create(id);
    item.traceparent = format!("00-{n:032x}-{n:016x}-01");
    item
}

#[tokio::test]
async fn native_batch_and_restart_keep_independent_trace_parents() {
    if run_isolated("native_batch_and_restart_keep_independent_trace_parents") {
        return;
    }
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let traces = trace::Traces::start(&server.url).unwrap();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(traces.layer()))
        .unwrap();
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let r = open(cfg(&dir), &peer).await;
    let s = r.session();
    submit(&r, &s, vec![traced("private-a", 1), traced("private-b", 2)]).await;
    let mut results = vec![];
    timeout(Duration::from_secs(5), async {
        while results.len() < 2 {
            results.extend(poll(&r, &s, 1000).await.results);
        }
    })
    .await
    .unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.outcome() == ExecutionOutcome::Succeeded)
    );
    submit(&r, &s, vec![traced("private-a", 4)]).await;
    assert_eq!(
        poll(&r, &s, 1000).await.receipts[0].outcome(),
        AdmissionOutcome::Duplicate
    );
    recovery::prewrite(&r, traced("private-c", 3)).await;
    r.shutdown().await;
    drop(s);
    drop(r);
    let r = open(cfg(&dir), &peer).await;
    assert_eq!(peer.starts.load(Ordering::SeqCst), 3);
    r.shutdown().await;
    traces.shutdown().await;
    let mut spans = vec![];
    while spans.len() < 15 {
        let (_, req) = timeout(Duration::from_secs(3), server.next())
            .await
            .unwrap();
        assert_eq!(req.uri().path(), "/v1/traces");
        assert_eq!(req.headers()["content-type"], "application/json");
        let body = std::str::from_utf8(req.body()).unwrap();
        assert!(!body.contains("private-") && !body.contains("dispatch_token"));
        let data: serde_json::Value = serde_json::from_str(body).unwrap();
        for resource in data["resourceSpans"].as_array().unwrap() {
            for scope in resource["scopeSpans"].as_array().unwrap() {
                spans.extend(scope["spans"].as_array().unwrap().iter().cloned());
            }
        }
    }
    for n in 1..=4 {
        let group: Vec<_> = spans
            .iter()
            .filter(|s| s["traceId"] == format!("{n:032x}"))
            .collect();
        let find = |name: &str| *group.iter().find(|s| s["name"] == name).unwrap();
        let parent = format!("{n:016x}");
        if n != 3 {
            assert_eq!(find("runner.admission")["parentSpanId"], parent);
        }
        if n == 4 {
            assert_eq!(group.len(), 1);
            continue;
        }
        let execution = find(if n == 3 {
            "runner.recovery"
        } else {
            "runner.execute"
        });
        assert_eq!(execution["parentSpanId"], parent);
        for phase in ["runner.wait_start", "runner.create", "runner.start"] {
            assert_eq!(find(phase)["parentSpanId"], execution["spanId"]);
        }
    }
}

#[tokio::test]
async fn invalid_parent_and_unavailable_collector_do_not_block_execution() {
    if run_isolated("invalid_parent_and_unavailable_collector_do_not_block_execution") {
        return;
    }
    use opentelemetry::trace::TraceContextExt;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    let server = recorder::Server::start(|_| recorder::reply(503, "")).await;
    let traces = trace::Traces::start(&server.url).unwrap();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(traces.layer()))
        .unwrap();
    let mut item = traced("invalid", 5);
    item.traceparent = "invalid-header".into();
    let span = trace::operation(&item, "runner.admission");
    assert!(span.context().span().span_context().is_valid());
    drop(span);
    let mut unsampled = traced("not-sampled", 6);
    unsampled.traceparent.replace_range(53.., "00");
    let span = trace::operation(&unsampled, "runner.admission");
    assert_eq!(
        span.context().span().span_context().trace_id().to_string(),
        format!("{:032x}", 6)
    );
    assert!(!span.context().span().span_context().is_sampled());
    drop(span);
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let runner = open(cfg(&dir), &peer).await;
    assert_eq!(
        run(&runner, item).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    assert_eq!(
        run(&runner, traced("sampled", 7)).await.outcome(),
        ExecutionOutcome::Succeeded
    );
    runner.shutdown().await;
    traces.shutdown().await;
    let mut server = server;
    let (_, req) = server.next().await;
    assert_eq!(req.uri().path(), "/v1/traces");
    assert!(
        !std::str::from_utf8(req.body())
            .unwrap()
            .contains("invalid-header")
    );
}
