use super::*;
use tracing_subscriber::prelude::*;
#[path = "../../../../crates/clients/http/tests/support/mod.rs"]
mod recorder;

// The binary installs one subscriber before starting any Runner tasks.
// Reproduce that ordering without racing other tests using the same callsites.
pub(super) fn run_isolated(test: &str) -> bool {
    const CHILD: &str = "CP_RUNNER_TRACE_TEST";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    let name = format!("next::tests::{test}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--include-ignored", "--nocapture"])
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

pub(super) struct Capture {
    traces: trace::Traces,
    _server: recorder::Server,
    spans: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Capture {
    pub(super) async fn start() -> Self {
        let spans = Arc::new(Mutex::new(Vec::new()));
        let recorded = spans.clone();
        let server = recorder::Server::start(move |req| {
            assert_eq!(req.uri().path(), "/v1/traces");
            assert_eq!(req.headers()["content-type"], "application/json");
            let data: serde_json::Value = serde_json::from_slice(req.body()).unwrap();
            for resource in data["resourceSpans"].as_array().unwrap() {
                for scope in resource["scopeSpans"].as_array().unwrap() {
                    recorded
                        .lock()
                        .unwrap()
                        .extend(scope["spans"].as_array().unwrap().iter().cloned());
                }
            }
            recorder::reply(200, "{}")
        })
        .await;
        let traces = trace::Traces::start(&server.url).unwrap();
        tracing::subscriber::set_global_default(
            tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer().with_filter(
                        tracing_subscriber::filter::Targets::new()
                            .with_target("cp_runner", tracing::Level::INFO),
                    ),
                )
                .with(traces.layer()),
        )
        .unwrap();
        // A log subscriber can allocate a tracing span even when the OTLP
        // layer filters it out. Check for an actual OpenTelemetry context.
        let check_background = || {
            use opentelemetry::trace::TraceContextExt;
            use tracing_opentelemetry::OpenTelemetrySpanExt;
            let span = tracing::debug_span!(target: "boxlite.boot", "background");
            assert!(!span.context().span().span_context().is_valid());
        };
        check_background();
        tracing::info_span!(target: "cp_runner", "unrelated").in_scope(check_background);
        Self {
            traces,
            _server: server,
            spans,
        }
    }

    pub(super) async fn finish(self) -> Vec<serde_json::Value> {
        self.traces.shutdown().await;
        let spans = std::mem::take(&mut *self.spans.lock().unwrap());
        let body = serde_json::to_string(&spans).unwrap();
        for secret in [
            "private-",
            "dispatch_token",
            "alpine",
            "vmlinux",
            "runtime_spec",
            "/tmp/",
        ] {
            assert!(!body.contains(secret), "unexpected {secret} in spans");
        }
        spans
    }
}

#[tokio::test]
async fn native_batch_and_restart_keep_independent_trace_parents() {
    if run_isolated("tracing_export::native_batch_and_restart_keep_independent_trace_parents") {
        return;
    }
    let capture = Capture::start().await;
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
    peer.fail_before_spawn.store(true, Ordering::SeqCst);
    assert_eq!(
        run(&r, traced("private-failed", 5)).await.outcome(),
        ExecutionOutcome::Failed
    );
    let mut unsampled = traced("private-unsampled", 6);
    unsampled.traceparent.replace_range(53.., "00");
    run(&r, unsampled).await;
    r.shutdown().await;
    let spans = capture.finish().await;
    assert!(!spans.iter().any(|s| s["traceId"] == format!("{:032x}", 6)));
    for n in 1..=5 {
        let group: Vec<_> = spans
            .iter()
            .filter(|s| s["traceId"] == format!("{n:032x}"))
            .collect();
        let find = |name: &str| {
            *group
                .iter()
                .find(|s| s["name"] == name)
                .unwrap_or_else(|| panic!("missing {name} in trace {n}"))
        };
        let parent = format!("{n:016x}");
        if n != 3 {
            assert_eq!(find("runner.op_permission")["parentSpanId"], parent);
            let attributes = find("runner.op_permission")["attributes"]
                .as_array()
                .unwrap();
            for key in [
                "enqueue_us",
                "queue_us",
                "execute_us",
                "wait_commit_us",
                "commit_us",
                "publish_us",
                "resume_us",
                "batch_jobs",
                "batch_items",
                "slots_used",
            ] {
                assert!(
                    attributes.iter().any(|attr| attr["key"] == key
                        && attr["value"]["intValue"]
                            .as_str()
                            .is_some_and(|s| s.parse::<u64>().is_ok())),
                    "missing journal timing {key}"
                );
            }
            assert_eq!(
                find("runner.journal.lookup")["parentSpanId"],
                find("runner.op_permission")["spanId"]
            );
            if n != 4 {
                assert!(
                    find("runner.op_permission")["attributes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|attr| attr["key"] == "event_seq"
                            && attr["value"]["intValue"]
                                .as_str()
                                .is_some_and(|s| s.parse::<u64>().is_ok_and(|seq| seq > 0)))
                );
                assert_eq!(
                    find("runner.journal.accept")["parentSpanId"],
                    find("runner.op_permission")["spanId"]
                );
            }
        }
        if n == 4 {
            assert_eq!(group.len(), 2);
            continue;
        }
        let execution = find(if n == 3 {
            "runner.recovery"
        } else {
            "runner.operation"
        });
        assert_eq!(execution["parentSpanId"], parent);
        for phase in [
            "runner.wait_boot_slot",
            "inventory.get_or_create",
            "runner.boot_box",
            "runner.journal.complete",
        ] {
            assert_eq!(find(phase)["parentSpanId"], execution["spanId"]);
        }
        if n == 5 {
            assert_eq!(find("runner.cleanup")["parentSpanId"], execution["spanId"]);
            assert_eq!(
                find("runner.remove_box")["parentSpanId"],
                find("runner.cleanup")["spanId"]
            );
        }
        assert!(!group.iter().any(|s| s["name"] == "runner.read_box_state"));
    }
}

#[tokio::test]
async fn invalid_parent_and_unavailable_collector_do_not_block_execution() {
    if run_isolated(
        "tracing_export::invalid_parent_and_unavailable_collector_do_not_block_execution",
    ) {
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
    let span = trace::operation(&item, "runner.op_permission");
    assert!(span.context().span().span_context().is_valid());
    drop(span);
    let mut unsampled = traced("not-sampled", 6);
    unsampled.traceparent.replace_range(53.., "00");
    let span = trace::operation(&unsampled, "runner.op_permission");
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
