//! BoxLite REST client (mechanics absorbed from b2000 api.rs).
//!
//! - Bearer auth (token read from the environment variable named in config;
//!   never written to disk or logs);
//! - connection pooling over HTTP/2: TLS negotiates h2 via ALPN and the pool
//!   multiplexes concurrent ops on shared connections, so a burst pays its
//!   handshakes once instead of once per in-flight request (the e2e TTI
//!   transport lesson, boxlite #4120);
//! - every call measures latency and captures the `X-Request-Id` response
//!   header as trace_id;
//! - the `{prefix}` routing slot is discovered via `path_prefix` from
//!   `GET /v1/me` (openapi contract).
//!
//! Two failure classes: `TransportFailure` (could not connect / timed out;
//! maps to error_kind connect/timeout/transport) and non-2xx HTTP (an
//! **expected measurement outcome**, returned as Outcome{ok:false} so the
//! suite records an event and counts it). v1 does no blind retries.

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value as Json, json};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Protocol the pool negotiated, as the startup line prints it.
fn protocol_label(version: reqwest::Version) -> &'static str {
    match version {
        reqwest::Version::HTTP_2 => "HTTP/2",
        reqwest::Version::HTTP_3 => "HTTP/3",
        reqwest::Version::HTTP_11 => "HTTP/1.1",
        reqwest::Version::HTTP_10 => "HTTP/1.0",
        _ => "unknown",
    }
}

pub struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
    /// Routing slot discovered by `GET /v1/me`; None means the deployment has
    /// no `{prefix}` segment.
    pub prefix: Option<String>,
    /// Protocol the pool negotiated on its first call (the `GET /v1/me`
    /// connect): "HTTP/2" means the h2 pool engaged; anything else means the
    /// server offered no h2 and ops fall back to one connection per
    /// in-flight request.
    transport: OnceLock<&'static str>,
}

/// Full result of one call (both 2xx and non-2xx land here).
pub struct Outcome {
    pub ok: bool,
    pub status: u16,
    pub latency_ms: u64,
    pub trace_id: Option<String>,
    pub body: Json,
}

/// Transport-level failure (no HTTP response received).
#[derive(Debug, Clone)]
pub struct TransportFailure {
    pub kind: &'static str, // connect | timeout | transport
    pub message: String,
}

impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "transport failure ({}): {}", self.kind, self.message)
    }
}

impl std::error::Error for TransportFailure {}

pub fn error_kind_http(status: u16) -> &'static str {
    match status {
        429 => "rate_limited",
        409 => "conflict",
        s if (500..600).contains(&s) => "http_5xx",
        _ => "http_4xx",
    }
}

fn classify_transport(e: &reqwest::Error) -> &'static str {
    if e.is_connect() {
        "connect"
    } else if e.is_timeout() {
        "timeout"
    } else {
        "transport"
    }
}

impl Api {
    pub async fn connect(base_url: &str, api_key_env: &str) -> Result<Api> {
        let token = std::env::var(api_key_env.trim()).map_err(|_| {
            anyhow!("environment variable {api_key_env} is not set (BoxLite API key)")
        })?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // 180s: cold image pulls can hold a create for minutes; shorter
            // calls pass well under it.
            .timeout(Duration::from_secs(180))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .build()
            .context("failed to build HTTP client")?;
        Ok(Api {
            http,
            base: base_url.trim().trim_end_matches('/').to_string(),
            token,
            prefix: None,
            transport: OnceLock::new(),
        })
    }

