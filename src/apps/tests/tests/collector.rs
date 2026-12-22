//! Only the local Collector writes to ClickHouse. Each run owns a fresh trace.
use cp_common::telemetry::{Outcome, Service, Stage, Stats, Telemetry};
use cp_integration_tests::telemetry::{self, loopback};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, timeout};

const MARKER: &str = "tenant-secret";

#[tokio::test]
#[ignore = "requires the local OTLP Collector with the ClickHouse exporter"]
async fn collector_persists_correlated_signals_without_untrusted_context() {
    let reader = telemetry::local_database();
    let (telemetry, exporter) = Telemetry::init(
        Service::Api,
        loopback("CP_OTLP_CLICKHOUSE_URL").as_str(),
        1000,
        8,
    )
    .unwrap();

    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let request = telemetry.start(Stage::Http, Some(MARKER));
    let root = request.traceparent();
    let rpc = telemetry.start(Stage::Rpc, Some(&root));
    let child = rpc.traceparent();
    sleep(Duration::from_millis(3)).await;
    rpc.finish(Outcome::Ok);
    request.finish(Outcome::Ok);
    exporter.shutdown(Duration::from_secs(10)).await.unwrap();
    assert_eq!(telemetry.stats(), Stats::default());

    let trace = &root[3..35];
    let parent_id = &root[36..52];
    let expected = [
        (parent_id, "", "cp.http.duration"),
        (&child[36..52], parent_id, "cp.rpc.duration"),
    ];
    let result = timeout(Duration::from_secs(30), async {
        'poll: loop {
            sleep(Duration::from_millis(250)).await;
            let logs = telemetry::logs(&reader, trace).await.unwrap();
            let spans = telemetry::spans(&reader, trace).await.unwrap();
            assert!(
                logs.iter()
                    .all(|l| !l.body.contains(MARKER) && !l.severity.contains(MARKER))
            );
            assert!(
                spans
                    .iter()
                    .all(|s| !s.name.contains(MARKER) && !s.parent_span_id.contains(MARKER))
            );
            for (id, parent, name) in expected {
                let Some(span) = spans.iter().find(|s| s.span_id == id) else {
                    continue 'poll;
                };
                let Some(log) = logs.iter().find(|l| l.span_id == id) else {
                    continue 'poll;
                };
                assert!(span.trace_id == trace && log.trace_id == trace);
                assert!(span.parent_span_id == parent && span.name == name && log.body == name);
                assert!(log.service == "cp-api" && span.service == log.service);

                // Gauges omit trace IDs to keep cardinality bounded. Match the
                // same elapsed time at nanosecond precision in this run's window.
                let ns = span.duration_ns;
                assert!(ns > 0);
                let gauges = telemetry::gauges(&reader, "cp-api", name, since)
                    .await
                    .unwrap();
                if !gauges.iter().any(|g| {
                    g.service == span.service
                        && g.name == name
                        && g.unit == "ms"
                        && g.timestamp_ms >= since
                        && (g.reading * 1_000_000.0).round() == ns as f64
                }) {
                    continue 'poll;
                }
            }
            break;
        }
    })
    .await;
    result.expect("Collector did not persist correlated logs, spans and gauges in 30s");
}
