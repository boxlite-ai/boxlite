//! Run only against a dedicated loopback Collector and a dedicated ClickHouse otel database.
use cp_api::clickhouse::Client;
use cp_common::telemetry::{Outcome, Service, Stage, Telemetry};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
type Test<T> = Result<T, Box<dyn std::error::Error>>;

async fn counts(http: &reqwest::Client, pass: &str) -> Test<Vec<u64>> {
    let sql = "SELECT (SELECT count() FROM otel.otel_logs), (SELECT count() FROM otel.otel_traces), (SELECT count() FROM otel.otel_metrics_gauge)";
    let body = http
        .post("http://127.0.0.1:8123/")
        .basic_auth("cp_test", Some(pass))
        .body(sql)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let rows = body
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<Vec<u64>, _>>()?;
    if rows.len() != 3 {
        return Err("expected 3 counters".into());
    }
    Ok(rows)
}
#[tokio::main]
async fn main() -> Test<()> {
    let workers: usize = std::env::args()
        .nth(1)
        .ok_or("supply worker count")?
        .parse()?;
    if ![1, 2, 4, 8, 10].contains(&workers) {
        return Err("invalid worker count".into());
    }
    let pass = std::env::var("CP_CLICKHOUSE_PASSWORD")?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    let baseline = counts(&http, &pass).await?;
    let mut senders = Vec::new();
    let mut exporters = Vec::new();
    for _ in 0..workers {
        let (t, e) = Telemetry::init(Service::Api, "http://127.0.0.1:4318", 1000, 8192)?;
        senders.push(t);
        exporters.push(e);
    }
    let prefix = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    let offer_ms = match std::env::var("CP_OFFER_MS") {
        Ok(raw) => raw.parse::<u64>()?,
        Err(std::env::VarError::NotPresent) => 59_000,
        Err(error) => return Err(error.into()),
    };
    if !(1..=60_000).contains(&offer_ms) {
        return Err("CP_OFFER_MS must be in 1..=60000".into());
    }
    let start = Instant::now();
    let mut issued = 0;
    for i in 0..10000 {
        tokio::time::sleep_until((start + Duration::from_nanos(offer_ms * 100 * i)).into()).await;
        if start.elapsed() >= Duration::from_secs(60) {
            break;
        }
        for _ in 0..100 {
            let parent = format!("00-{prefix}{issued:016x}-0000000000000001-01");
            senders[issued % workers]
                .start(Stage::Http, Some(&parent))
                .finish(Outcome::Ok);
            issued += 1;
        }
    }
    let closing = tokio::spawn(async move {
        futures::future::join_all(
            exporters
                .into_iter()
                .map(|e| e.shutdown(Duration::from_secs(20))),
        )
        .await
        .into_iter()
        .all(|r| r.is_ok())
    });
    tokio::time::sleep_until((start + Duration::from_secs(60)).into()).await;
    let delta = |values: Vec<u64>| {
        values
            .iter()
            .zip(&baseline)
            .map(|(v, b)| v.saturating_sub(*b))
            .collect::<Vec<_>>()
    };
    let cutoff = delta(counts(&http, &pass).await?);
    let closed = closing.await?;
    let lost: u64 = senders.iter().map(|s| s.stats().dropped).sum();
    let failed: u64 = senders.iter().map(|s| s.stats().failed_exports).sum();
    let mut final_rows = cutoff.clone();
    while final_rows.iter().any(|v| *v < issued as u64 - lost)
        && start.elapsed() < Duration::from_secs(85)
    {
        tokio::time::sleep(Duration::from_secs(1)).await;
        final_rows = delta(counts(&http, &pass).await?);
    }
    let reader = Client::new(
        "http://127.0.0.1:8123",
        "otel",
        Default::default(),
        4 * 1024 * 1024,
        Arc::new(move || Some(("cp_test".into(), pass.clone()))),
    )?;
    let trace = format!("{prefix}{:016x}", 0);
    let logs = reader.logs(&trace, 8).await?;
    let spans = reader.spans(&trace, 8).await?;
    let linked = logs.len() == 1 && spans.len() == 1 && logs[0].span_id == spans[0].span_id;
    reader.close().await?;
    let met = issued == 1_000_000
        && closed
        && linked
        && failed == 0
        && lost == 0
        && cutoff == [1000000; 3]
        && final_rows == cutoff;
    println!(
        "{}",
        json!({"workers":workers,"offer_ms":offer_ms,"issued":issued,"dropped":lost,"failed_exports":failed,"closed":closed,"signal_order":["logs","traces","gauges"],"at_60s":cutoff,"after_drain":final_rows,"linked_sample":linked,"elapsed":start.elapsed().as_secs_f64(),"met":met})
    );
    if !met {
        return Err("incomplete telemetry".into());
    }
    Ok(())
}
