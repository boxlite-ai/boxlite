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

// Serde's derived structs also accept positional arrays. A receipt needs
// named fields, including when the echoed value is explicitly null.
pub(super) struct Named<T>(pub(super) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct NamedFields<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for NamedFields<T> {
            type Value = Named<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object with named fields")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Named)
            }
        }
        input.deserialize_map(NamedFields(std::marker::PhantomData))
    }
}

pub(super) async fn public_json<T: DeserializeOwned>(response: Response) -> BoxliteResult<T> {
    if !response.status().is_success() {
        return Err(read_error(response.status()));
    }
    response
        .json::<Named<T>>()
        .await
        .map(|Named(value)| value)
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
        || !crate::runtime::outbound_proxy::valid_registration(&proxy.registration_id)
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
            proxies: Vec<Named<OutboundProxy>>,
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
            .map(|Named(entry)| public_registration(entry))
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
        let registration = public_registration(public_json(response).await?)?;
        if registration.name != name {
            return Err(BoxliteError::Network(
                "unexpected proxy registration name".into(),
            ));
        }
        Ok(registration)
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
        let response = match request.send().await {
            Ok(response) if response.status().is_success() => response,
            other => return Ok(registry_outcome(other)),
        };
        let status = Some(response.status().as_u16());
        // The registration may exist even when the acknowledgement is incomplete.
        let registration = public_json(response).await.and_then(public_registration);
        match registration {
            Ok(entry) if entry.name == name => Ok(ProxyMutation {
                state: ProxyMutationState::Accepted,
                http_status: status,
                registration_id: Some(entry.registration_id),
            }),
            _ => Ok(ProxyMutation::new(ProxyMutationState::Unknown, status)),
        }
    }

    async fn update(
        &self,
        name: &str,
        registration_id: &str,
        url: Option<&str>,
        credential: ProxyCredentialChange,
    ) -> BoxliteResult<ProxyMutation> {
        #[derive(Serialize)]
        struct Patch<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            url: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            credential: Option<Option<ProxyCredential>>,
            registration_id: &'a str,
        }
        self.require_registry_https()?;
        if let Some(url) = url {
            validate_endpoint(url)?;
        }
        let credential = match credential {
            ProxyCredentialChange::Keep => None,
            ProxyCredentialChange::Clear => Some(None),
            ProxyCredentialChange::Set(value) => Some(Some(value)),
        };
        self.require_managed_proxy().await?;
        let request = self
            .managed_request(Method::PATCH, &format!("/proxies/{name}"))
            .await?
            .json(&Patch {
                url,
                credential,
                registration_id,
            });
        Ok(registry_outcome(request.send().await))
    }

    async fn remove(&self, name: &str, registration_id: &str) -> BoxliteResult<ProxyMutation> {
        self.require_registry_https()?;
        self.require_managed_proxy().await?;
        let request = self
            .managed_request(Method::DELETE, &format!("/proxies/{name}"))
            .await?
            .query(&[("registration_id", registration_id)]);
        Ok(registry_outcome(request.send().await))
    }
}

#[derive(PartialEq)]
enum BindingEvidence {
    Confirmed,
    Incomplete,
    Conflict,
}

fn binding_evidence(
    outbound: Option<&serde_json::Value>,
    proxy: Option<&str>,
    udp: Option<crate::OutboundUdpMode>,
) -> BindingEvidence {
    let name = outbound.and_then(|v| v.get("proxy"));
    let preference = outbound.and_then(|v| v.get("udp"));
    let Some(expected) = proxy else {
        return if name.is_none() && preference.is_none() {
            BindingEvidence::Confirmed
        } else {
            BindingEvidence::Conflict
        };
    };
    // Inspect both fields before falling back. Explicit null is not an omitted field.
    if name.is_some_and(|v| v != expected)
        || preference.is_some_and(|v| {
            v != &serde_json::json!(udp.unwrap_or(crate::OutboundUdpMode::Blocked))
        })
    {
        BindingEvidence::Conflict
    } else if name.is_none() || (udp.is_some() && preference.is_none()) {
        BindingEvidence::Incomplete
    } else {
        BindingEvidence::Confirmed
    }
}

