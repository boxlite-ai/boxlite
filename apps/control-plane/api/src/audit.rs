//! API audit facts. A broker receipt ends publication for this fact only.
use cp_common::error::{Error, Kind};
use cp_contracts::events::{BusinessEvent, Fact};
use cp_pubsub::{Client, Message};
use std::fmt;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Admission,
    Create,
    Start,
    Stop,
    Delete,
    Exec,
    Attach,
}

#[derive(Clone, Copy, Debug)]
pub enum Outcome {
    Accepted,
    Denied,
    Rejected,
    Succeeded,
    Failed,
    Timeout,
    Cancelled,
    Unknown,
}

/// Retain this value across failed or cancelled publication attempts. Only
/// identifiers and categorical facts belong here. Never pass a request body.
#[must_use = "retain this audit event until publication is confirmed"]
pub struct PendingAudit {
    topic: String,
    message: Message,
    receipt: Option<String>,
}

impl fmt::Debug for PendingAudit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingAudit")
            .field("confirmed", &self.receipt.is_some())
            .finish_non_exhaustive()
    }
}

impl PendingAudit {
    pub fn new(
        topic: &str,
        org_id: &str,
        operation_id: &str,
        action: Action,
        outcome: Outcome,
    ) -> Result<Self, Error> {
        if [topic, org_id, operation_id]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err(Error::new(Kind::Rejected, "missing audit identity"));
        }
        let action = match action {
            Action::Admission => "admission",
            Action::Create => "create",
            Action::Start => "start",
            Action::Stop => "stop",
            Action::Delete => "delete",
            Action::Exec => "exec",
            Action::Attach => "attach",
        };
        let outcome = match outcome {
            Outcome::Accepted => "accepted",
            Outcome::Denied => "denied",
            Outcome::Rejected => "rejected",
            Outcome::Succeeded => "succeeded",
            Outcome::Failed => "failed",
            Outcome::Timeout => "timeout",
            Outcome::Cancelled => "cancelled",
            Outcome::Unknown => "unknown",
        };
        let event = BusinessEvent {
            version: 1,
            event_id: Uuid::new_v4().to_string(),
            org_id: org_id.into(),
            operation_id: operation_id.into(),
            occurred_at_ms: chrono::Utc::now().timestamp_millis() as u64,
            fact: Fact::Audit {
                action: action.into(),
                outcome: outcome.into(),
            },
        };
        let data = serde_json::to_vec(&event)
            .map_err(|_| Error::new(Kind::Permanent, "encode audit event"))?;
        Ok(Self {
            topic: topic.into(),
            message: Message {
                event_id: event.event_id,
                data,
            },
            receipt: None,
        })
    }

    pub fn event_id(&self) -> &str {
        &self.message.event_id
    }

    pub fn receipt(&self) -> Option<&str> {
        self.receipt.as_deref()
    }

    /// Attempt publication once. Cancellation or an ambiguous write retains
    /// the exact encoded envelope and leaves the receipt unset.
    pub async fn publish(&mut self, broker: &Client) -> Result<(), Error> {
        if self.receipt.is_none() {
            let result = broker
                .publish(&self.topic, std::slice::from_ref(&self.message))
                .await
                .pop()
                .ok_or_else(|| Error::new(Kind::UnknownWrite, "missing audit receipt"))??;
            self.receipt = Some(result);
        }
        Ok(())
    }
}
