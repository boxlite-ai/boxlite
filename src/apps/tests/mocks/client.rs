//! Test traffic never follows redirects, system proxies, or an arbitrary target.
use reqwest::{Certificate, Client, Url};
use serde_json::Value;
use std::{env, time::Duration};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Api {
    origin: Url,
    client: Client,
    token: String,
}

impl Api {
    pub fn new() -> Result<Self> {
        let origin = Url::parse(&env::var("CP_MOCK_API")?)?;
        let token = env::var("CP_MOCK_TOKEN")?;
        let mut client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5));
        if token.trim().len() < 32
            || origin.as_str() != format!("{}/", origin.origin().ascii_serialization())
        {
            return Err("expected dedicated mock token and origin".into());
        }
        let scope = env::var("CP_MOCK_ENV")?;
        for key in ["CP_ENV", "CP_ENVIRONMENT"] {
            if let Some(value) = env::var_os(key)
                && value.to_str() != Some(&scope)
            {
                return Err("inconsistent mock environment".into());
            }
        }
        match scope.as_str() {
            "local" if origin.scheme() == "http" && origin.host_str() == Some("127.0.0.1") => (),
            "ultra"
                if origin.scheme() == "https"
                    && origin.host_str() == Some("api.ultra.internal")
                    && origin.port() == Some(8443) =>
            {
                let root = Certificate::from_pem(&std::fs::read(env::var("CP_MOCK_CA")?)?)?;
                client = client
                    .tls_built_in_root_certs(false)
                    .add_root_certificate(root);
            }
            _ => return Err("mock traffic is restricted to local or ultra".into()),
        }
        Ok(Self {
            origin,
            client: client.build()?,
            token,
        })
    }

    pub async fn post(&self, action: &str, value: &Value) -> Result<Value> {
        let url = self.origin.join(&format!("/mock/{action}"))?;
        let response = self
            .client
            .post(url)
            .bearer_auth(&self.token)
            .json(value)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(format!("mock {action} refused: {}", response.status()).into());
        }
        Ok(response.json().await?)
    }
}
