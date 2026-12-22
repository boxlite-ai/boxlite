//! Write individual synthetic audit events and reject duplicate insert IDs on loopback.
#![recursion_limit = "512"]
#[path = "support/single_request.rs"]
mod single_request;
use cp_common::error::{Error, Kind};
use cp_contracts::events::{BusinessEvent, Fact};
use cp_http::Client as Http;
use cp_pubsub::Message;
use hyper::{Method, http::request::Parts};
use serde_json::Value;
use single_request::Operation;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

struct Audit {
    client: cp_audit::Client,
    seen: Vec<AtomicBool>,
}

impl Operation for Audit {
    const MODE: &'static str = "audit";
    fn new(http: Http, items: usize) -> single_request::Result<Self> {
        Ok(Self {
            client: cp_audit::Client::new(http, "cp-local")?,
            seen: (0..items).map(|_| AtomicBool::new(false)).collect(),
        })
    }

    fn check(&self, parts: &Parts, bytes: &[u8]) -> Option<&'static [u8]> {
        check_entry(&self.seen, parts, bytes)
    }

    async fn send(&self, index: usize) -> Result<(), Error> {
        let event = BusinessEvent {
            version: 1,
            event_id: format!("event-{}", index + 1),
            org_id: format!("org-{}", index % 1000),
            operation_id: format!("op-{}", index + 1),
            occurred_at_ms: 1_785_542_400_000 + index as u64,
            fact: Fact::Audit {
                action: "admission".into(),
                outcome: "accepted".into(),
            },
        };
        let data = serde_json::to_vec(&event)
            .map_err(|_| Error::new(Kind::Permanent, "audit encoding"))?;
        self.client
            .write(&Message {
                event_id: event.event_id,
                data,
            })
            .await
    }

    async fn close(&self) -> Result<(), Error> {
        self.client.close().await
    }
}

fn check_entry(seen: &[AtomicBool], parts: &Parts, bytes: &[u8]) -> Option<&'static [u8]> {
    if parts.method != Method::POST || parts.uri.path() != "/v2/entries:write" {
        return None;
    }
    let doc: Value = serde_json::from_slice(bytes).ok()?;
    let entries = doc["entries"].as_array()?;
    if entries.len() != 1
        || doc["partialSuccess"] != false
        || doc["dryRun"] != false
        || doc["logName"] != "projects/cp-local/logs/boxlite-audit"
    {
        return None;
    }
    let entry = &entries[0];
    let data = &entry["jsonPayload"];
    if data["kind"] != "audit"
        || data["action"] != "admission"
        || data["outcome"] != "accepted"
        || data["operation_sha256"].as_str()?.len() != 64
        || data["org_sha256"].as_str()?.len() != 64
    {
        return None;
    }
    let index = entry["insertId"]
        .as_str()?
        .strip_prefix("event-")?
        .parse::<usize>()
        .ok()?
        .checked_sub(1)?;
    if seen.get(index)?.swap(true, Relaxed) {
        return None;
    }
    Some(b"{}")
}

#[tokio::main]
async fn main() -> single_request::Result<()> {
    single_request::run::<Audit>().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Request;
    use serde_json::json;

    #[test]
    fn audit_recorder_rejects_duplicate_insert_ids() {
        let seen = [AtomicBool::new(false)];
        let (parts, _) = Request::post("/v2/entries:write")
            .header("authorization", "Bearer synthetic")
            .body(())
            .unwrap()
            .into_parts();
        let body = json!({
            "logName":"projects/cp-local/logs/boxlite-audit", "partialSuccess":false,"dryRun":false,
            "entries":[{"insertId":"event-1","jsonPayload":{
                "kind":"audit","action":"admission","outcome":"accepted",
                "operation_sha256":"a".repeat(64),"org_sha256":"b".repeat(64)
            }}]
        })
        .to_string();
        assert!(check_entry(&seen, &parts, body.as_bytes()).is_some());
        assert!(check_entry(&seen, &parts, body.as_bytes()).is_none());
    }
}
