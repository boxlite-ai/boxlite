use std::collections::BTreeMap;

use boxlite::SecretHandle;
use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::options::inline_secret;
use crate::util::map_err;

#[napi(object)]
pub struct JsSecretIdentity {
    pub id: String,
    pub name: String,
}

#[napi(object)]
pub struct JsSecretMetadata {
    pub id: String,
    pub name: String,
    pub hosts: Vec<String>,
    pub headers: BTreeMap<String, String>,
    pub placeholder: String,
}

#[napi]
pub struct JsSecretHandle {
    pub(crate) handle: SecretHandle,
}

#[napi]
impl JsSecretHandle {
    #[napi(ts_args_type = "secret: JsSecret")]
    pub async fn create(&self, secret: serde_json::Value) -> Result<JsSecretIdentity> {
        let secret = inline_secret(secret).map_err(map_err)?;
        let saved = self.handle.create(&secret).await.map_err(map_err)?;
        Ok(JsSecretIdentity {
            id: saved.id,
            name: saved.name,
        })
    }

    #[napi]
    pub async fn list(&self) -> Result<Vec<JsSecretMetadata>> {
        let secrets = self.handle.list().await.map_err(map_err)?;
        Ok(secrets
            .into_iter()
            .map(|secret| JsSecretMetadata {
                id: secret.id,
                name: secret.name,
                hosts: secret.hosts,
                headers: secret.headers,
                placeholder: secret.placeholder,
            })
            .collect())
    }

    #[napi]
    pub async fn remove(&self, id: String) -> Result<()> {
        self.handle.remove(&id).await.map_err(map_err)
    }
}
