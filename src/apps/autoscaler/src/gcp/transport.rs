use super::*;
use cp_common::{
    error::{Error, Kind},
    telemetry::Stage,
};
use cp_http::{Client, Credentials};
use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy)]
pub(super) enum Service {
    Compute,
    Quotas,
    Monitoring,
    Storage,
    ResourceManager,
    Networking,
}

/// Workload Identity refresh is single-flight. No refresh task survives shutdown.
struct Metadata {
    client: reqwest::Client,
    token: Arc<RwLock<Option<String>>>,
    valid_until: Mutex<Instant>,
}

impl Metadata {
    async fn refresh(&self) -> Result<()> {
        let mut until = self.valid_until.lock().await;
        let now = Instant::now();
        if *until > now {
            return Ok(());
        }
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let response=self.client
            .get("http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token")
            .header("Metadata-Flavor","Google").send().await?.error_for_status()?;
        if response
            .headers()
            .get("Metadata-Flavor")
            .is_none_or(|v| v != "Google")
        {
            return Err("unexpected workload token origin".into());
        }
        let token = response.json::<Token>().await?;
        if token.expires_in <= 60 || token.access_token.is_empty() {
            return Err("invalid workload token".into());
        }
        *self.token.write().map_err(|_| "poisoned token cache")? = Some(token.access_token);
        *until = now + Duration::from_secs(token.expires_in.min(3600) - 60);
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Transport {
    clients: [Client; 6],
    metadata: Option<Arc<Metadata>>,
    pub(super) mac_delivery: bool,
    pub(super) retry_reads: bool,
    #[cfg(test)]
    pub(super) mock: Option<Arc<Responder>>,
}
#[cfg(test)]
type Responder =
    dyn Fn(Method, &str, &[(&str, &str)], Option<&Value>) -> Result<Vec<u8>> + Send + Sync;

impl Transport {
    pub(super) fn authenticated(auth: Credentials) -> Result<Self> {
        let client = |origin| Client::authenticated(origin, Default::default(), auth.clone());
        Ok(Self {
            clients: [
                client("https://compute.googleapis.com")?,
                client("https://cloudquotas.googleapis.com")?,
                client("https://monitoring.googleapis.com")?,
                client("https://storage.googleapis.com")?,
                client("https://cloudresourcemanager.googleapis.com")?,
                client("https://servicenetworking.googleapis.com")?,
            ],
            metadata: None,
            mac_delivery: false,
            retry_reads: false,
            #[cfg(test)]
            mock: None,
        })
    }

    pub(super) fn local(origin: &str) -> Result<Self> {
        let client = Client::local(origin, Default::default())?;
        Ok(Self {
            clients: std::array::from_fn(|_| client.clone()),
            metadata: None,
            mac_delivery: false,
            retry_reads: false,
            #[cfg(test)]
            mock: None,
        })
    }

    pub(super) fn workload() -> Result<Self> {
        let token = Arc::new(RwLock::new(None));
        let cache = token.clone();
        let mut http = Self::authenticated(Arc::new(move || {
            cache
                .read()
                .ok()
                .and_then(|s| s.clone())
                .ok_or_else(|| Error::new(Kind::Rejected, "workload token missing"))
        }))?;
        http.metadata = Some(Arc::new(Metadata {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3))
                .build()?,
            token,
            valid_until: Mutex::new(Instant::now()),
        }));
        Ok(http)
    }

    pub(super) async fn bytes(
        &self,
        service: Service,
        method: Method,
        path: &[&str],
        params: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Vec<u8>> {
        if self.retry_reads && method == Method::GET && body.is_none() {
            for delay in [250, 750, 1500] {
                match self.once(service, Method::GET, path, params, None).await {
                    Err(e)
                        if e.downcast_ref::<Error>()
                            .is_some_and(|e| e.kind() == Kind::RetryableRead) =>
                    {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    result => return result,
                }
            }
        }
        self.once(service, method, path, params, body).await
    }

    async fn once(
        &self,
        service: Service,
        method: Method,
        path: &[&str],
        params: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Vec<u8>> {
        if self.mac_delivery && method != Method::GET {
            return Err("Mac rehearsal workload has read-only cloud access".into());
        }
        #[cfg(test)]
        if let Some(responder) = &self.mock {
            return responder(method, &path.join("/"), params, body);
        }
        if let Some(metadata) = &self.metadata {
            metadata.refresh().await?;
        }
        let body = body
            .map(serde_json::to_vec)
            .transpose()?
            .map(|bytes| (bytes.into(), "application/json"));
        let mut resp = self.clients[service as usize]
            .send(method, path, params, body, Stage::Http)
            .await?;
        let mut data = vec![];
        while let Some(chunk) = resp.chunk().await? {
            if data.len() + chunk.len() > 16 * 1024 * 1024 {
                return Err("GCP response too large".into());
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    pub(super) async fn json(
        &self,
        service: Service,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let data = self
            .bytes(
                service,
                method,
                &path.split('/').collect::<Vec<_>>(),
                params,
                body,
            )
            .await?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub(super) async fn pages(
        &self,
        service: Service,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<Vec<Value>> {
        let mut pages = vec![];
        let mut seen = HashSet::new();
        let mut token = String::new();
        loop {
            let mut query = params.to_vec();
            if !token.is_empty() {
                query.push(("pageToken", &token));
            }
            let page = self.json(service, Method::GET, path, &query, None).await?;
            if !page.is_object()
                || page.get("error").is_some()
                || page.get("executionErrors").is_some()
                || page.get("unreachables").is_some()
                || page.get("unreachable").is_some()
                || page
                    .get("warning")
                    .is_some_and(|w| w["code"] != "NO_RESULTS_ON_PAGE")
            {
                return Err("missing or partial GCP page".into());
            }
            token = match page.get("nextPageToken") {
                None => String::new(),
                Some(t) => t.as_str().ok_or("invalid pagination token")?.to_owned(),
            };
            pages.push(page);
            if token.is_empty() {
                return Ok(pages);
            }
            if !seen.insert(token.clone()) || seen.len() >= 1000 {
                return Err("incomplete GCP pagination".into());
            }
        }
    }
}
