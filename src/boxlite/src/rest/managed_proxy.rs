//! Guarded Cloud operations and their public wire responses.

use reqwest::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    client::ApiClient,
    types::{BoxResponse, CreateBoxRequest},
};
use crate::runtime::outbound_proxy::{OutboundProxyBackend, proxy_name};
use crate::{
    BoxID, BoxliteError, BoxliteResult, ManagedCreateAdmission, ManagedCreateError, OutboundProxy,
    ProxyCredential, ProxyCredentialChange, ProxyMutation, ProxyMutationState,
};

pub(super) fn read_error(status: StatusCode) -> BoxliteError {
    match status {
        StatusCode::NOT_FOUND => BoxliteError::NotFound("outbound proxy or Box not found".into()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => BoxliteError::Config(format!(
            "Cloud outbound proxy access denied (HTTP {})",
            status.as_u16()
        )),
        _ => BoxliteError::Network(format!(
            "Cloud outbound proxy request failed (HTTP {})",
            status.as_u16()
        )),
    }
}

pub(super) async fn public_json<T: DeserializeOwned>(response: Response) -> BoxliteResult<T> {
    if !response.status().is_success() {
        return Err(read_error(response.status()));
    }
    response
        .json()
        .await
        .map_err(|_| BoxliteError::Network("invalid Cloud outbound proxy response".into()))
}

fn validate_endpoint(value: &str) -> BoxliteResult<()> {
    let valid = value.contains("://")
        && value.len() <= 2048
        && !value.contains(['\\', '@', '?', '#', '%'])
        && !value.bytes().any(|byte| byte <= b' ' || byte == 0x7f)
        && reqwest::Url::parse(value).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https" | "socks5")
                && url.host_str().is_some_and(|host| !host.is_empty())
                && url.port() != Some(0)
                && matches!(url.path(), "" | "/")
        });
    if !valid {
        return Err(BoxliteError::InvalidArgument(
            "invalid proxy endpoint URL".into(),
        ));
    }
    Ok(())
}

fn public_registration(proxy: OutboundProxy) -> BoxliteResult<OutboundProxy> {
    if proxy_name(&proxy.name).is_err()
        || validate_endpoint(&proxy.url).is_err()
        || !crate::runtime::outbound_proxy::valid_registration(
            &proxy.registration_id,
            proxy.revision,
        )
    {
        return Err(BoxliteError::Network(
            "invalid public proxy registration".into(),
        ));
    }
    Ok(proxy)
}

fn registry_outcome(response: Result<Response, reqwest::Error>) -> ProxyMutation {
    let Ok(response) = response else {
        return ProxyMutation::new(ProxyMutationState::Unknown, None);
    };
    let status = response.status();
    let state = if status.is_success() {
        ProxyMutationState::Accepted
    } else if matches!(
        status.as_u16(),
        400 | 401 | 403 | 404 | 409 | 413 | 415 | 429
    ) {
        ProxyMutationState::Rejected
    } else {
        ProxyMutationState::Unknown
    };
    ProxyMutation::new(state, Some(status.as_u16()))
}

#[async_trait::async_trait]
impl OutboundProxyBackend for ApiClient {
    async fn list(&self) -> BoxliteResult<Vec<OutboundProxy>> {
        #[derive(Deserialize)]
        struct Registry {
            proxies: Vec<OutboundProxy>,
        }
        self.require_registry_https()?;
        self.require_managed_proxy().await?;
        let response = self
            .managed_request(Method::GET, "/proxies")
            .await?
            .send()
            .await
            .map_err(|_| BoxliteError::Network("proxy registry read failed".into()))?;
        let registry: Registry = public_json(response).await?;
        registry
            .proxies
            .into_iter()
            .map(public_registration)
            .collect()
    }

    async fn get(&self, name: &str) -> BoxliteResult<OutboundProxy> {
        self.require_registry_https()?;
        self.require_managed_proxy().await?;
        let response = self
            .managed_request(Method::GET, &format!("/proxies/{name}"))
            .await?
            .send()
            .await
            .map_err(|_| BoxliteError::Network("proxy registry read failed".into()))?;
        public_registration(public_json(response).await?)
    }

