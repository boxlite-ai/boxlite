//! Check batched ClickHouse log reads against synthetic loopback rows.
#![recursion_limit = "512"]
#[path = "support/batch_http.rs"]
mod batch_http;
use batch_http::{BATCH, BatchResult, Probe};
use bytes::Bytes;
use cp_api::clickhouse::Client;
use cp_common::error::{Error, Kind};
use std::sync::Arc;

struct Query(Client);

impl Probe for Query {
    fn response(path: &str, query: &str, _bytes: &[u8]) -> Option<(usize, Bytes)> {
        if path != "/" {
            return None;
        }
        let params: std::collections::HashMap<_, _> =
            url::form_urlencoded::parse(query.as_bytes()).collect();
        let trace = params.get("param_trace")?;
        if &**params.get("param_rows")? != "100" || trace.len() != 32 {
            return None;
        }
        let line = format!(
            r#"{{"trace_id":"{trace}","span_id":"0000000000000001","service":"cp-api","severity":"INFO","body":"ok"}}"#
        );
        Some((BATCH, Bytes::from((line + "\n").repeat(BATCH))))
    }
    async fn send(&self, index: usize) -> Result<BatchResult, Error> {
        let trace = format!("{:032x}", index + 1);
        let rows = self.0.logs(&trace, BATCH as u32).await?;
        if rows.len() != BATCH || rows.iter().any(|r| r.trace_id != trace) {
            return Err(Error::new(Kind::Permanent, "invalid test rows"));
        }
        Ok(BatchResult {
            ok: BATCH,
            ..Default::default()
        })
    }
    async fn close(&self) -> Result<(), Error> {
        self.0.close().await
    }
}

#[tokio::main]
async fn main() -> batch_http::Result {
    batch_http::run(
        "clickhouse",
        std::env::args().skip(1),
        |endpoint, config| {
            Ok(Query(Client::new(
                endpoint,
                "otel",
                config,
                1024 * 1024,
                Arc::new(|| Some(("local".into(), "synthetic".into()))),
            )?))
        },
    )
    .await
}

#[test]
fn response_contains_one_batch_for_the_requested_trace() {
    let trace = "0123456789abcdef0123456789abcdef";
    let query = format!("param_rows={BATCH}&param_trace={trace}");
    let (n, response) = Query::response("/", &query, b"").unwrap();
    assert_eq!(n, BATCH);
    let mut rows = serde_json::Deserializer::from_slice(&response).into_iter::<serde_json::Value>();
    for _ in 0..BATCH {
        assert_eq!(rows.next().unwrap().unwrap()["trace_id"], trace);
    }
    assert!(rows.next().is_none());
}
