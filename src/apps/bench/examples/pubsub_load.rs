//! Send Pub/Sub batches and check the receipt for each message on loopback.
#![recursion_limit = "512"]
#[path = "support/batch_http.rs"]
mod batch_http;
use batch_http::{BATCH, BatchResult, Probe};
use bytes::Bytes;
use cp_common::error::{Error, Kind};
use cp_http::Client as Http;
use cp_pubsub::{Client as Broker, Message};
use serde_json::{Value, json};

struct Publish(Broker);

impl Probe for Publish {
    fn response(path: &str, _query: &str, bytes: &[u8]) -> Option<(usize, Bytes)> {
        if path != "/v1/projects/cp-local/topics/start:publish" {
            return None;
        }
        let body: Value = serde_json::from_slice(bytes).ok()?;
        let rows = body["messages"].as_array()?;
        if rows.is_empty() || rows.len() > BATCH {
            return None;
        }
        let ids: Option<Vec<_>> = rows
            .iter()
            .map(|row| row["attributes"]["event_id"].as_str())
            .collect();

        Some((
            rows.len(),
            Bytes::from(json!({"messageIds":ids?}).to_string()),
        ))
    }
    async fn send(&self, index: usize) -> Result<BatchResult, Error> {
        let ids = index * BATCH..(index + 1) * BATCH;
        let mut result = BatchResult::default();
        let messages: Vec<_> = ids
            .map(|i| Message {
                event_id: format!("event-{i}"),
                data: format!(r#"{{"operation":"start","id":{i}}}"#).into_bytes(),
            })
            .collect();
        let receipts = self.0.publish("start", &messages).await;
        if receipts.len() != BATCH {
            return Err(Error::new(Kind::UnknownWrite, "missing publish receipt"));
        }
        for (message, receipt) in messages.iter().zip(receipts) {
            match receipt {
                Ok(id) if id == message.event_id => result.ok += 1,
                Ok(_) => result.failed += 1,
                Err(error) => result.record(1, Err(error)),
            }
        }
        Ok(result)
    }
    async fn close(&self) -> Result<(), Error> {
        self.0.close().await
    }
}

#[tokio::main]
async fn main() -> batch_http::Result {
    batch_http::run("pubsub", std::env::args().skip(1), |endpoint, config| {
        Ok(Publish(Broker::new(
            Http::local(endpoint, config)?,
            "cp-local",
            Default::default(),
        )?))
    })
    .await
}

#[test]
fn partial_batches_acknowledge_actual_message_ids_in_order() {
    let body = json!({"messages":[
        {"attributes":{"event_id":"event-3"}},
        {"attributes":{"event_id":"event-1"}}
    ]});
    let (n, reply) = Publish::response(
        "/v1/projects/cp-local/topics/start:publish",
        "",
        body.to_string().as_bytes(),
    )
    .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        serde_json::from_slice::<Value>(&reply).unwrap(),
        json!({"messageIds":["event-3","event-1"]})
    );
}
