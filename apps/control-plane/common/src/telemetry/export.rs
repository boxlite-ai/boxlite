use super::*;
use serde_json::{Value, json};

fn payloads(service: Service, points: &[Point]) -> Vec<(&'static str, Value)> {
    let resource = json!({"attributes":[{"key":"service.name","value":{"stringValue":format!("cp-{service:?}").to_lowercase()}}]});
    let (mut spans, mut logs, mut metrics) = (Vec::new(), Vec::new(), Vec::new());
    for p in points {
        let (name, unit) = p.stage.metric();
        let end = (p.start + p.elapsed.as_nanos()).to_string();
        let labels = json!([{"key":"outcome","value":{"stringValue":format!("{:?}",p.outcome)}}]);
        if p.trace.sampled {
            let mut span = json!({"traceId":p.trace.id,"spanId":p.id,"name":name,"kind":1,
              "startTimeUnixNano":p.start.to_string(),"endTimeUnixNano":end,"attributes":labels,
              "status":{"code":if matches!(p.outcome,Outcome::Ok){1}else{2}}});
            if let Some(parent) = &p.trace.parent {
                span["parentSpanId"] = json!(parent);
            }
            spans.push(span);
        }
        logs.push(json!({"timeUnixNano":end,"severityNumber":9,"body":{"stringValue":name},
            "attributes":labels,"traceId":p.trace.id,"spanId":p.id,"flags":u8::from(p.trace.sampled)}));
        metrics.push(
            json!({"name":name,"unit":unit,"gauge":{"dataPoints":[{"timeUnixNano":end,
            "asDouble":p.value,"attributes":labels}]}}),
        );
    }
    let mut out = vec![
        (
            "logs",
            json!({"resourceLogs":[{"resource":resource,"scopeLogs":[{"logRecords":logs}]}]}),
        ),
        (
            "metrics",
            json!({"resourceMetrics":[{"resource":resource,"scopeMetrics":[{"metrics":metrics}]}]}),
        ),
    ];
    if !spans.is_empty() {
        out.push((
            "traces",
            json!({"resourceSpans":[{"resource":resource,"scopeSpans":[{"spans":spans}]}]}),
        ));
    }
    out
}

pub(super) async fn run(
    service: Service,
    url: reqwest::Url,
    http: reqwest::Client,
    mut rx: mpsc::Receiver<Point>,
    mut stop: oneshot::Receiver<()>,
    counters: Arc<Counters>,
) {
    const BATCH: usize = 128;
    let mut batch = Vec::with_capacity(BATCH);
    let mut closing = false;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop, if !closing => {closing=true;rx.close();continue;}
            n = rx.recv_many(&mut batch,BATCH) => if n == 0 {break;}
        }
        for (signal, body) in payloads(service, &batch) {
            let mut target = url.clone();
            target
                .path_segments_mut()
                .expect("validated HTTP endpoint")
                .pop_if_empty()
                .extend(["v1", signal]);
            let result = http.post(target).json(&body).send().await;
            if !result.is_ok_and(|r| r.status().is_success()) {
                counters.failed_exports.fetch_add(1, Ordering::Relaxed);
            }
        }
        batch.clear();
    }
}