// Value alone silently keeps the last duplicate key. Check the objects that
// carry identity and binding evidence before projecting them into typed views.
struct Receipt(serde_json::Value);

impl<'de> Deserialize<'de> for Receipt {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = Receipt;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Box or outbound response object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Receipt, M::Error> {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom("ambiguous Box receipt"));
                    }
                    let value = if matches!(key.as_str(), "network" | "outbound") {
                        map.next_value::<Option<Receipt>>()?
                            .map(|r| r.0)
                            .unwrap_or_default()
                    } else {
                        map.next_value()?
                    };
                    // A Serde unit enum also accepts {"variant":null}. Only
                    // string literals constitute routing evidence on the wire.
                    let valid = match key.as_str() {
                        "mode" => matches!(value.as_str(), Some("enabled" | "disabled")),
                        "udp" => matches!(value.as_str(), Some("blocked" | "proxy")),
                        _ => true,
                    };
                    if !valid {
                        return Err(serde::de::Error::custom("invalid network mode"));
                    }
                    fields.insert(key, value);
                }
                Ok(Receipt(fields.into()))
            }
        }
        input.deserialize_map(Object)
    }
}

// Keep the binding and the ordinary Box schema on the same response.
// Decode both inside the transport so each keeps its own diagnostic policy.
#[derive(Deserialize)]
#[serde(try_from = "Receipt")]
struct InspectedBox {
    response: BoxResponse,
    outbound: Option<serde_json::Value>,
}

impl TryFrom<Receipt> for InspectedBox {
    type Error = serde_json::Error;

    fn try_from(Receipt(value): Receipt) -> Result<Self, Self::Error> {
        let outbound = value.pointer("/network/outbound").cloned();
        Ok(Self {
            response: serde_json::from_value(value)?,
            outbound,
        })
    }
}

