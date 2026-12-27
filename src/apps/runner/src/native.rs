//! The launch proof is for the first registration only. Retrying registration
//! preserves the journal position and process identity supplied by Runner.
use cp_rpc::DispatchClient;
use cp_runner::next::{ControlPlane, protocol::*};
use futures::future::BoxFuture;
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

pub const IDENTITY: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/identity";

pub struct NativeControl {
    transport: DispatchClient<ControlPlaneRequest>,
    metadata: reqwest::Client,
    url: String,
    audience: String,
    first: AtomicBool,
}

fn unavailable() -> io::Error {
    io::Error::other("Runner identity proof unavailable")
}

impl NativeControl {
    pub fn new(
        transport: DispatchClient<ControlPlaneRequest>,
        environment: &str,
        url: String,
    ) -> io::Result<Self> {
        let metadata = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| unavailable())?;
        Ok(Self {
            transport,
            metadata,
            url,
            audience: format!("https://api.{environment}.internal/runner"),
            first: AtomicBool::new(true),
        })
    }

    // Runner::register bounds both metadata retrieval and submission with
    // the same RPC deadline and backs off if either fails.
    async fn proof(&self) -> io::Result<Vec<u8>> {
        let mut response = self
            .metadata
            .get(&self.url)
            .header("Metadata-Flavor", "Google")
            .query(&[("audience", self.audience.as_str()), ("format", "full")])
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .headers()
                .get("metadata-flavor")
                .is_none_or(|v| v != "Google")
        {
            return Err(unavailable());
        }
        let mut token = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if token.len() + chunk.len() > 16384 {
                return Err(unavailable());
            }
            token.extend_from_slice(&chunk);
        }
        let mut parts = token.split(|&b| b == b'.');
        if !(0..3).all(|_| {
            parts.next().is_some_and(|s| {
                !s.is_empty()
                    && s.iter()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(c))
            })
        }) || parts.next().is_some()
        {
            return Err(unavailable());
        }
        Ok(token)
    }
}

impl ControlPlane for NativeControl {
    fn register(
        &self,
        mut r: RegisterRunnerRequest,
    ) -> BoxFuture<'_, io::Result<RegisterRunnerResponse>> {
        Box::pin(async move {
            if !self.first.swap(false, Ordering::Relaxed) {
                r.identity_proof = self.proof().await?;
            }
            self.transport.register(r).await
        })
    }

    fn capacity(
        &self,
        r: ReportCapacityEventsRequest,
    ) -> BoxFuture<'_, io::Result<ReportCapacityEventsResponse>> {
        self.transport.capacity(r)
    }

    fn digest(
        &self,
        r: ReportImageDigestRequest,
    ) -> BoxFuture<'_, io::Result<ReportImageDigestResponse>> {
        self.transport.digest(r)
    }
}
