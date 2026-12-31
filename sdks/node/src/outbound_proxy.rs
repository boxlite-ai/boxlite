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
    pub registration_id: String,
}

impl std::fmt::Debug for JsProxyUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsProxyUpdate")
            .field("clear_credential", &self.clear_credential)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct JsOutboundProxyHandle {
    pub(crate) handle: OutboundProxyHandle,
}

impl JsOutboundProxyHandle {
    pub(crate) fn into_object(self, env: &Env) -> Result<Object<'_>> {
        let mut registry = Object::new(env)?;
        self.bind(env, &mut registry, "list", |h, _| Ok(h.list()))?;
        self.bind(env, &mut registry, "get", |h, ctx| Ok(h.get(ctx.get(0)?)))?;
        self.bind(env, &mut registry, "create", |h, ctx| {
            let credential = if ctx.length() > 2 { ctx.get(2)? } else { None };
            Ok(h.create(ctx.get(0)?, ctx.get(1)?, credential))
        })?;
        self.bind(env, &mut registry, "update", |h, ctx| {
            Ok(h.update(ctx.get(0)?, ctx.get(1)?))
        })?;
        self.bind(env, &mut registry, "remove", |h, ctx| {
            Ok(h.remove(ctx.get(0)?, ctx.get(1)?))
        })?;
        Ok(registry)
    }

    fn bind<F>(
        &self,
        env: &Env,
        registry: &mut Object<'_>,
        name: &str,
        call: impl Fn(Self, &FunctionCallContext<'_>) -> Result<F> + 'static,
    ) -> Result<()>
    where
        F: Future<Output = Result<serde_json::Value>> + Send + 'static,
    {
        // The function can outlive the registry, and the promise can outlive both.
        let handle = self.clone();
        let method = env.create_function_from_closure::<(), _, _>(name, move |ctx| {
            let future = call(handle.clone(), &ctx)?;
            AsyncBlockBuilder::new(future).build(ctx.env)
        })?;
        registry.set_named_property(name, method)
    }

    async fn list(self) -> Result<serde_json::Value> {
        public_value(self.handle.list().await.map_err(map_err)?)
    }

    async fn get(self, name: String) -> Result<serde_json::Value> {
        public_value(self.handle.get(&name).await.map_err(map_err)?)
    }

    async fn create(
        self,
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

    async fn update(self, name: String, options: JsProxyUpdate) -> Result<serde_json::Value> {
        let change = ProxyCredentialChange::from_options(
            options
                .credential
                .map(ProxyCredential::try_from)
                .transpose()
                .map_err(map_err)?,
            options.clear_credential.unwrap_or(false),
        )
        .map_err(map_err)?;
        public_value(
            self.handle
                .update(
                    &name,
                    &options.registration_id,
                    options.url.as_deref(),
                    change,
                )
                .await
                .map_err(map_err)?,
        )
    }

    async fn remove(self, name: String, registration_id: String) -> Result<serde_json::Value> {
        public_value(
            self.handle
                .remove(&name, &registration_id)
                .await
                .map_err(map_err)?,
        )
    }
}
