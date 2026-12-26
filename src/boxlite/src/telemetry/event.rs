//! The wire allowlist. No operation accepts command text, names or diagnostics.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Kind {
    #[serde(rename = "box.create")]
    Create,
    #[serde(rename = "box.start")]
    Start,
    #[serde(rename = "box.stop")]
    Stop,
    #[serde(rename = "box.remove")]
    Remove,
    #[serde(rename = "box.snapshot.create")]
    Snapshot,
    #[serde(rename = "box.checkpoint.create")]
    Checkpoint,
    #[serde(rename = "box.clone")]
    Clone,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Event {
    pub event_id: Uuid,
    pub event: Kind,
    #[serde(serialize_with = "millis")]
    pub timestamp: DateTime<Utc>,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub box_ref: Option<Uuid>,
}

fn millis<S: Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl Event {
    pub fn new(event: Kind, box_ref: Uuid, timestamp: DateTime<Utc>) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            timestamp,
            event,
            success: true,
            box_ref: Some(box_ref),
        }
    }
}
