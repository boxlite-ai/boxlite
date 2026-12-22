use cp_common::error::{Error, Kind};
use cp_http::{Client as Http, Credentials};
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub struct Commerce {
    pub(crate) public: Http,
    pub(crate) internal: Http,
}

impl Commerce {
    /// Construct once per process. Configure public and metering path prefixes
    /// independently. The credential provider is queried for every request.
    pub fn new(
        public: &str,
        internal: &str,
        credentials: Credentials,
        config: cp_http::Config,
    ) -> Result<Self, Error> {
        let auth: Credentials = Arc::new(move || {
            let token = credentials()?;
            if token.trim().is_empty() {
                return Err(Error::new(Kind::Rejected, "missing Commerce bearer"));
            }
            Ok(token.trim().to_owned())
        });
        let public = Http::authenticated(
            public.trim_end_matches('/'),
            cp_http::Config {
                request: config.request.min(Duration::from_secs(2)),
                ..config
            },
            auth.clone(),
        )?;
        let internal = Http::authenticated(internal.trim_end_matches('/'), config, auth)?;
        Ok(Self { public, internal })
    }

    pub async fn close(&self) -> Result<(), Error> {
        let (a, b) = tokio::join!(self.public.close(), self.internal.close());
        a.and(b)
    }
}
