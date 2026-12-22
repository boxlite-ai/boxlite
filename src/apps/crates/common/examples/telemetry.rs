//! A local API request generator and a separate Runner process.
use cp_common::telemetry::{Outcome, Service, Stage, Stats, Telemetry};

mod support;
use serde_json::Value;
use std::{env, time::Duration};
use support::{Result, gather, local_endpoint, sink};
use tokio::{process::Command, sync::mpsc};
async fn verify(mut rx: mpsc::Receiver<Value>, parents: &[String]) {
    let (mut logs, mut spans, mut metrics) = (vec![], vec![], vec![]);
    while let Some(payload) = rx.recv().await {
        assert!(!payload.to_string().contains("tenant-secret"));
        gather(&payload, "logRecords", &mut logs);
        gather(&payload, "spans", &mut spans);
        gather(&payload, "metrics", &mut metrics);
        if logs.len() >= 6 && spans.len() >= 6 && metrics.len() >= 3 {
            for parent in parents {
                let trace = &parent[3..35];
                let id = &parent[36..52];
                assert!(spans.iter().any(|s| s["name"] == "cp.http.duration"
                    && s["traceId"] == trace
                    && s["spanId"] == id));
                assert!(spans.iter().any(|s| s["name"] == "cp.start.duration"
                    && s["traceId"] == trace
                    && s["parentSpanId"] == id));
                assert!(
                    logs.iter()
                        .any(|l| l["traceId"] == trace && l["spanId"] == id)
                );
            }
            let names = metrics
                .iter()
                .map(|m| m["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            if !names.contains(&"cp.start.duration") || !names.contains(&"cp.queue.wait") {
                continue;
            }
            let metrics_json = serde_json::to_string(&metrics).unwrap();
            assert!(!metrics_json.contains("traceId"));
            for outcome in ["Ok", "Timeout", "Retry"] {
                assert!(metrics_json.contains(outcome));
            }
            println!(
                "verified {} spans / {} logs / {} metrics across API and Runner",
                spans.len(),
                logs.len(),
                metrics.len()
            );
            return;
        }
    }
    panic!("OTLP receiver closed before evidence arrived")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let budget = Duration::from_secs(10);
    if let Some(endpoint) = env::args().nth(1) {
        local_endpoint(&endpoint)?;
        let (runner, worker) = Telemetry::init(Service::Runner, &endpoint, 0, 32)?;
        for context in env::args().skip(2) {
            runner
                .start(Stage::Start, Some(&context))
                .finish(Outcome::Ok);
        }
        worker.shutdown(budget).await?;
        assert_eq!(runner.stats(), Stats::default());
        return Ok(());
    }
    let (endpoint, rx, receiver) = sink().await?;
    let (api, worker) = Telemetry::init(Service::Api, &endpoint, 1000, 32)?;
    let mut parents = vec![];
    for outcome in [Outcome::Ok, Outcome::Timeout, Outcome::Retry] {
        let span = api.start(Stage::Http, Some("tenant-secret"));
        parents.push(span.traceparent());
        span.finish(outcome);
    }
    api.start(Stage::Queue, None).finish(Outcome::Ok);
    worker.shutdown(budget).await?;
    assert_eq!(api.stats(), Stats::default());
    let status = tokio::time::timeout(
        budget,
        Command::new(env::current_exe()?)
            .kill_on_drop(true)
            .arg(endpoint)
            .args(&parents)
            .status(),
    )
    .await??;
    assert!(status.success());
    tokio::time::timeout(budget, verify(rx, &parents)).await?;
    receiver.abort();
    Ok(())
}
