//! Check batched ClickHouse log reads against synthetic loopback rows.
#![recursion_limit = "512"]
#[path = "support/batch_http.rs"]
mod batch_http;
use batch_http::{BATCH, BatchResult, Probe};
use bytes::Bytes;
use clickhouse::Client;
use cp_common::error::{Error, Kind};
use std::time::Duration;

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
        if !trace.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        // RowBinary strings carry a one-byte length for each of these short fields.
        let mut row = Vec::new();
        for field in [trace.as_ref(), "0000000000000001", "cp-api", "INFO", "ok"] {
            row.push(field.len() as u8);
            row.extend_from_slice(field.as_bytes());
        }
        Some((BATCH, Bytes::from(row.repeat(BATCH))))
    }
    async fn send(&self, index: usize) -> Result<BatchResult, Error> {
        let trace = format!("{:032x}", index + 1);
        let query = self
            .0
            .query(
                "SELECT TraceId, SpanId, ServiceName, SeverityText, Body FROM otel_logs
             WHERE TraceId={trace:String} LIMIT {rows:UInt32}",
            )
            .param("trace", &trace)
            .param("rows", BATCH as u32);
        let rows = tokio::time::timeout(
            Duration::from_secs(5),
            query.fetch_all::<(String, String, String, String, String)>(),
        )
        .await
        .map_err(|_| Error::new(Kind::RetryableRead, "query timed out"))?
        .map_err(|_| Error::new(Kind::RetryableRead, "query failed"))?;
        if rows.len() != BATCH || rows.iter().any(|r| r.0 != trace || r.4 != "ok") {
            return Err(Error::new(Kind::Permanent, "invalid test rows"));
        }
        Ok(BatchResult {
            ok: BATCH,
            ..Default::default()
        })
    }
    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }
}

#[tokio::main]
async fn main() -> batch_http::Result {
    batch_http::run("clickhouse", std::env::args().skip(1), |endpoint, _| {
        Ok(Query(
            Client::default().with_url(endpoint).with_database("otel"),
        ))
    })
    .await
}

#[test]
fn response_contains_one_batch_for_the_requested_trace() {
    let trace = "0123456789abcdef0123456789abcdef";
    let query = format!("param_rows={BATCH}&param_trace={trace}");
    let (n, response) = Query::response("/", &query, b"").unwrap();
    assert_eq!(n, BATCH);
    assert_eq!(response.len(), BATCH * (32 + 16 + 6 + 4 + 2 + 5));
    assert!(
        response
            .chunks_exact(response.len() / n)
            .all(|row| &row[1..33] == trace.as_bytes())
    );
    assert!(Query::response("/", "param_trace=bad", b"").is_none());
}
