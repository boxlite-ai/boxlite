//! A separate test binary owns Runner's process-wide tracing subscriber.
#[path = "../../crates/common/examples/support/spans.rs"]
mod spans;
#[allow(dead_code)]
mod support;

use cp_contracts::dispatch::Resources;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use support::{LOCAL, Rig, Test, recorder};
use tracing_subscriber::prelude::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn create_trace_crosses_native_dispatch() -> Test {
    let batches = Arc::new(Mutex::new(Vec::new()));
    let received = batches.clone();
    let sink = recorder::Server::start(move |req| {
        let data: Value = serde_json::from_slice(req.body()).unwrap();
        received.lock().unwrap().push(data);
        recorder::reply(200, "{}")
    })
    .await;
    let traces = cp_runner::next::trace::Traces::start(&sink.url)?;
    tracing_subscriber::registry().with(traces.layer()).init();
    let rig = Rig::start(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 64 << 30,
        },
        Duration::from_secs(10),
    )
    .await?;
    let http =
        cp_api::HttpServer::bind_with_otlp(LOCAL, Default::default(), rig.api.clone(), &sink.url)
            .await?;
    let post = || {
        rig.client
            .post(format!("http://{}/v1/boxes", http.addr()))
            .bearer_auth("owner")
            .json(&json!({"image":"alpine","cpus":1,"memory_mib":512}))
    };
    let sampled = "00-12345678123456781234567812345678-1234123412341234-01";
    let off = "00-99999999999999999999999999999999-1234123412341234-00";
    let (a, b) = tokio::try_join!(
        post().header("traceparent", sampled).send(),
        post().header("traceparent", off).send()
    )?;
    for (response, parent) in [(a, sampled), (b, off)] {
        assert_eq!(response.status(), 201, "{}", response.text().await?);
        assert_eq!(response.headers()["x-trace-id"], &parent[3..35]);
    }
    let generated = post().send().await?;
    assert_eq!(generated.status(), 201);
    let id = generated.headers()["x-trace-id"].to_str()?;
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    // A failed launch requires the API to read the committed result back.
    rig.runtime.reject.store(true, Ordering::Relaxed);
    let failed = post().send().await?;
    assert_eq!(failed.status(), 503);
    let failed_id = failed.headers()["x-trace-id"].to_str()?.to_owned();
    assert_eq!(failed.json::<Value>().await?["code"], "startup_failed");
    let invalid = rig
        .client
        .post(format!("http://{}/api/v1/boxes", http.addr()))
        .header("traceparent", "private-invalid")
        .bearer_auth("invalid")
        .send()
        .await?;
    assert_eq!(invalid.status(), 401);
    assert_ne!(invalid.headers()["x-trace-id"], id);
    http.shutdown().await?;
    rig.shutdown().await?;
    traces.shutdown().await;

    let batches = batches.lock().unwrap();
    let mut file = tempfile::NamedTempFile::new()?;
    let mut audits = Vec::new();
    for data in batches.iter() {
        spans::write(&mut file, data)?;
        if let Some(records) = data.pointer("/resourceLogs/0/scopeLogs/0/logRecords") {
            audits.extend(records.as_array().unwrap().iter());
        }
    }
    for trace_id in [id, &sampled[3..35], &off[3..35]] {
        assert!(audits.iter().any(|log| {
            log["traceId"] == trace_id
                && log["attributes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["key"] == "trace_id" && a["value"]["stringValue"] == trace_id)
        }));
    }
    let lines = std::fs::read_to_string(file.path())?;
    for excluded in ["\"owner\"", "alpine", "request_audit", &off[3..35]] {
        assert!(!lines.contains(excluded));
    }
    let spans = lines
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    for name in ["api.create", "runner.operation"] {
        assert!(
            spans
                .iter()
                .any(|s| s["traceId"] == id && s["name"] == name),
            "missing {name} for a request without traceparent"
        );
    }
    let find = |service: &str, name: &str| {
        spans
            .iter()
            .find(|s| {
                s["traceId"] == sampled[3..35] && s["service"] == service && s["name"] == name
            })
            .unwrap_or_else(|| panic!("missing {service}/{name}"))
    };
    let root = find("cp-api", "api.create");
    assert_eq!(root["parentSpanId"], &sampled[36..52]);
    for (parent, name) in [
        ("api.create", "api.authenticate"),
        ("api.create", "api.schedule"),
        ("api.create", "api.runner_rpc"),
        ("api.create", "api.commit_result"),
        ("api.schedule", "api.quota"),
        ("api.schedule", "api.bind_runner"),
        ("api.commit_result", "api.sync_capacity"),
        ("api.commit_result", "api.pg_write"),
        ("api.commit_result", "api.save_reply"),
    ] {
        let child = find("cp-api", name);
        assert_eq!(
            child["parentSpanId"],
            find("cp-api", parent)["spanId"],
            "{name}"
        );
        assert_eq!(child["outcome"], "Ok", "{name}");
    }
    let api_span = |trace: &str, name: &str| {
        spans
            .iter()
            .find(|s| s["traceId"] == trace && s["service"] == "cp-api" && s["name"] == name)
    };
    for success in [&sampled[3..35], id] {
        assert!(api_span(success, "api.pg_recheck").is_none());
    }
    let recheck = api_span(&failed_id, "api.pg_recheck").unwrap();
    assert_eq!(
        recheck["parentSpanId"],
        api_span(&failed_id, "api.commit_result").unwrap()["spanId"]
    );
    assert_eq!(recheck["outcome"], "Ok");
    let rejected = invalid.headers()["x-trace-id"].to_str()?;
    let auth = api_span(rejected, "api.authenticate").unwrap();
    assert_eq!(auth["outcome"], "Rejected");
    assert!(api_span(rejected, "api.schedule").is_none());
    let rpc = find("cp-api", "api.runner_rpc");
    for name in ["runner.op_permission", "runner.operation"] {
        assert_eq!(find("cp-runner", name)["parentSpanId"], rpc["spanId"]);
    }
    assert_eq!(
        find("cp-runner", "inventory.get_or_create")["parentSpanId"],
        find("cp-runner", "runner.operation")["spanId"]
    );
    assert_eq!(
        find("cp-runner", "runner.boot_box")["parentSpanId"],
        find("cp-runner", "runner.operation")["spanId"]
    );
    assert!(!serde_json::to_string(&*batches)?.contains("private-invalid"));
    print!("{lines}");
    Ok(())
}
