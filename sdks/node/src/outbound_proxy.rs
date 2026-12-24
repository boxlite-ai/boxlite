//! Node.js access to the guarded Cloud proxy registry.

use boxlite::{OutboundProxyHandle, ProxyCredential, ProxyCredentialChange};
use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::util::map_err;

pub(crate) fn public_value(value: impl serde::Serialize) -> Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|_| Error::from_reason("invalid public proxy response"))
}

#[napi(object)]
pub struct JsProxyCredentialInput {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for JsProxyCredentialInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyCredential([redacted])")
    }
}

impl TryFrom<JsProxyCredentialInput> for ProxyCredential {
    type Error = boxlite::BoxliteError;

    fn try_from(value: JsProxyCredentialInput) -> std::result::Result<Self, Self::Error> {
        Self::new(value.username, value.password)
    }
}

#[napi(object)]
pub struct JsProxyUpdate {
    pub url: Option<String>,
    pub credential: Option<JsProxyCredentialInput>,
    pub clear_credential: Option<bool>,
    pub registration_id: Option<String>,
    pub revision: Option<f64>,
}

#[napi]
pub struct JsOutboundProxyHandle {
    pub(crate) handle: OutboundProxyHandle,
}

#[napi]
impl JsOutboundProxyHandle {
    #[napi]
    pub async fn list(&self) -> Result<serde_json::Value> {
        public_value(self.handle.list().await.map_err(map_err)?)
    }

    #[napi]
    pub async fn get(&self, name: String) -> Result<serde_json::Value> {
        public_value(self.handle.get(&name).await.map_err(map_err)?)
    }

    #[napi]
    pub async fn create(
        &self,
        name: String,
        url: String,
        credential: Option<JsProxyCredentialInput>,
    ) -> Result<serde_json::Value> {
        let credential = credential
            .map(ProxyCredential::try_from)
            .transpose()
            .map_err(map_err)?;
        public_value(
            self.handle
                .create(&name, &url, credential.as_ref())
                .await
                .map_err(map_err)?,
        )
    }

    #[napi]
    pub async fn update(&self, name: String, options: JsProxyUpdate) -> Result<serde_json::Value> {
        let revision = match options.revision {
            Some(n) if n.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(&n) => {
                Some(n as u64)
            }
            Some(_) => {
                return Err(map_err(boxlite::BoxliteError::InvalidArgument(
                    "invalid proxy revision".into(),
                )));
            }
            None => None,
        };
        let change = ProxyCredentialChange::from_options(
            options
                .credential
                .map(ProxyCredential::try_from)
                .transpose()
                .map_err(map_err)?,
            options.clear_credential.unwrap_or(false),
            options.registration_id,
            revision,
        )
        .map_err(map_err)?;
        public_value(
            self.handle
                .update(&name, options.url.as_deref(), change)
                .await
                .map_err(map_err)?,
        )
    }

    #[napi]
    pub async fn remove(&self, name: String) -> Result<serde_json::Value> {
        public_value(self.handle.remove(&name).await.map_err(map_err)?)
    }
}
