use bytes::Bytes;
use cp_common::{
    error::{Error, Kind},
    shutdown::InFlight,
    telemetry::{Outcome, Span},
};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use std::fmt;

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
    pub(super) fn new(
        response: reqwest::Response,
        guard: InFlight,
        kind: Kind,
        span: Option<Span>,
    ) -> Result<Self, Error> {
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
        Ok(Self {
            inner: response,
            _guard: guard,
            kind,
            span,
        })
    }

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
