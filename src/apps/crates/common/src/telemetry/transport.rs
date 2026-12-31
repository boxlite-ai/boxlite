use super::{Counters, Error, otlp_client};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use std::sync::{Arc, atomic::Ordering};
use tokio::{runtime::Handle, sync::oneshot};

/// Construct and close the provider on its own thread. Failure to start
/// the thread must never drop a blocking SDK provider on the async executor.
#[derive(Debug)]
pub struct SdkShutdown {
    stop: oneshot::Sender<()>,
    finished: oneshot::Receiver<bool>,
}

impl SdkShutdown {
    pub fn start<T, F>(init: impl FnOnce() -> (T, F) + Send + 'static) -> std::io::Result<(T, Self)>
    where
        T: Send + 'static,
        F: FnOnce() -> bool,
    {
        let (ready, handle) = std::sync::mpsc::sync_channel(1);
        let (stop, wait) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        std::thread::Builder::new()
            .name("otlp-shutdown".into())
            .spawn(move || {
                let (instrument, close) = init();
                if ready.send(instrument).is_ok() {
                    // An abandoned startup also closes the stop channel.
                    let _ = wait.blocking_recv();
                }
                let _ = done.send(close());
            })?;
        let instrument = handle.recv().map_err(std::io::Error::other)?;
        Ok((instrument, Self { stop, finished }))
    }

    pub fn shutdown(self) -> oneshot::Receiver<bool> {
        let _ = self.stop.send(());
        self.finished
    }
}

pub fn trace_transport(endpoint: &str) -> Result<(String, impl HttpClient + use<>), Error> {
    let (url, client) = otlp_client(endpoint)?;
    let transport = Transport::new(url, client, "traces", None);
    Ok((transport.endpoint(), transport))
}

#[derive(Debug)]
pub(super) struct Transport {
    runtime: Handle,
    client: reqwest::Client,
    url: reqwest::Url,
    counters: Option<Arc<Counters>>,
}

impl Transport {
    pub(super) fn new(
        mut url: reqwest::Url,
        client: reqwest::Client,
        signal: &str,
        counters: Option<Arc<Counters>>,
    ) -> Self {
        url.path_segments_mut()
            .expect("validated OTLP URL")
            .pop_if_empty()
            .extend(["v1", signal]);
        Self {
            runtime: Handle::current(),
            client,
            url,
            counters,
        }
    }

    pub(super) fn endpoint(&self) -> String {
        self.url.to_string()
    }

    async fn send(&self, body: Bytes) -> Result<Response<Bytes>, HttpError> {
        let client = self.client.clone();
        let url = self.url.clone();
        // Both SDK workers run outside Tokio. Pin requests to our validated
        // origin and share the service's timeout, TLS and redirect policy.
        self.runtime
            .spawn(async move {
                let response = client
                    .post(url)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await?;
                if !response.status().is_success() {
                    return Err("OTLP export failed".into());
                }
                Ok(Response::builder()
                    .status(response.status())
                    .body(response.bytes().await?)?)
            })
            .await?
    }
}

#[async_trait::async_trait]
impl HttpClient for Transport {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let result = self.send(request.into_body()).await;
        if let Some(counters) = &self.counters {
            if let Ok(response) = &result
                && let Ok(body) = serde_json::from_slice::<serde_json::Value>(response.body())
                && let Some(rejected) = body
                    .pointer("/partialSuccess/rejectedDataPoints")
                    .or_else(|| body.pointer("/partialSuccess/rejectedSpans"))
                && rejected != "0"
                && rejected != 0
            {
                counters.failed_exports.fetch_add(1, Ordering::Relaxed);
                return Err("OTLP records rejected".into());
            }
            if result.is_err() {
                counters.failed_exports.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }
}