    /// Protocol the pool negotiated on its first call, e.g. "HTTP/2"; the
    /// startup line uses it to prove the h2 pool actually engaged.
    pub fn transport(&self) -> &'static str {
        self.transport.get().copied().unwrap_or("unknown")
    }

    /// `GET /v1/me`: validates the credential and discovers `{prefix}`.
    pub async fn discover_prefix(&mut self) -> Result<()> {
        let out = self.call("me", reqwest::Method::GET, &[], None).await?;
        if !out.ok {
            return Err(anyhow!(
                "GET /v1/me returned {} (invalid credential or service unavailable)",
                out.status
            ));
        }
        self.prefix = out
            .body
            .get("path_prefix")
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        Ok(())
    }

    /// Builds the `{prefix}`-prefixed path; `rest` looks like `boxes` or
    /// `boxes/{id}/start`.
    fn boxed(&self, rest: &str) -> String {
        match &self.prefix {
            Some(p) => format!("{p}/{rest}"),
            None => rest.to_string(),
        }
    }

    async fn call(
        &self,
        path_after_v1: &str,
        method: reqwest::Method,
        query: &[(&str, String)],
        body: Option<&Json>,
    ) -> Result<Outcome, TransportFailure> {
        let url = format!("{}/v1/{path_after_v1}", self.base);
        let mut req = self.http.request(method, &url).bearer_auth(&self.token);
        for (k, v) in query {
            if !v.is_empty() {
                req = req.query(&[(k, v)]);
            }
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let started = Instant::now();
        let resp = req.send().await.map_err(|e| TransportFailure {
            kind: classify_transport(&e),
            message: format!("{e}"),
        })?;
        let _ = self.transport.set(protocol_label(resp.version()));
        let status = resp.status().as_u16();
        let trace_id = resp
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body = resp.json::<Json>().await.unwrap_or(Json::Null);
        Ok(Outcome {
            ok: (200..300).contains(&status),
            status,
            latency_ms: started.elapsed().as_millis() as u64,
            trace_id,
            body,
        })
    }

    fn query_pairs<'a>(
        base: &'a [(&'a str, String)],
        extra: Vec<(&'a str, String)>,
    ) -> Vec<(&'a str, String)> {
        let mut v = base.to_vec();
        v.extend(extra);
        v
    }

    /// Sync exec inside a box (POST boxes/{id}/exec). The response body
    /// carries exit_code / stdout / stderr.
    pub async fn exec(
        &self,
        box_id: &str,
        command: &str,
        args: &[&str],
    ) -> Result<Outcome, TransportFailure> {
        let body = json!({"command": command, "args": args, "sync": true});
        self.call(
            &self.boxed(&format!("boxes/{box_id}/exec")),
            reqwest::Method::POST,
            &[],
            Some(&body),
        )
        .await
    }

    /// Fire-and-forget exec (sync = false): the box starts the command and
    /// the response carries an execution id instead of a result. Used for
    /// long-lived residue processes (sleep / listeners).
    pub async fn exec_async(
        &self,
        box_id: &str,
        command: &str,
        args: &[&str],
    ) -> Result<Outcome, TransportFailure> {
        let body = json!({"command": command, "args": args, "sync": false});
        self.call(
            &self.boxed(&format!("boxes/{box_id}/exec")),
            reqwest::Method::POST,
            &[],
            Some(&body),
        )
        .await
    }

    pub async fn create_box(&self, body: &Json) -> Result<Outcome, TransportFailure> {
        self.call(&self.boxed("boxes"), reqwest::Method::POST, &[], Some(body))
            .await
    }

    pub async fn start_box(&self, box_id: &str) -> Result<Outcome, TransportFailure> {
        // Stage requires a request body on POST (411 without one); the openapi
        // defines no start body, so an empty JSON object is the portable form.
        self.call(
            &self.boxed(&format!("boxes/{box_id}/start")),
            reqwest::Method::POST,
            &[],
            Some(&Json::Object(serde_json::Map::new())),
        )
        .await
    }

    pub async fn stop_box(&self, box_id: &str) -> Result<Outcome, TransportFailure> {
        // Stage requires a request body on POST (411 without one); StopBoxRequest
        // has only optional fields, so an empty JSON object is the portable form.
        self.call(
            &self.boxed(&format!("boxes/{box_id}/stop")),
            reqwest::Method::POST,
            &[],
            Some(&Json::Object(serde_json::Map::new())),
        )
        .await
    }

    pub async fn get_box(&self, box_id: &str) -> Result<Outcome, TransportFailure> {
        self.call(
            &self.boxed(&format!("boxes/{box_id}")),
            reqwest::Method::GET,
            &[],
            None,
        )
        .await
    }

    pub async fn delete_box(&self, box_id: &str, force: bool) -> Result<Outcome, TransportFailure> {
        let q = if force {
            vec![("force", "true".to_string())]
        } else {
            Vec::new()
        };
        self.call(
            &self.boxed(&format!("boxes/{box_id}")),
            reqwest::Method::DELETE,
            &q,
            None,
        )
        .await
    }

    pub async fn list_boxes_page(
        &self,
        page_size: u32,
        page_token: &str,
    ) -> Result<Outcome, TransportFailure> {
        self.call(
            &self.boxed("boxes"),
            reqwest::Method::GET,
            // Stage validates query params strictly and expects camelCase
            // (page_size → 400 "property page_size should not exist").
            &Self::query_pairs(
                &[("pageSize", page_size.to_string())],
                vec![("pageToken", page_token.to_string())],
            ),
            None,
        )
        .await
    }

    /// Fetches the full box list across pages (reconcile / cleanup). A page
    /// parse failure or a transport failure mid-way propagates.
    pub async fn list_all_boxes(&self, page_size: u32) -> Result<Vec<Json>, anyhow::Error> {
        let mut all = Vec::new();
        let mut token = String::new();
        loop {
            let out = self
                .list_boxes_page(page_size, &token)
                .await
                .map_err(|e| anyhow!("list boxes transport failure ({}): {}", e.kind, e.message))?;
            if !out.ok {
                anyhow::bail!("list boxes returned {}", out.status);
            }
            let page = out
                .body
                .get("boxes")
                .and_then(Json::as_array)
                .cloned()
                .unwrap_or_default();
            let got = page.len();
            all.extend(page);
            token = out
                .body
                .get("next_page_token")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string();
            if got == 0 || token.is_empty() {
                return Ok(all);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_error_kinds() {
        assert_eq!(error_kind_http(429), "rate_limited");
        assert_eq!(error_kind_http(409), "conflict");
        assert_eq!(error_kind_http(503), "http_5xx");
        assert_eq!(error_kind_http(400), "http_4xx");
    }

    #[test]
    fn transport_labels() {
        assert_eq!(protocol_label(reqwest::Version::HTTP_2), "HTTP/2");
        assert_eq!(protocol_label(reqwest::Version::HTTP_11), "HTTP/1.1");
    }

    #[test]
    fn boxed_paths() {
        let api = Api {
            http: reqwest::Client::new(),
            base: "https://x".into(),
            token: "t".into(),
            prefix: Some("org-1".into()),
            transport: OnceLock::new(),
        };
        assert_eq!(api.boxed("boxes"), "org-1/boxes");
        let api2 = Api {
            http: reqwest::Client::new(),
            base: "https://x".into(),
            token: "t".into(),
            prefix: None,
            transport: OnceLock::new(),
        };
        assert_eq!(api2.boxed("boxes"), "boxes");
    }
}
