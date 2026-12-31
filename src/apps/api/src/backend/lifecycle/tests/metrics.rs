use super::*;
use crate::recorder;
use cp_common::telemetry::{Service, Telemetry, client::ClientMetrics};
use std::time::Duration;

#[tokio::test]
#[ignore = "isolated CP_DATABASE_URL"]
async fn postgres_times_each_attempt_including_replay_and_exhausted_pool() {
    let url = url::Url::parse(&std::env::var("CP_DATABASE_URL").unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    let mut receiver = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let (tel, export) =
        Telemetry::init_with_interval(Service::Api, &receiver.url, 0, 8, Duration::from_secs(60))
            .unwrap();
    let config = cp_database::Config {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let db = Database::connect(url.as_str(), &config)
        .await
        .unwrap()
        .with_metrics(ClientMetrics::new(tel.meter()));
    let (item, event, body) = attempt(&Uuid::new_v4().to_string(), "private-operation", "STARTED");
    for _ in 0..2 {
        assert_eq!(persist(&db, &item, &event, &body).await.unwrap(), body);
    }
    let lease = db.pool().acquire().await.unwrap();
    assert!(matches!(
        db.begin().await,
        Err(cp_database::Error::Unavailable(sqlx::Error::PoolTimedOut))
    ));
    drop(lease);
    export.shutdown(Duration::from_secs(3)).await.unwrap();
    let batch: Value = serde_json::from_slice(receiver.next().await.1.body()).unwrap();
    assert!(!batch.to_string().contains("private-operation"));
    let metrics = batch["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .unwrap();
    let metric = |name: &str| metrics.iter().find(|m| m["name"] == name).unwrap();
    let rows = &metric("cp.db.postgresql.batch_size")["histogram"]["dataPoints"][0];
    assert_eq!(rows["sum"], 2.);
    let durations = metric("cp.db.duration")["histogram"]["dataPoints"]
        .as_array()
        .unwrap();
    assert_eq!(durations.len(), 3);
    for (operation, result, count) in [
        ("begin", "ok", "2"),
        ("begin", "timeout", "1"),
        ("transaction", "ok", "2"),
    ] {
        let point = durations
            .iter()
            .find(|p| {
                let attr = |key: &str| {
                    p["attributes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|a| a["key"] == key)
                        .unwrap()["value"]["stringValue"]
                        .as_str()
                        .unwrap()
                };
                attr("system") == "postgresql"
                    && attr("operation") == operation
                    && attr("result") == result
            })
            .unwrap();
        assert_eq!(point["count"].to_string().trim_matches('"'), count);
    }
}
