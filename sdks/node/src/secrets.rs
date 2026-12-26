use std::collections::BTreeMap;

use boxlite::{BoxliteError, BoxliteResult, SecretHandle};
use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::options::inline_secret;

pub(crate) fn secret_error(env: Env, err: BoxliteError) -> Error {
    let error = JsError::from(Error::new(err.http().2, err.to_string()));
    Error::from(error.into_unknown(env))
}

// Keep the original error until the JS thread can attach its code to the rejection.
fn secret_promise<T: ToNapiValue + Send + 'static>(
    env: Env,
    work: impl Future<Output = BoxliteResult<T>> + Send + 'static,
) -> Result<AsyncBlock<T>> {
    AsyncBlockBuilder::build_with_map(&env, async move { Ok(work.await) }, |env, result| {
        result.map_err(|err| secret_error(env, err))
    })
}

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
    #[napi(ts_args_type = "secret: JsSecret & { hosts: string[] }")]
    pub fn create(
        &self,
        env: Env,
        secret: serde_json::Value,
    ) -> Result<AsyncBlock<JsSecretIdentity>> {
        let handle = self.handle.clone();
        secret_promise(env, async move {
            let saved = handle.create(&inline_secret(secret)?).await?;
            Ok(JsSecretIdentity {
                id: saved.id,
                name: saved.name,
            })
        })
    }

    #[napi]
    pub fn list(&self, env: Env) -> Result<AsyncBlock<Vec<JsSecretMetadata>>> {
        let handle = self.handle.clone();
        secret_promise(env, async move {
            let secrets = handle.list().await?;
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
        })
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn remove(&self, env: Env, id: String) -> Result<AsyncBlock<()>> {
        let handle = self.handle.clone();
        secret_promise(env, async move { handle.remove(&id).await })
    }
}