    async fn create(
        &self,
        name: &str,
        url: &str,
        credential: Option<&ProxyCredential>,
    ) -> BoxliteResult<ProxyMutation> {
        #[derive(Serialize)]
        struct Registration<'a> {
            name: &'a str,
            url: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            credential: Option<&'a ProxyCredential>,
        }
        self.require_registry_https()?;
        validate_endpoint(url)?;
        self.require_managed_proxy().await?;
        let request = self
            .managed_request(Method::POST, "/proxies")
            .await?
            .json(&Registration {
                name,
                url,
                credential,
            });
        Ok(registry_outcome(request.send().await))
    }

    async fn update(
        &self,
        name: &str,
        url: Option<&str>,
        credential: ProxyCredentialChange,
    ) -> BoxliteResult<ProxyMutation> {
        #[derive(Serialize)]
        struct Patch<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            url: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            credential: Option<Option<ProxyCredential>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            registration_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            revision: Option<u64>,
        }
        self.require_registry_https()?;
        if let Some(url) = url {
            validate_endpoint(url)?;
        }
        let (credential, registration_id, revision) = match credential {
            ProxyCredentialChange::Keep => (None, None, None),
            ProxyCredentialChange::Clear => (Some(None), None, None),
            ProxyCredentialChange::Set {
                credential,
                registration_id,
                revision,
            } => {
                if !crate::runtime::outbound_proxy::valid_registration(&registration_id, revision) {
                    return Err(BoxliteError::InvalidArgument(
                        "invalid proxy version".into(),
                    ));
                }
                (
                    Some(Some(credential)),
                    Some(registration_id),
                    Some(revision),
                )
            }
        };
        self.require_managed_proxy().await?;
        let request = self
            .managed_request(Method::PATCH, &format!("/proxies/{name}"))
            .await?
            .json(&Patch {
                url,
                credential,
                registration_id,
                revision,
            });
        Ok(registry_outcome(request.send().await))
    }

    async fn remove(&self, name: &str) -> BoxliteResult<ProxyMutation> {
        self.require_registry_https()?;
        self.require_managed_proxy().await?;
        let request = self
            .managed_request(Method::DELETE, &format!("/proxies/{name}"))
            .await?;
        Ok(registry_outcome(request.send().await))
    }
}

