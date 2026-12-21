//! Pub/Sub JSON API. Business event IDs survive redelivery. Broker message IDs
//! confirm publication only, and never acknowledge execution or capacity.
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use cp_http::Client as Http;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fmt, time::Duration};

#[derive(Clone, Copy, Debug)]
pub struct Batch {
    pub max_messages: usize,
    pub max_bytes: usize,
    pub max_wait: Duration,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            max_messages: 100,
            max_bytes: 1024 * 1024,
            max_wait: Duration::from_millis(10),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Client {
    http: Http,
    project: String,
    batch: Batch,
}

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

pub struct Delivery {
    pub message: Message,
    subscription: String,
    ack_id: String,
}

impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Published {
    message_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pulled {
    #[serde(default)]
    received_messages: Vec<Received>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Received {
    ack_id: String,
    message: WireMessage,
}

#[derive(Serialize, Deserialize)]
struct WireMessage {
    data: String,
    attributes: Attributes,
}

#[derive(Serialize, Deserialize)]
struct Attributes {
    event_id: String,
}

fn invalid() -> Error {
    Error::new(Kind::Permanent, "invalid Pub/Sub resource or batch")
}

fn resource(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 255
        || !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~+%".contains(&b))
    {
        return Err(invalid());
    }
    Ok(())
}

impl Client {
    pub fn new(http: Http, project: &str, batch: Batch) -> Result<Self, Error> {
        resource(project)?;
        if !(1..=1000).contains(&batch.max_messages)
            || !(1..=10_000_000).contains(&batch.max_bytes)
            || batch.max_wait.is_zero()
        {
            return Err(invalid());
        }
        Ok(Self {
            http,
            project: project.into(),
            batch,
        })
    }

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
                let wire=json!({"data":STANDARD.encode(&message.data),"attributes":{"event_id":message.event_id}}).to_string();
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

    pub async fn pull(&self, subscription: &str) -> Result<Vec<Delivery>, Error> {
        resource(subscription)?;
        let request = json!({"maxMessages":self.batch.max_messages});
        let received: Pulled = self
            .http
            .send(
                Method::POST,
                &[
                    "v1",
                    "projects",
                    &self.project,
                    "subscriptions",
                    &format!("{subscription}:pull"),
                ],
                &[],
                Some((request.to_string().into(), "application/json")),
                Stage::Pull,
            )
            .await?
            .json()
            .await?;
        if received.received_messages.len() > self.batch.max_messages {
            return Err(invalid());
        }
        received
            .received_messages
            .into_iter()
            .map(|received| {
                let event_id = received.message.attributes.event_id;
                if event_id.is_empty() || received.ack_id.is_empty() {
                    return Err(invalid());
                }
                Ok(Delivery {
                    subscription: subscription.into(),
                    ack_id: received.ack_id,
                    message: Message {
                        event_id,
                        data: STANDARD
                            .decode(received.message.data)
                            .map_err(|_| invalid())?,
                    },
                })
            })
            .collect()
    }

    /// Acknowledge only after a consumer has durably applied the event.
    pub async fn ack(&self, delivery: Delivery) -> Result<(), Error> {
        self.settle(delivery, true).await
    }

    /// Request redelivery without waiting for the current lease to expire.
    pub async fn retry(&self, delivery: Delivery) -> Result<(), Error> {
        self.settle(delivery, false).await
    }

    async fn settle(&self, delivery: Delivery, success: bool) -> Result<(), Error> {
        let (action, body) = if success {
            ("acknowledge", json!({"ackIds":[delivery.ack_id]}))
        } else {
            (
                "modifyAckDeadline",
                json!({"ackIds":[delivery.ack_id],"ackDeadlineSeconds":0}),
            )
        };
        let target = format!("{}:{action}", delivery.subscription);
        let _: serde_json::Value = self
            .http
            .send(
                Method::POST,
                &["v1", "projects", &self.project, "subscriptions", &target],
                &[],
                Some((body.to_string().into(), "application/json")),
                Stage::Pull,
            )
            .await?
            .json()
            .await?;
        Ok(())
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.http.close().await
    }
}
