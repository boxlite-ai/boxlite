#[path = "../../http/tests/support/mod.rs"]
mod support;

use cp_clickhouse::{Client, Credentials};
use cp_common::error::Kind;
use cp_http::Config;
use std::{collections::HashMap, sync::Arc, time::Duration};
use support::{Server, reply};
use url::Url;

const TRACE: &str = "0123456789abcdef0123456789abcdef";
const LOG: &str = r#"{"trace_id":"0123456789abcdef0123456789abcdef","span_id":"11","service":"cp-api","severity":"INFO","body":"tenant-secret"}"#;

fn credentials() -> Credentials {
    Arc::new(|| Some(("reader".into(), "test-pwd".into())))
}

#[tokio::test]
async fn pooled_get_uses_typed_parameters_and_never_exposes_credentials() {
    let mut server = Server::start(|_| reply(200, format!("{LOG}\n{LOG}\n"))).await;
    let client = Client::new(&server.url, "otel", Config::default(), 4096, credentials()).unwrap();
    let rows = client.logs(TRACE, 2).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].body, "tenant-secret");
    let (socket, request) = server.next().await;
    assert_eq!(request.method(), "GET");
    assert_eq!(
        request.headers()["authorization"],
        "Basic cmVhZGVyOnRlc3QtcHdk"
    );
    let args: HashMap<_, _> =
        url::form_urlencoded::parse(request.uri().query().unwrap().as_bytes()).collect();
    assert_eq!(args["param_trace"], TRACE);
    assert_eq!(args["param_rows"], "2");
    assert_eq!(args["database"], "otel");
    assert!(args["query"].contains("TraceId={trace:String}"));
    assert!(!args["query"].contains(TRACE));
    assert!(!format!("{client:?} {rows:?}").contains("tenant-secret"));
    assert!(!format!("{client:?} {}", request.uri()).contains("test-pwd"));
    assert_eq!(
        client.logs(TRACE, 1).await.unwrap_err().kind(),
        Kind::Permanent
    );
    assert_eq!(server.next().await.0, socket);
    assert!(client.logs("bad';DROP TABLE x", 5).await.is_err());
    assert!(client.gauges("api", "x;DROP", 0, 10).await.is_err());
    let clone = client.clone();
    client.close().await.unwrap();
    assert_eq!(
        clone.logs(TRACE, 2).await.unwrap_err().kind(),
        Kind::Rejected
    );
}

#[tokio::test]
async fn rejects_unsafe_origins_untrusted_responses_and_missing_credentials() {
    for url in [
        "http://example.org",
        "https://reader:secret@example.org",
        "https://example.org/?query=CREATE",
    ] {
        assert!(Client::new(url, "otel", Config::default(), 100, credentials()).is_err());
    }
    let server = Server::start(|_| reply(200, LOG)).await;
    let missing = Client::new(
        &server.url,
        "otel",
        Config::default(),
        100,
        Arc::new(|| None),
    )
    .unwrap();
    assert_eq!(
        missing.spans(TRACE, 1).await.unwrap_err().kind(),
        Kind::Rejected
    );
    let small = Client::new(&server.url, "otel", Config::default(), 8, credentials()).unwrap();
    assert_eq!(
        small.logs(TRACE, 1).await.unwrap_err().kind(),
        Kind::Permanent
    );
    for (status, kind) in [
        (200, Kind::Permanent),
        (401, Kind::Rejected),
        (429, Kind::RetryableRead),
        (503, Kind::RetryableRead),
    ] {
        let server = Server::start(move |_| reply(status, "sensitive tenant diagnostic")).await;
        let client =
            Client::new(&server.url, "otel", Config::default(), 4096, credentials()).unwrap();
        let err = client.logs(TRACE, 1).await.unwrap_err();
        assert_eq!(err.kind(), kind);
        assert!(!format!("{err:?} {err}").contains("sensitive"));
    }
}

