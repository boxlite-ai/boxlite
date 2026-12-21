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
    #[serde(rename = "box.exec")]
    Exec,
    #[serde(rename = "box.exec.completed")]
    Completed,
    #[serde(rename = "box.stop")]
    Stop,
    #[serde(rename = "box.remove")]
    Remove,
    #[serde(rename = "box.snapshot.create")]
    Snapshot,
    #[serde(rename = "box.clone")]
    Clone,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Trigger {
    Explicit,
    Implicit,
    Requested,
    Exited,
    Shutdown,
    ForceRemove,
    Auto,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_event_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

fn millis<S: Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl Event {
    pub fn new(
        event: Kind,
        success: bool,
        trigger: Option<Trigger>,
        box_ref: Option<Uuid>,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            timestamp: Utc::now(),
            event,
            success,
            box_ref,
            trigger,
            exec_event_id: None,
            duration_ms: None,
            exit_code: None,
        }
    }

    pub fn completed(parent: Uuid, box_ref: Uuid, duration_ms: u64, code: i32) -> Self {
        Self {
            exec_event_id: Some(parent),
            duration_ms: Some(duration_ms),
            exit_code: Some(code),
            ..Self::new(Kind::Completed, code == 0, None, Some(box_ref))
        }
    }
}
