//! Time JSON arrays sent through cp_http to an in-process receiver.
#![recursion_limit = "512"]
#[path = "support/batch_http.rs"]
mod batch_http;
use batch_http::{BATCH, BatchResult, Probe};
use bytes::Bytes;
use cp_common::{error::Error, telemetry::Stage};
use cp_http::Client;
use reqwest::Method;
use serde_json::{Value, json};

struct Post(Client);

impl Probe for Post {
    fn response(path: &str, _query: &str, bytes: &[u8]) -> Option<(usize, Bytes)> {
        if path != "/load" {
            return None;
        }
        let body: Value = serde_json::from_slice(bytes).ok()?;
        let n = body["items"].as_array()?.len();
        (n == BATCH).then_some((n, Bytes::from_static(b"{}")))
    }
    async fn send(&self, index: usize) -> Result<BatchResult, Error> {
        let ids = index * BATCH..(index + 1) * BATCH;
        let rows: Vec<_> = ids.map(|i| json!({"id":i,"operation":"start"})).collect();
        let body = json!({"items":rows}).to_string();
        let _: Value = self
            .0
            .send(
                Method::POST,
                &["load"],
                &[],
                Some((body.into(), "application/json")),
                Stage::Http,
            )
            .await?
            .json()
            .await?;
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
    batch_http::run("http", std::env::args().skip(1), |endpoint, config| {
        Ok(Post(Client::local(endpoint, config)?))
    })
    .await
}

#[test]
fn receiver_requires_exactly_one_full_batch() {
    let payload = |n| json!({"items": vec![0; n]}).to_string();
    for n in [0, BATCH - 1, BATCH + 1] {
        assert!(Post::response("/load", "", payload(n).as_bytes()).is_none());
    }
    assert_eq!(
        Post::response("/load", "", payload(BATCH).as_bytes())
            .unwrap()
            .0,
        BATCH
    );
}