#[tokio::test]
async fn stalled_query_holds_concurrency_until_timeout() {
    let mut server = Server::start(|_| reply(200, "")).await;
    let config = Config {
        request: Duration::from_millis(300),
        max_in_flight: 1,
        ..Config::default()
    };
    let client = Client::new(
        &format!("{}/stall", server.url),
        "otel",
        config,
        4096,
        credentials(),
    )
    .unwrap();
    let other = client.clone();
    let request = tokio::spawn(async move { other.logs(TRACE, 1).await });
    server.next().await;
    assert_eq!(
        client.spans(TRACE, 1).await.unwrap_err().kind(),
        Kind::Rejected
    );
    assert_eq!(
        request.await.unwrap().unwrap_err().kind(),
        Kind::RetryableRead
    );
    client.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated CP_CLICKHOUSE_URL and a disposable test user"]
async fn reads_vendored_otel_schema_from_disposable_database() {
    let endpoint = Url::parse(&std::env::var("CP_CLICKHOUSE_URL").unwrap()).unwrap();
    assert_eq!(endpoint.scheme(), "http");
    assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    assert!(endpoint.port().is_some() && endpoint.query().is_none() && endpoint.path() == "/");
    assert!(
        endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.fragment().is_none()
    );
    let username = std::env::var("CP_CLICKHOUSE_USER").unwrap();
    let password = std::env::var("CP_CLICKHOUSE_PASSWORD").unwrap();
    let database = format!("cp_ck_{}", uuid::Uuid::new_v4().simple());
    // Only this fixture has a write-capable HTTP client. Never provision deployed schemas.
    let admin = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let execute = async |sql: String| -> Result<(), String> {
        let response = admin
            .post(endpoint.clone())
            .basic_auth(&username, Some(&password))
            .body(sql)
            .send()
            .await
            .map_err(|_| "local ClickHouse unavailable".to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "fixture SQL failed: {} code {:?}",
                response.status(),
                response.headers().get("x-clickhouse-exception-code")
            ));
        }
        Ok(())
    };
    execute(format!("CREATE DATABASE {database}"))
        .await
        .unwrap();
    let result=async {
        let schema=include_str!("../../../../../../apps/infra/clickhouse/otel-schema-v0.144.0.sql");
        for table in ["otel_logs","otel_traces","otel_metrics_gauge"]{
            let ddl=schema.split(';').find(|sql|sql.contains("CREATE TABLE") && sql.contains(table))
                .ok_or("missing collector table")?;
            let ddl=ddl.replace("`otel`.",&format!("{database}."))
                .replace("\"otel\".",&format!("{database}.")).replace("__RETENTION_HOURS__","24");
            if !ddl.trim_start().starts_with(&format!("CREATE TABLE IF NOT EXISTS {database}.")) {
                return Err("unexpected collector DDL".into());
            }
            execute(ddl).await?;
        }
        execute(format!("INSERT INTO {database}.otel_logs (Timestamp,TraceId,SpanId,ServiceName,Body)
            VALUES(now64(9),'{TRACE}','span','cp-api','accepted'),(now64(9),'other','span','cp-api','foreign')")).await?;
        execute(format!("INSERT INTO {database}.otel_traces (Timestamp,TraceId,SpanId,ParentSpanId,ServiceName,SpanName,Duration)
            VALUES(now64(9),'{TRACE}','span','root','cp-runner','cp.start.duration',1234)")).await?;
        execute(format!("INSERT INTO {database}.otel_metrics_gauge (TimeUnix,ServiceName,MetricName,MetricUnit,Value)
            VALUES(now64(9),'cp-api','cp.http.duration','ms',7.5)")).await?;
        let auth:Credentials=Arc::new({
            let pair=(username.clone(),password.clone());
            move ||Some(pair.clone())
        });
        let client=Client::new(endpoint.as_str(),&database,Config::default(),4096,auth)?;
        let logs=client.logs(TRACE,5).await?;
        let spans=client.spans(TRACE,5).await?;
        let metrics=client.gauges("cp-api","cp.http.duration",0,5).await?;
        let absent=client.gauges("cp-runner","cp.http.duration",0,5).await?;
        client.close().await?;
        if logs.len()!=1 || logs[0].body!="accepted" || spans.len()!=1 || spans[0].span_id!=logs[0].span_id
            || spans[0].duration_ns!="1234" || metrics.len()!=1 || metrics[0].reading!=7.5 || !absent.is_empty(){
            return Err("unexpected ClickHouse result".into());
        }
        Ok::<_,Box<dyn std::error::Error>>(())
    }.await;
    execute(format!("DROP DATABASE {database} SYNC"))
        .await
        .unwrap();
    result.unwrap();
}
