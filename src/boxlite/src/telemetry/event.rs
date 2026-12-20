//! The wire allowlist. No operation accepts command text, names or diagnostics.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

use super::Sdk;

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Context {
    pub installation_id: Uuid,
    version: String,
    sdk: Sdk,
    os: String,
    arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wsl2: Option<bool>,
}

impl Context {
    pub fn current(installation_id: Uuid, sdk: Sdk) -> Self {
        let os = match std::env::consts::OS {
            os @ ("macos" | "linux" | "windows") => os,
            _ => "unknown",
        };
        let arch = match std::env::consts::ARCH {
            arch @ ("aarch64" | "x86_64") => arch,
            _ => "unknown",
        };
        let timezone = iana_time_zone::get_timezone().ok().filter(|tz| {
            !tz.is_empty()
                && tz.len() <= 128
                && !tz.starts_with('/')
                && tz
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-/.".contains(&b))
        });
        let wsl2 = cfg!(target_os = "linux")
            && std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .is_ok_and(|release| release.to_ascii_lowercase().contains("wsl2"));
        Self {
            installation_id,
            version: env!("CARGO_PKG_VERSION").into(),
            sdk,
            os: os.into(),
            arch: arch.into(),
            timezone,
            wsl2: wsl2.then_some(true),
        }
    }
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

#[derive(Serialize)]
pub(super) struct Payload<'a> {
    #[serde(flatten)]
    pub context: &'a Context,
    pub events: Vec<&'a Event>,
}

pub(super) fn preview() -> serde_json::Result<String> {
    let context = Context {
        installation_id: Uuid::from_u128(0x47c1fc6bb9264b49b0678e02da9adc9a),
        version: env!("CARGO_PKG_VERSION").into(),
        sdk: Sdk::Cli,
        os: "linux".into(),
        arch: "aarch64".into(),
        timezone: Some("Etc/UTC".into()),
        wsl2: None,
    };
    let event = Event {
        event_id: Uuid::from_u128(0x246becb94c1844f2838062ea5ce049f5),
        event: Kind::Start,
        timestamp: DateTime::UNIX_EPOCH,
        success: true,
        box_ref: Some(Uuid::from_u128(0xdc5fe96dce644c0cb262b1c30914f3e0)),
        trigger: Some(Trigger::Explicit),
        exec_event_id: None,
        duration_ms: None,
        exit_code: None,
    };
    serde_json::to_string_pretty(&Payload {
        context: &context,
        events: vec![&event],
    })
}