impl ApiClient {
    pub(super) async fn replace_managed_policy(
        &self,
        id: &str,
        config: crate::OutboundNetworkConfig,
        udp: crate::OutboundUdpMode,
    ) -> BoxliteResult<()> {
        self.require_managed_proxy().await?;
        let mut policy = serde_json::to_value(&config)
            .map_err(|_| BoxliteError::InvalidArgument("invalid outbound policy".into()))?;
        policy["udp"] = serde_json::json!(udp);
        let response = self
            .managed_request(Method::PUT, &format!("/boxes/{id}/network/outbound"))
            .await?
            .json(&policy)
            .send()
            .await
            .map_err(|_| BoxliteError::Network("outbound update unconfirmed".into()))?;
        let applied: serde_json::Value = public_json(response).await?;
        // Omission on PUT protects existing denials. The server echoes
        // the strict marker when it accepts a port or IPv6 rule.
        if let Some(denies) = config.installed_denies() {
            policy["deny_net"] = serde_json::json!(denies);
        }
        if applied != policy {
            return Err(BoxliteError::Network(
                "outbound policy receipt differs".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn replace_managed_binding(
        &self,
        id: &str,
        proxy: Option<&str>,
    ) -> BoxliteResult<ProxyMutation> {
        self.require_managed_proxy().await?;
        let response = self
            .managed_request(Method::PUT, &format!("/boxes/{id}/network/outbound"))
            .await?
            .json(&serde_json::json!({"proxy": proxy}))
            .send()
            .await;
        let response = match response {
            Ok(response) if response.status().is_success() => response,
            // A conflict may occur during release after the selection committed.
            Ok(response) if response.status() == StatusCode::CONFLICT => {
                return Ok(ProxyMutation::new(ProxyMutationState::Unknown, Some(409)));
            }
            other => return Ok(registry_outcome(other)),
        };
        let status = response.status().as_u16();
        // Missing is not null. Older peers can return only the rule fields.
        #[derive(Deserialize)]
        struct Applied {
            #[serde(rename = "mode")]
            _mode: crate::NetworkMode,
            #[serde(deserialize_with = "Option::deserialize")]
            proxy: Option<String>,
        }
        let state = match response.json::<Applied>().await {
            Ok(applied) if applied.proxy.as_deref() == proxy => ProxyMutationState::Accepted,
            _ => ProxyMutationState::Unknown,
        };
        Ok(ProxyMutation::new(state, Some(status)))
    }

    pub(super) async fn read_managed_proxy_status(
        &self,
        id: &str,
    ) -> BoxliteResult<crate::ManagedProxyStatus> {
        self.read_proxy_selection(id)
            .await
            .map(|(binding, _)| binding)
    }

    async fn read_proxy_selection(
        &self,
        id: &str,
    ) -> BoxliteResult<(crate::ManagedProxyStatus, Option<crate::OutboundUdpMode>)> {
        #[derive(Deserialize)]
        struct Details {
            box_id: String,
            network: Network,
        }
        #[derive(Deserialize)]
        struct Network {
            outbound: Selection,
        }
        #[derive(Deserialize)]
        struct Selection {
            #[serde(flatten)]
            binding: crate::ManagedProxyStatus,
            udp: Option<crate::OutboundUdpMode>,
        }
        let response = self
            .managed_request(Method::GET, &format!("/boxes/{id}"))
            .await?
            .send()
            .await
            .map_err(|_| BoxliteError::Network("Box details unavailable".into()))?;
        let details: Details = public_json(response).await?;
        let Selection { binding, udp } = details.network.outbound;
        if details.box_id != id
            || binding
                .proxy
                .as_deref()
                .is_some_and(|s| proxy_name(s).is_err())
        {
            return Err(BoxliteError::Network("invalid Box binding".into()));
        }
        Ok((binding, udp))
    }

    pub(super) async fn create_managed_box(
        &self,
        request: &CreateBoxRequest,
        proxy: Option<&str>,
        udp: Option<crate::OutboundUdpMode>,
    ) -> Result<crate::BoxInfo, ManagedCreateError> {
        let request = self
            .managed_request(Method::POST, "/boxes")
            .await?
            .json(request);
        let response = request.send().await.map_err(|_| ManagedCreateError {
            admission: ManagedCreateAdmission::Unknown,
            http_status: None,
            box_id: None,
            source: BoxliteError::Network("Cloud create acknowledgement unavailable".into()),
        })?;
        let status = response.status();
        let evidence: serde_json::Value = response.json().await.unwrap_or_default();
        let fields = if status.is_success() {
            ["box_id", "boxId"]
        } else {
            ["boxId", "box_id"]
        };
        let box_id = fields
            .into_iter()
            .filter_map(|field| evidence.get(field).and_then(serde_json::Value::as_str))
            .find_map(BoxID::parse);
        let (admission, source) = if status.is_success() {
            // The startup waiter can return a Box without joined proxy metadata.
            // Verify that case on the authorized detail route, never by repeating create.
            let reported = evidence.pointer("/network/outbound/proxy");
            let preference = evidence.pointer("/network/outbound/udp");
            let matches = match (proxy, reported, &box_id) {
                (None, None, _) => preference.is_none(),
                (Some(name), Some(value), _) if value.as_str() != Some(name) => false,
                (Some(_), Some(_), _) if udp.is_none() || preference.is_some() => {
                    udp.is_none_or(|expected| preference == Some(&serde_json::json!(expected)))
                }
                (Some(name), _, Some(id)) => self
                    .read_proxy_selection(id.as_str())
                    .await
                    .is_ok_and(|(binding, actual)| {
                        binding.proxy.as_deref() == Some(name)
                            && udp.is_none_or(|value| actual == Some(value))
                    }),
                _ => false,
            };
            if matches
                && let Ok(response) = serde_json::from_value::<BoxResponse>(evidence)
                && let Ok(info) = response.to_box_info()
            {
                return Ok(info);
            }
            (
                ManagedCreateAdmission::Unknown,
                BoxliteError::Network("invalid Cloud create acknowledgement".into()),
            )
        } else {
            let admission = match status.as_u16() {
                408 if box_id.is_some() => ManagedCreateAdmission::Admitted,
                400 | 401 | 403 | 404 | 413 | 415 | 422 if box_id.is_none() => {
                    ManagedCreateAdmission::Rejected
                }
                _ => ManagedCreateAdmission::Unknown,
            };
            (admission, read_error(status))
        };
        Err(ManagedCreateError {
            admission,
            http_status: Some(status.as_u16()),
            box_id,
            source,
        })
    }
}

#[cfg(test)]
mod tests;
