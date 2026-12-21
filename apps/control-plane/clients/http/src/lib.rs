//! A single origin and connection pool. Dropping a response cancels its body
//! and releases admission. A write must be reconciled after ambiguous failure.
use bytes::Bytes;
use cp_common::{
    error::{Error, Kind},
    shutdown::{InFlight, Shutdown},
    telemetry::{Outcome, Span, Stage, Telemetry},
};
use reqwest::{Body, Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use std::{fmt, net::IpAddr, sync::Arc, time::Duration};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub connect: Duration,
    pub request: Duration,
    pub idle: Duration,
    pub drain: Duration,
    pub max_in_flight: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(3),
            request: Duration::from_secs(15),
            idle: Duration::from_secs(60),
            drain: Duration::from_secs(20),
            max_in_flight: 32,
        }
    }
}

/// Supply the current cached bearer token. Refresh outside the HTTP worker.
pub type Credentials = Arc<dyn Fn() -> Result<String, Error> + Send + Sync>;

#[derive(Clone)]
pub struct Client {
    pool: reqwest::Client,
    base: Url,
    auth: Option<Credentials>,
    gate: Shutdown,
    timeout: Duration,
    telemetry: Option<Telemetry>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("ready", &self.gate.health().is_ready())
            .finish_non_exhaustive()
    }
}

fn invalid(message: &'static str) -> Error {
    Error::new(Kind::Permanent, message)
}

impl Client {
    /// Plain HTTP is supported only for loopback services. No ambient credentials.
    pub fn local(base: &str, config: Config) -> Result<Self, Error> {
        Self::build(base, config, None)
    }

    pub fn authenticated(base: &str, config: Config, auth: Credentials) -> Result<Self, Error> {
        Self::build(base, config, Some(auth))
    }

    fn build(base: &str, config: Config, auth: Option<Credentials>) -> Result<Self, Error> {
        let url = Url::parse(base).map_err(|_| invalid("invalid HTTP base"))?;
        let loopback = url
            .host_str()
            .and_then(|s| s.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
        if !(url.scheme() == "http" && loopback || url.scheme() == "https" && auth.is_some())
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("expected loopback HTTP or authenticated HTTPS"));
        }
        if config.max_in_flight == 0
            || [config.connect, config.request, config.idle, config.drain]
                .iter()
                .any(Duration::is_zero)
        {
            return Err(invalid("positive HTTP timeouts and concurrency required"));
        }
        let pool = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(config.connect)
            .timeout(config.request)
            .pool_idle_timeout(config.idle)
            .pool_max_idle_per_host(config.max_in_flight)
            .build()
            .map_err(|e| invalid("build HTTP pool").with_source(e))?;
        let gate = Shutdown::new(config.max_in_flight);
        gate.health().set_ready(true);
        Ok(Self {
            base: url,
            pool,
            gate,
            auth,
            timeout: config.drain,
            telemetry: None,
        })
    }

    pub fn with_telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub async fn get(&self, path: &[&str]) -> Result<Response, Error> {
        self.send(Method::GET, path, &[], None, Stage::Http).await
    }

    /// Each element is one URL segment. An object containing slashes therefore
    /// stays a single GCS object. The target origin cannot come from the request.
    pub async fn send(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        body: Option<(Body, &'static str)>,
        stage: Stage,
    ) -> Result<Response, Error> {
        let _guard = self.gate.try_enter()?;
        if path.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(invalid("invalid HTTP path segment"));
        }
        let mut target = self.base.clone();
        target
            .path_segments_mut()
            .map_err(|_| invalid("invalid HTTP origin"))?
            .pop_if_empty()
            .extend(path);
        let read = matches!(method, Method::GET | Method::HEAD);
        let mut request = self.pool.request(method, target).query(query);
        if let Some(auth) = &self.auth {
            let token = auth()?;
            if token.is_empty() {
                return Err(invalid("empty bearer"));
            }
            request = request.bearer_auth(token);
        }
        if let Some((content, kind)) = body {
            request = request.header("content-type", kind).body(content);
        }
        let span = self.telemetry.as_ref().map(|tel| tel.start(stage, None));
        let kind = if read {
            Kind::RetryableRead
        } else {
            Kind::UnknownWrite
        };
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => {
                if let Some(s) = span {
                    s.finish(if e.is_timeout() {
                        Outcome::Timeout
                    } else {
                        Outcome::Error
                    });
                }
                let failure = if e.is_builder() {
                    Kind::Permanent
                } else {
                    kind
                };
                return Err(Error::new(failure, "send HTTP request").with_source(e.without_url()));
            }
        };
        let status = response.status();
        if !status.is_success() {
            if let Some(s) = span {
                s.finish(Outcome::Error);
            }
            let failure = if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                kind
            } else if matches!(
                status,
                StatusCode::CONFLICT
                    | StatusCode::PRECONDITION_FAILED
                    | StatusCode::FORBIDDEN
                    | StatusCode::UNAUTHORIZED
            ) {
                Kind::Rejected
            } else {
                Kind::Permanent
            };
            let error = Error::new(failure, "unsuccessful HTTP status");
            return Err(match response.error_for_status() {
                Err(e) => error.with_source(e.without_url()),
                Ok(_) => error,
            });
        }
        Ok(Response {
            inner: response,
            _guard,
            kind,
            span,
        })
    }

    /// All clones stop admitting work. Drop the clones after drain to release
    /// the underlying reqwest pool.
    pub async fn close(&self) -> Result<(), Error> {
        self.gate
            .drain(self.timeout)
            .await
            .map_err(|_| Error::new(Kind::UnknownWrite, "HTTP requests remain in flight"))
    }
}

pub struct Response {
    inner: reqwest::Response,
    _guard: InFlight,
    kind: Kind,
    span: Option<Span>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.inner.status())
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.inner.headers().get(key)?.to_str().ok()
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        match self.inner.chunk().await {
            Ok(Some(bytes)) => Ok(Some(bytes)),
            Ok(None) => {
                if let Some(s) = self.span.take() {
                    s.finish(Outcome::Ok);
                }
                Ok(None)
            }
            Err(e) => {
                if let Some(s) = self.span.take() {
                    s.finish(Outcome::Error);
                }
                Err(Error::new(self.kind, "read HTTP body").with_source(e.without_url()))
            }
        }
    }

    pub async fn json<T: DeserializeOwned>(mut self) -> Result<T, Error> {
        // Bound metadata and Pub/Sub envelopes. Bulk objects use chunk instead.
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        let mut data = vec![];
        while let Some(part) = self.chunk().await? {
            if part.len() > MAX_BYTES - data.len() {
                return Err(Error::new(self.kind, "HTTP JSON body too large"));
            }
            data.extend_from_slice(&part);
        }
        serde_json::from_slice(&data)
            .map_err(|e| Error::new(self.kind, "decode HTTP JSON").with_source(e))
    }
}
