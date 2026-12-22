use crate::client::{Client, invalid, resource};
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use std::fmt;

pub struct Message {
    pub event_id: String,
    pub data: Vec<u8>,
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("size", &self.data.len())
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Published {
    message_ids: Vec<String>,
}

impl Client {
    async fn publish_batch(
        &self,
        topic: &str,
        payload: Vec<u8>,
        count: usize,
    ) -> Result<Vec<String>, Error> {
        let reply: Published = self
            .http
            .send(
                Method::POST,
                &[
                    "v1",
                    "projects",
                    &self.project,
                    "topics",
                    &format!("{topic}:publish"),
                ],
                &[],
                Some((payload.into(), "application/json")),
                Stage::Publish,
            )
            .await?
            .json()
            .await?;
        if reply.message_ids.len() != count || reply.message_ids.iter().any(String::is_empty) {
            return Err(Error::new(
                Kind::UnknownWrite,
                "incomplete publish confirmation",
            ));
        }
        Ok(reply.message_ids)
    }

    /// Return a receipt per input, in order. Never mark an unconfirmed batch
    /// successful. The caller persists each event until its own receipt arrives.
    pub async fn publish(&self, topic: &str, messages: &[Message]) -> Vec<Result<String, Error>> {
        let mut results = Vec::with_capacity(messages.len());
        let mut cursor = 0;
        if resource(topic).is_err() {
            return messages.iter().map(|_| Err(invalid())).collect();
        }
        while cursor < messages.len() {
            let mut body = br#"{"messages":["#.to_vec();
            let mut count = 0;
            let start = std::time::Instant::now();
            for message in messages[cursor..].iter().take(self.batch.max_messages) {
                if message.event_id.is_empty()
                    || message.data.is_empty()
                    || message.event_id.len() > 1024
                    || message.data.len() > self.batch.max_bytes
                {
                    break;
                }
                let wire = json!({
                    "data": STANDARD.encode(&message.data),
                    "attributes": {"event_id": message.event_id}
                })
                .to_string();
                if body.len() + wire.len() + usize::from(count > 0) + 2 > self.batch.max_bytes {
                    break;
                }
                if count > 0 {
                    body.push(b',');
                }
                body.extend_from_slice(wire.as_bytes());
                count += 1;
                if start.elapsed() >= self.batch.max_wait {
                    break;
                }
            }
            if count == 0 {
                results.push(Err(invalid()));
                cursor += 1;
                continue;
            }
            body.extend_from_slice(b"]}");
            match self.publish_batch(topic, body, count).await {
                Ok(ids) => results.extend(ids.into_iter().map(Ok)),
                Err(e) => {
                    let kind = e.kind();
                    results.push(Err(e));
                    results.extend(
                        (1..count).map(|_| Err(Error::new(kind, "unconfirmed Pub/Sub batch"))),
                    );
                }
            }
            cursor += count;
        }
        results
    }
}
