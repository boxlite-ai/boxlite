//! Versioned Pub/Sub envelopes. Redeliver the same encoded envelope and event ID.
use crate::types::Resources;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BusinessEvent {
    pub version: u32,
    pub event_id: String,
    pub org_id: String,
    pub operation_id: String,
    pub occurred_at_ms: u64,
    pub fact: Fact,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fact {
    Audit {
        action: String,
        outcome: String,
    },
    Usage {
        instance_id: String,
        run_epoch: u64,
        resources: Resources,
        duration_ms: u64,
    },
    Billing {
        instance_id: String,
        run_epoch: u64,
        usage_event_id: String,
    },
}
impl BusinessEvent {
    pub fn decode(raw: &[u8]) -> Result<Self, &'static str> {
        let e: Self = serde_json::from_slice(raw).map_err(|_| "malformed event")?;
        if e.version != 1
            || e.event_id.is_empty()
            || e.org_id.is_empty()
            || e.operation_id.is_empty()
        {
            return Err("unsupported or incomplete event");
        }
        match &e.fact {
            Fact::Audit { action, outcome } if action.is_empty() || outcome.is_empty() => {
                Err("missing audit fact")
            }
            Fact::Usage {
                instance_id,
                run_epoch,
                ..
            }
            | Fact::Billing {
                instance_id,
                run_epoch,
                ..
            } if instance_id.is_empty() || *run_epoch == 0 => Err("missing execution identity"),
            Fact::Billing { usage_event_id, .. } if usage_event_id.is_empty() => {
                Err("missing usage reference")
            }
            _ => Ok(e),
        }
    }
}
