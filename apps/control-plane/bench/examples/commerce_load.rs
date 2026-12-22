//! Publish synthetic usage events or allocation snapshots on loopback.
#![recursion_limit = "512"]
#[path = "support/batch_http.rs"]
mod batch_http;
use batch_http::{BATCH, BatchResult, Probe};
use bytes::Bytes;
use cp_api::commerce::{Allocation, ClosedPeriod, Commerce};
use cp_common::error::Error;
use serde_json::Value;
use std::sync::Arc;

const BASE: i64 = 1_785_542_400_000;
fn allocation(i: usize) -> Allocation {
    Allocation {
        organization_id: format!("org-{}", i % 1000),
        box_id: format!("box-{i}"),
        region: "us-east5".into(),
        start_at_ms: BASE,
        cpu: 2.0,
        gpu: 0.0,
        mem: 4.0,
        disk: 10.0,
    }
}

enum Publish {
    Usage(Commerce),
    Snapshot(Commerce),
}

impl Probe for Publish {
    fn response(path: &str, _: &str, bytes: &[u8]) -> Option<(usize, Bytes)> {
        let key = match path {
            "/internal/usage-events" => "events",
            "/internal/allocation-snapshot" => "allocations",
            _ => return None,
        };
        let body: Value = serde_json::from_slice(bytes).ok()?;
        let n = body[key].as_array()?.len();
        (n == BATCH).then_some((n, Bytes::from_static(b"{}")))
    }

    async fn send(&self, index: usize) -> Result<BatchResult, Error> {
        let ids = index * BATCH..(index + 1) * BATCH;
        match self {
            Self::Usage(client) => {
                let periods: Vec<_> = ids
                    .map(|i| ClosedPeriod {
                        allocation: allocation(i),
                        end_at_ms: BASE + 60_000,
                    })
                    .collect();
                client.publish_usage(&periods).await?;
            }
            Self::Snapshot(client) => {
                // Each synthetic document is a complete 100-row snapshot.
                let open: Vec<_> = ids.map(allocation).collect();
                client
                    .publish_snapshot(BASE + 60_000 + index as i64, &open)
                    .await?;
            }
        }
        Ok(BatchResult {
            ok: BATCH,
            ..Default::default()
        })
    }
    async fn close(&self) -> Result<(), Error> {
        match self {
            Self::Usage(client) | Self::Snapshot(client) => client.close().await,
        }
    }
}

#[tokio::main]
async fn main() -> batch_http::Result {
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or("expected usage or snapshot")?;
    let publish = match mode.as_str() {
        "usage" => Publish::Usage,
        "snapshot" => Publish::Snapshot,
        _ => return Err("expected usage or snapshot".into()),
    };
    batch_http::run(&mode, args, |endpoint, config| {
        Ok(publish(Commerce::new(
            endpoint,
            endpoint,
            Arc::new(|| Ok("synthetic".into())),
            config,
        )?))
    })
    .await
}

#[test]
fn snapshot_and_usage_require_their_own_rows() {
    let body = serde_json::json!({"allocations": vec![0; BATCH]}).to_string();
    let snapshot = Publish::response("/internal/allocation-snapshot", "", body.as_bytes());
    assert_eq!(snapshot.unwrap().0, BATCH);
    assert!(Publish::response("/internal/usage-events", "", body.as_bytes()).is_none());
}
