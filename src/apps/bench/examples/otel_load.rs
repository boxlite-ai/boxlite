//! Run only against a dedicated loopback Collector and a dedicated ClickHouse otel database.
use clickhouse::Client;
use cp_common::telemetry::{Outcome, Service, Stage, Telemetry};
use serde_json::json;
use std::time::{Duration, Instant};
type Test<T> = Result<T, Box<dyn std::error::Error>>;

fn local_url(key: &str, default_port: u16) -> Test<String> {
    let url = match std::env::var(key) {
        Ok(value) => url::Url::parse(&value)?,
        Err(std::env::VarError::NotPresent) => {
            url::Url::parse(&format!("http://127.0.0.1:{default_port}"))?
        }
        Err(error) => return Err(error.into()),
    };
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected an isolated loopback endpoint".into());
    }
    Ok(url.to_string())
}

async fn counts(db: &Client) -> Test<Vec<u64>> {
    // Scalar subqueries can be Nullable(UInt64). Each count() always returns
    // one row, so remove the null flag before decoding three RowBinary u64s.
    let sql = "SELECT assumeNotNull((SELECT count() FROM otel_logs)),
                      assumeNotNull((SELECT count() FROM otel_traces)),
                      assumeNotNull((SELECT count() FROM otel_metrics_gauge))";
    let (logs, spans, gauges) = tokio::time::timeout(
        Duration::from_secs(4),
        db.query(sql).fetch_one::<(u64, u64, u64)>(),
    )
    .await??;
    Ok(vec![logs, spans, gauges])
}

async fn linked_sample(db: &Client, trace: &str) -> Test<bool> {
    let logs = db
        .query("SELECT SpanId FROM otel_logs WHERE TraceId={trace:String} LIMIT 2")
        .param("trace", trace)
        .fetch_all::<String>()
        .await?;
    let spans = db
        .query("SELECT SpanId FROM otel_traces WHERE TraceId={trace:String} LIMIT 2")
        .param("trace", trace)
        .fetch_all::<String>()
        .await?;
    Ok(logs.len() == 1 && logs == spans)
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
    let collector = local_url("CP_OTLP_CLICKHOUSE_URL", 4318)?;
    let db = Client::default()
        .with_url(local_url("CP_CLICKHOUSE_URL", 8123)?)
        .with_database("otel")
        .with_user("cp_test")
        .with_password(pass);
    let baseline = counts(&db).await?;
    let mut senders = Vec::new();
    let mut exporters = Vec::new();
    for _ in 0..workers {
        let (t, e) = Telemetry::init(Service::Api, &collector, 1000, 8192)?;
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
    let cutoff = delta(counts(&db).await?);
    let closed = closing.await?;
    let lost: u64 = senders.iter().map(|s| s.stats().dropped).sum();
    let failed: u64 = senders.iter().map(|s| s.stats().failed_exports).sum();
    let mut final_rows = cutoff.clone();
    while final_rows.iter().any(|v| *v < issued as u64 - lost)
        && start.elapsed() < Duration::from_secs(85)
    {
        tokio::time::sleep(Duration::from_secs(1)).await;
        final_rows = delta(counts(&db).await?);
    }
    let trace = format!("{prefix}{:016x}", 0);
    let linked = tokio::time::timeout(Duration::from_secs(4), linked_sample(&db, &trace)).await??;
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
