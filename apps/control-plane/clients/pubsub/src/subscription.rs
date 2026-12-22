use crate::{
    Message,
    client::{Client, invalid, resource},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_common::{error::Error, telemetry::Stage};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt;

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

impl Client {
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
}
