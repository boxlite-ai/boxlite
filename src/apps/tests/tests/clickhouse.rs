use cp_integration_tests::telemetry::{self, gauges, logs, spans};
use std::time::Duration;

const TRACE: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
#[ignore = "requires isolated CP_CLICKHOUSE_URL and a disposable test user"]
async fn reads_vendored_otel_schema_from_disposable_database() {
    let admin = telemetry::local_database();
    let database = format!("cp_ck_{}", uuid::Uuid::new_v4().simple());
    let execute = async |sql: String| {
        tokio::time::timeout(Duration::from_secs(15), admin.query(&sql).execute())
            .await
            .map_err(|_| clickhouse::error::Error::TimedOut)?
    };
    execute(format!("CREATE DATABASE {database}"))
        .await
        .unwrap();
    let result = async {
        let schema = include_str!("../../../../apps/infra/clickhouse/otel-schema-v0.144.0.sql");
        for table in ["otel_logs", "otel_traces", "otel_metrics_gauge"] {
            let ddl = schema.split(';')
                .find(|sql|sql.contains("CREATE TABLE") && sql.contains(table))
                .ok_or("missing collector table")?;
            let ddl = ddl
                .replace("`otel`.", &format!("{database}."))
                .replace("\"otel\".", &format!("{database}."))
                .replace("__RETENTION_HOURS__", "24");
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
        let client = admin.clone().with_database(&database);
        let logs = logs(&client, TRACE).await?;
        let spans = spans(&client, TRACE).await?;
        let metrics = gauges(&client, "cp-api", "cp.http.duration", 0).await?;
        let absent = gauges(&client, "cp-runner", "cp.http.duration", 0).await?;
        if logs.len() != 1
            || logs[0].body != "accepted"
            || spans.len() != 1
            || spans[0].span_id != logs[0].span_id
            || spans[0].duration_ns != 1234
            || metrics.len() != 1
            || metrics[0].reading != 7.5
            || !absent.is_empty()
        {
            return Err("unexpected ClickHouse result".into());
        }
        Ok::<_,Box<dyn std::error::Error>>(())
    }.await;
    execute(format!("DROP DATABASE {database} SYNC"))
        .await
        .unwrap();
    result.unwrap();
}
