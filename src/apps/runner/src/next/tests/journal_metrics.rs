use super::tracing_export::recorder;
use super::*;
use cp_common::telemetry::{Service, Telemetry, client::ClientMetrics};

#[tokio::test]
async fn journal_records_success_and_rollback_at_commit() {
    let mut receiver = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let (tel, export) = Telemetry::init_with_interval(
        Service::Runner,
        &receiver.url,
        0,
        8,
        Duration::from_secs(60),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let mut settings = cfg(&dir);
    settings.rpc.metrics = ClientMetrics::new(tel.meter());
    let db = store::Store::open(&settings, true).await.unwrap();
    db.run(false, |_| Ok(())).await.unwrap();
    assert!(
        db.run::<()>(false, |_| Err(rusqlite::Error::InvalidQuery))
            .await
            .is_err()
    );
    export.shutdown(Duration::from_secs(3)).await.unwrap();
    let batch: serde_json::Value = serde_json::from_slice(receiver.next().await.1.body()).unwrap();
    let metrics = batch["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .unwrap();
    let metric = |name: &str| metrics.iter().find(|m| m["name"] == name).unwrap();
    assert_eq!(
        metric("cp.db.sqlite.batch_size")["histogram"]["dataPoints"][0]["sum"],
        2.
    );
    let points = metric("cp.db.duration")["histogram"]["dataPoints"]
        .as_array()
        .unwrap();
    assert_eq!(points.len(), 2);
    for result in ["ok", "error"] {
        let p = points
            .iter()
            .find(|p| {
                p["attributes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["key"] == "result" && a["value"]["stringValue"] == result)
            })
            .unwrap();
        assert_eq!(p["count"].to_string().trim_matches('"'), "1");
    }
}
