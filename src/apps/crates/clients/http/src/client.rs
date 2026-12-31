use crate::{Config, Response};
use cp_common::{
    error::{Error, Kind},
    shutdown::Shutdown,
    telemetry::{Outcome, Stage, Telemetry},
};
use reqwest::{Body, Method, Url};
use std::{fmt, net::IpAddr, sync::Arc, time::Duration};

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
        Self::build(base, config, None, None)
    }

    pub fn authenticated(base: &str, config: Config, auth: Credentials) -> Result<Self, Error> {
        Self::build(base, config, Some(auth), None)
    }

    /// Trust only this internal authority for this client. Other origins keep their own pools.
    pub fn authenticated_with_ca(
        base: &str,
        config: Config,
        auth: Credentials,
        pem: &[u8],
    ) -> Result<Self, Error> {
        if !base.starts_with("https://") {
            return Err(invalid("private CA requires HTTPS"));
        }
        let ca = reqwest::Certificate::from_pem_bundle(pem)
            .map_err(|e| invalid("invalid private CA").with_source(e))?;
        if ca.is_empty() {
            return Err(invalid("missing private CA"));
        }
        Self::build(base, config, Some(auth), Some(ca))
    }

    fn build(
        base: &str,
        config: Config,
        auth: Option<Credentials>,
        roots: Option<Vec<reqwest::Certificate>>,
    ) -> Result<Self, Error> {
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
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(config.connect)
            .timeout(config.request)
            .pool_idle_timeout(config.idle)
            .pool_max_idle_per_host(config.max_in_flight);
        #[cfg(feature = "test-loopback")]
        if let Some(addr) = config.loopback {
            if !addr.ip().is_loopback() || roots.is_none() || url.port() != Some(addr.port()) {
                return Err(invalid("expected isolated private HTTPS listener"));
            }
            builder = builder.resolve(
                url.domain()
                    .ok_or_else(|| invalid("missing service name"))?,
                addr,
            );
        }
        if let Some(roots) = roots {
            builder = builder.tls_built_in_root_certs(false);
            for ca in roots {
                builder = builder.add_root_certificate(ca);
            }
        }
        let pool = builder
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
        let guard = self.gate.try_enter()?;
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
        Response::new(response, guard, kind, span)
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
