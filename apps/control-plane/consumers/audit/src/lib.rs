//! Publish durable audit facts to Cloud Logging before acknowledging Pub/Sub.
use chrono::{DateTime, SecondsFormat, Utc};
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use cp_contracts::events::{BusinessEvent, Fact};
use cp_http::{Client as Http, Config, Credentials};
use cp_pubsub::{Client as PubSub, Delivery, Message};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug)]
pub struct Client {
    http: Http,
    project: String,
}

fn invalid() -> Error {
    Error::new(Kind::Rejected, "invalid audit envelope")
}

fn unconfirmed() -> Error {
    Error::new(Kind::UnknownWrite, "unconfirmed Cloud Logging write")
}

// Only server-issued UUIDs and the versioned fixture's event-N identifiers
// may appear verbatim. Never copy arbitrary strings from a tenant into insertId.
fn event_id(id: &str) -> bool {
    (id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
        || id.strip_prefix("event-").is_some_and(|n| {
            !n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit())
        })
}

fn audit_entry(message: &Message) -> Result<Value, Error> {
    let event = BusinessEvent::decode(&message.data).map_err(|_| invalid())?;
    if event.event_id != message.event_id || !event_id(&event.event_id) {
        return Err(invalid());
    }
    let Fact::Audit { action, outcome } = event.fact else {
        return Err(invalid());
    };
    // These are categorical facts, never free-form command lines or error text.
    if !matches!(
        action.as_str(),
        "create" | "start" | "exec" | "stop" | "delete" | "attach" | "admission"
    ) || !matches!(
        outcome.as_str(),
        "accepted"
            | "rejected"
            | "denied"
            | "started"
            | "failed"
            | "success"
            | "succeeded"
            | "stopped"
            | "timeout"
            | "unknown"
            | "cancelled"
    ) {
        return Err(invalid());
    }
    let millis = event.occurred_at_ms.try_into().map_err(|_| invalid())?;
    let timestamp = DateTime::<Utc>::from_timestamp_millis(millis)
        .filter(|t| t.timestamp() <= 253_402_300_799)
        .ok_or_else(invalid)?;
    Ok(json!({
        "insertId":event.event_id,
        "timestamp":timestamp.to_rfc3339_opts(SecondsFormat::Millis,true),
        "jsonPayload":{
            "version":event.version,
            "kind":"audit",
            "action":action,
            "outcome":outcome,
            "org_sha256":format!("{:x}",Sha256::digest(event.org_id.as_bytes())),
            "operation_sha256":format!("{:x}",Sha256::digest(event.operation_id.as_bytes())),
        }
    }))
}

impl Client {
    /// Reuse a process-owned authenticated HTTP pool for this origin.
    pub fn new(http: Http, project: &str) -> Result<Self, Error> {
        if !(6..=30).contains(&project.len())
            || !project.starts_with(|c: char| c.is_ascii_lowercase())
            || project.ends_with('-')
            || !project
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(Error::new(
                Kind::Permanent,
                "invalid Cloud Logging project ID",
            ));
        }
        Ok(Self {
            http,
            project: project.into(),
        })
    }

    pub fn google(project: &str, config: Config, credentials: Credentials) -> Result<Self, Error> {
        Self::new(
            Http::authenticated("https://logging.googleapis.com", config, credentials)?,
            project,
        )
    }

    /// One event per write. Never regenerate insertId or timestamp on redelivery.
    pub async fn write(&self, message: &Message) -> Result<(), Error> {
        let entry = audit_entry(message)?;
        let body = json!({
            "logName":format!("projects/{}/logs/boxlite-audit", self.project),
            "resource":{"type":"global","labels":{"project_id":self.project}},
            "partialSuccess":false,
            "dryRun":false,
            "entries":[entry],
        });
        let mut response = self
            .http
            .send(
                Method::POST,
                &["v2", "entries:write"],
                &[],
                Some((body.to_string().into(), "application/json")),
                Stage::Http,
            )
            .await?;
        if response.status() != StatusCode::OK {
            return Err(unconfirmed());
        }
        // Drain the *whole* body before settling. An interrupted or unexpected
        // response can follow a successful write and cannot prove non-delivery.
        let mut received = Vec::new();
        while let Some(bytes) = response.chunk().await? {
            if received.len() + bytes.len() > 1024 {
                return Err(unconfirmed());
            }
            received.extend_from_slice(&bytes);
        }
        if !received.is_empty()
            && !matches!(serde_json::from_slice::<Value>(&received),Ok(Value::Object(map)) if map.is_empty())
        {
            return Err(unconfirmed());
        }
        Ok(())
    }

    /// Leave any unconfirmed delivery outstanding. Its broker lease governs
    /// redelivery, including after loss of the downstream response or the ACK.
    pub async fn consume(&self, subscription: &PubSub, delivery: Delivery) -> Result<(), Error> {
        self.write(&delivery.message).await?;
        subscription.ack(delivery).await
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.http.close().await
    }
}
