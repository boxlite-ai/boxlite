//! Uses an isolated, official Cloud Pub/Sub emulator. No ADC or project lookup.
use cp_common::telemetry::Stage;
use cp_http::{Client as Http, Config};
use cp_pubsub::{Batch, Client, Delivery, Message};
use reqwest::Method;
use std::time::Duration;
use uuid::Uuid;

async fn pull(client: &Client, subscription: &str) -> Delivery {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(event) = client.pull(subscription).await.unwrap().pop() {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("emulator redelivery deadline")
}

#[tokio::test]
#[ignore = "requires isolated official Cloud Pub/Sub emulator"]
async fn redelivers_until_consumer_ack() {
    let host = std::env::var("PUBSUB_EMULATOR_HOST").expect("missing PUBSUB_EMULATOR_HOST");
    let http = Http::local(&format!("http://{host}"), Config::default()).unwrap();
    let project = "cp-local";
    let unique = Uuid::new_v4().simple().to_string();
    let topic = format!("topic-{unique}");
    let subscription = format!("sub-{unique}");
    let topic_path = ["v1", "projects", project, "topics", &topic];
    let sub_path = ["v1", "projects", project, "subscriptions", &subscription];
    let create = serde_json::json!({"topic":format!("projects/{project}/topics/{topic}"),"ackDeadlineSeconds":10});
    for (path, body) in [
        (&topic_path, "{}".to_string()),
        (&sub_path, create.to_string()),
    ] {
        let _: serde_json::Value = http
            .send(
                Method::PUT,
                path,
                &[],
                Some((body.into(), "application/json")),
                Stage::Http,
            )
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    }
    let client = Client::new(http.clone(), project, Batch::default()).unwrap();
    let receipts = client
        .publish(
            &topic,
            &[Message {
                event_id: unique.clone(),
                data: b"event".to_vec(),
            }],
        )
        .await;
    assert!(receipts[0].is_ok(), "{receipts:?}");
    let item = pull(&client, &subscription).await;
    assert_eq!(item.message.event_id, unique);
    client.retry(item).await.unwrap();
    let repeated = pull(&client, &subscription).await;
    assert_eq!(repeated.message.event_id, unique);
    assert_eq!(repeated.message.data, b"event");
    client.ack(repeated).await.unwrap();
    for path in [&sub_path, &topic_path] {
        http.send(Method::DELETE, path, &[], None, Stage::Http)
            .await
            .unwrap();
    }
    client.close().await.unwrap();
}