fn details_path(key: &str) -> BoxliteResult<String> {
    if matches!(key, "" | "." | "..") || key.contains('\0') {
        return Err(BoxliteError::InvalidArgument("invalid Box selector".into()));
    }
    Ok(format!("/boxes/{}", urlencoding::encode(key)))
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
        let Receipt(applied) = public_json(response).await?;
        // Omission on PUT protects existing denials. The server echoes
        // the strict marker when it accepts a port or IPv6 rule.
        let trimmed = |rules: &[String]| {
            serde_json::Value::Array(rules.iter().map(|rule| rule.trim().into()).collect())
        };
        policy["allow_net"] = trimmed(&config.allow_net);
        if let Some(denies) = config.installed_denies() {
            policy["deny_net"] = trimmed(denies);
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
        let state = match response.json::<Receipt>().await {
            Ok(Receipt(applied))
                if applied.get("mode").is_some()
                    && applied.get("proxy") == Some(&serde_json::json!(proxy)) =>
            {
                ProxyMutationState::Accepted
            }
            _ => ProxyMutationState::Unknown,
        };
        Ok(ProxyMutation::new(state, Some(status)))
    }

    async fn read_managed_box<T: DeserializeOwned>(&self, key: &str) -> BoxliteResult<T> {
        let response = self
            .managed_request(Method::GET, &details_path(key)?)
            .await?
            .send()
            .await
            .map_err(|_| BoxliteError::Network("Box details unavailable".into()))?;
        public_json(response).await
    }

    async fn read_managed_outbound(&self, id: &str) -> BoxliteResult<serde_json::Value> {
        #[derive(Deserialize)]
        struct Details {
            box_id: String,
            network: Named<Network>,
        }
        #[derive(Deserialize)]
        struct Network {
            outbound: Receipt,
        }
        let details: Details = self.read_managed_box(id).await?;
        if details.box_id != id {
            return Err(BoxliteError::Network("invalid Box binding".into()));
        }
        let Named(network) = details.network;
        Ok(network.outbound.0)
    }

    pub(super) async fn box_details(
        &self,
        key: &str,
        verify_proxy: bool,
    ) -> BoxliteResult<crate::BoxDetails> {
        let InspectedBox { response, outbound } = if verify_proxy {
            self.require_managed_proxy().await?;
            self.read_managed_box(key).await?
        } else {
            self.get(&details_path(key)?).await?
        };
        let invalid = || BoxliteError::Network("invalid Box binding".into());
        let outbound = outbound.as_ref();
        let binding = if verify_proxy
            || outbound.is_some_and(|v| v.get("proxy").is_some() || v.get("udp").is_some())
        {
            let data = outbound.filter(|v| v.is_object()).ok_or_else(invalid)?;
            let status: crate::ManagedProxyStatus =
                serde_json::from_value(data.clone()).map_err(|_| invalid())?;
            if data.get("proxy").is_some_and(serde_json::Value::is_null)
                || status
                    .proxy
                    .as_deref()
                    .is_some_and(|s| proxy_name(s).is_err())
                || (data.get("udp").is_some() && (status.udp.is_none() || status.proxy.is_none()))
            {
                return Err(invalid());
            }
            Some(status)
        } else {
            None
        };
        if binding.is_some() && response.box_id != key && response.name.as_deref() != Some(key) {
            return Err(invalid());
        }
        Ok(crate::BoxDetails {
            info: response.to_box_info().map_err(|err| {
                if verify_proxy || binding.is_some() {
                    invalid()
                } else {
                    err
                }
            })?,
            binding,
        })
    }

    pub(super) async fn create_managed_box(
        &self,
        request: &CreateBoxRequest,
        proxy: Option<&str>,
        udp: Option<crate::OutboundUdpMode>,
    ) -> Result<crate::BoxInfo, ManagedCreateError> {
        let requested = request
            .cpus
            .map(crate::runtime::cpu_count::CpuCount::new)
            .transpose()?;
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
        // A timeout may identify an admitted Box even if its network fields
        // are unusable. Read identity independently, rejecting duplicate IDs.
        #[derive(Deserialize)]
        struct CreateIds {
            box_id: Option<serde_json::Value>,
            #[serde(rename = "boxId")]
            error_id: Option<serde_json::Value>,
        }
        let invalid = |box_id| ManagedCreateError {
            admission: ManagedCreateAdmission::Unknown,
            http_status: Some(status.as_u16()),
            box_id,
            source: BoxliteError::Network("invalid Cloud create acknowledgement".into()),
        };
        let body = response.bytes().await.map_err(|_| invalid(None))?;
        let Named(ids): Named<CreateIds> =
            serde_json::from_slice(&body).map_err(|_| invalid(None))?;
        let fields = if status.is_success() {
            [ids.box_id, ids.error_id]
        } else {
            [ids.error_id, ids.box_id]
        };
        let box_id = fields
            .iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .find_map(BoxID::parse);
        let (admission, source) = if status.is_success() {
            let Receipt(evidence) =
                serde_json::from_slice(&body).map_err(|_| invalid(box_id.clone()))?;
            // The startup waiter can return a Box without joined proxy metadata.
            // Verify that case on the authorized detail route, never by repeating create.
            let binding = binding_evidence(evidence.pointer("/network/outbound"), proxy, udp);
            let matches = match (binding, &box_id) {
                (BindingEvidence::Confirmed, _) => true,
                (BindingEvidence::Incomplete, Some(id)) => self
                    .read_managed_outbound(id.as_str())
                    .await
                    .is_ok_and(|outbound| {
                        binding_evidence(Some(&outbound), proxy, udp) == BindingEvidence::Confirmed
                    }),
                _ => false,
            };
            if matches && let Err(source) = Self::confirm_create_cpu(requested, &evidence) {
                return Err(ManagedCreateError {
                    admission: if box_id.is_some() {
                        ManagedCreateAdmission::Admitted
                    } else {
                        ManagedCreateAdmission::Unknown
                    },
                    http_status: Some(status.as_u16()),
                    box_id,
                    source,
                });
            }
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
