//! HTTP requests scoped to the active platform organization.
#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result, bail};
use boxlite::{BoxliteRestOptions, BoxliteRuntime};
use reqwest::{Client, Method, RequestBuilder, Response};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use url::Url;

use super::{Link, detailed_failure, failure};
use crate::{
    cli::GlobalFlags,
    commands::auth::oidc,
    credentials::{AuthMethod, EMBEDDED_CONTEXT},
};

pub struct Api {
    pub base: Url,
    pub token: SecretString,
    pub oidc: bool,
    http: Client,
}

impl Api {
    pub async fn connect(global: &GlobalFlags, link: Option<&Link>) -> Result<Self> {
        Self::connect_with_base(global, link, async |options| {
            let mut base = Url::parse(&options.url)?;
            let org = match options.path_prefix.as_deref().filter(|s| !s.is_empty()) {
                Some(org) => org.to_owned(),
                None if global.path_prefix.is_none() => BoxliteRuntime::rest(options)?
                    .auth()?
                    .whoami()
                    .await?
                    .path_prefix
                    .context("select an organization with --path-prefix")?,
                None => bail!("select an organization with --path-prefix"),
            };
            Self::append(&mut base, &["v1", &org])?;
            Ok(base)
        })
        .await
    }

    pub(crate) async fn connect_with_base(
        global: &GlobalFlags,
        link: Option<&Link>,
        context_base: impl AsyncFnOnce(BoxliteRestOptions) -> Result<Url>,
    ) -> Result<Self> {
        let selected = global.selected_context.as_ref();
        let profile = selected.and_then(|s| s.profile.clone());
        if selected.is_some_and(|s| s.name == EMBEDDED_CONTEXT) && profile.is_none() {
            bail!("the embedded context has no App Hosting endpoint");
        }
        let env_key = std::env::var("BOXLITE_API_KEY")
            .ok()
            .filter(|k| !k.is_empty());
        let explicit_url = std::env::var("BOXLITE_API_URL")
            .ok()
            .filter(|s| !s.is_empty());
        let linked_url = link.map(|l| l.api_url.as_str()).filter(|s| !s.is_empty());
        let missing = || {
            failure(
                "unauthenticated",
                "a platform credential is required",
                "run `boxlite auth login`",
            )
        };
        let oidc = env_key.is_none()
            && profile
                .as_ref()
                .is_some_and(|p| p.auth_method == AuthMethod::Oidc);
        let (base, token) = if let Some(mut options) =
            global.resolve_rest_options(profile.clone(), env_key.clone())
        {
            if let Some(mut profile) = profile.filter(|_| env_key.is_none()) {
                if Url::parse(&profile.url)?.origin() != Url::parse(&options.url)?.origin() {
                    bail!("the selected endpoint differs from the credential's server");
                }
                if profile.auth_method == AuthMethod::Oidc
                    && oidc::refresh::refresh_needed(&profile)
                {
                    oidc::refresh::refresh(&mut profile, &oidc::discovery::http_client()?).await?;
                    global
                        .credential_store()
                        .save_named(&global.resolved_context(), &profile)?;
                    options.credential = crate::credentials::into_rest_options(profile).credential;
                }
            }
            let token = options
                .credential
                .as_ref()
                .ok_or_else(missing)?
                .get_token()
                .await?
                .token;
            (context_base(options).await?, token)
        } else {
            if global.path_prefix.is_some() {
                bail!("--path-prefix requires a platform endpoint");
            }
            let url = explicit_url.as_deref().ok_or_else(missing)?;
            (Url::parse(url)?, env_key.ok_or_else(missing)?)
        };
        for target in explicit_url.as_deref().into_iter().chain(linked_url) {
            let url = Url::parse(target)?;
            fn org_path(url: &Url) -> &str {
                let path = url.path().trim_end_matches('/');
                if path.starts_with("/api/v1/") {
                    &path[4..]
                } else {
                    path
                }
            }
            if url.origin() != base.origin() || org_path(&url) != org_path(&base) {
                return Err(failure(
                    "invalid_link",
                    "the selected organization and project link disagree",
                    "select the matching context or project",
                ));
            }
        }
        Ok(Self {
            base,
            token: token.into(),
            oidc,
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    fn append(url: &mut Url, segments: &[&str]) -> Result<()> {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid API base URL"))?;
        path.pop_if_empty();
        for segment in segments {
            if segment.is_empty() || *segment == "." || *segment == ".." {
                bail!("expected a non-empty path segment");
            }
            path.push(segment);
        }
        Ok(())
    }

    pub fn request(&self, method: Method, segments: &[&str]) -> Result<RequestBuilder> {
        let mut url = self.base.clone();
        Self::append(&mut url, segments)?;
        Ok(self
            .http
            .request(method, url)
            .bearer_auth(self.token.expose_secret()))
    }

    pub(crate) async fn delete_once(&self, segments: &[&str]) -> Result<()> {
        send_with_retries(self.request(Method::DELETE, segments)?, 0).await?;
        Ok(())
    }
}

pub async fn send(builder: RequestBuilder) -> Result<Response> {
    send_with_retries(builder, 3).await
}

async fn send_with_retries(builder: RequestBuilder, mut retries_left: u8) -> Result<Response> {
    let unavailable = |error: reqwest::Error| {
        failure(
            "unavailable",
            error.without_url().to_string(),
            "check the connection and retry",
        )
    };
    let (client, request) = builder.build_split();
    let mut request = request.map_err(unavailable)?;
    let retryable = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE
    ) || request.headers().contains_key("idempotency-key");
    loop {
        let retry = if retries_left > 0 {
            request.try_clone()
        } else {
            None
        };
        let response = client.execute(request).await.map_err(unavailable)?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if let Some(next) = retry
            && (status.as_u16() == 429 || (retryable && matches!(status.as_u16(), 502..=504)))
        {
            let seconds = response
                .headers()
                .get("retry-after")
                .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
                .unwrap_or(1)
                .min(30);
            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
            request = next;
            retries_left -= 1;
            continue;
        }
        if let Ok(body) = response.json::<Value>().await {
            if body["error"]["code"].is_string() {
                return Err(detailed_failure(body["error"].clone()));
            }
            if let Some(error) = balance_refusal(status, &body) {
                return Err(error);
            }
        }
        let code = match status.as_u16() {
            401 => "unauthenticated",
            403 => "forbidden",
            404 => "not_found",
            429 => "rate_limited",
            500..=599 => "unavailable",
            _ => "invalid_request",
        };
        return Err(failure(
            code,
            format!("platform returned {status}"),
            "check the App, organization and request",
        ));
    }
}

/// Workload traffic can be refused by either the Apps gateway or the preview proxy.
pub(super) fn balance_refusal(status: reqwest::StatusCode, body: &Value) -> Option<anyhow::Error> {
    let reason = body
        .get("error")
        .filter(|value| value.is_object())
        .unwrap_or(body);
    if status != reqwest::StatusCode::FORBIDDEN || reason["code"] != "insufficient_balance" {
        return None;
    }
    Some(failure(
        "insufficient_balance",
        reason["message"].as_str()?,
        reason["next"]
            .as_str()
            .unwrap_or(boxlite::INSUFFICIENT_BALANCE_NEXT),
    ))
}
