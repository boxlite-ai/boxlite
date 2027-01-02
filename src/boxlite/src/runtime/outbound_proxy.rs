//! Cloud organization proxy registrations and Box binding outcomes.

use std::{fmt, sync::Arc};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{BoxID, BoxliteError, BoxliteResult};

/// Public registration data. Credentials are available only as input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundProxy {
    pub registration_id: String,
    pub name: String,
    pub url: String,
    pub credential_configured: bool,
}

/// Write-only proxy login. Both fields are redacted in diagnostic output.
#[derive(Clone, Serialize)]
pub struct ProxyCredential {
    username: String,
    password: String,
}

impl ProxyCredential {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> BoxliteResult<Self> {
        let credential = Self {
            username: username.into(),
            password: password.into(),
        };
        if [&credential.username, &credential.password]
            .iter()
            .any(|value| {
                !(1..=255).contains(&value.len())
                    || !value.bytes().all(|b| (b' '..=b'~').contains(&b))
            })
        {
            return Err(BoxliteError::InvalidArgument(
                "proxy credentials must contain 1 to 255 printable ASCII characters per field"
                    .into(),
            ));
        }
        Ok(credential)
    }
}

impl fmt::Debug for ProxyCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxyCredential([redacted])")
    }
}

/// PATCH credential behavior. Keeping a credential requires an unchanged endpoint.
#[derive(Debug, Default, Clone)]
pub enum ProxyCredentialChange {
    #[default]
    Keep,
    Clear,
    Set(ProxyCredential),
}

impl ProxyCredentialChange {
    pub fn from_options(credential: Option<ProxyCredential>, clear: bool) -> BoxliteResult<Self> {
        match (credential, clear) {
            (None, false) => Ok(Self::Keep),
            (None, true) => Ok(Self::Clear),
            (Some(value), false) => Ok(Self::Set(value)),
            (Some(_), true) => Err(BoxliteError::InvalidArgument(
                "cannot set and clear a proxy credential together".into(),
            )),
        }
    }
}

pub(crate) fn valid_registration(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

/// Outcome of one proxy mutation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMutationState {
    Accepted,
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProxyMutation {
    pub state: ProxyMutationState,
    pub http_status: Option<u16>,
    /// Original registration identity from a confirmed creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registration_id: Option<String>,
}

impl ProxyMutation {
    pub fn is_accepted(&self) -> bool {
        self.state == ProxyMutationState::Accepted
    }

    #[cfg(feature = "rest")]
    pub(crate) fn new(state: ProxyMutationState, http_status: Option<u16>) -> Self {
        Self {
            state,
            http_status,
            registration_id: None,
        }
    }
}

/// Admission state when an explicitly managed create cannot return a Box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedCreateAdmission {
    Rejected,
    Admitted,
    Unknown,
}

impl ManagedCreateAdmission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Admitted => "admitted",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("managed Box creation {admission:?} (HTTP {http_status:?}, Box {}): {source}", .box_id.as_ref().map(|id| id.as_str()).unwrap_or("unknown"))]
pub struct ManagedCreateError {
    pub admission: ManagedCreateAdmission,
    pub http_status: Option<u16>,
    pub box_id: Option<BoxID>,
    pub source: BoxliteError,
}

impl From<BoxliteError> for ManagedCreateError {
    fn from(source: BoxliteError) -> Self {
        Self {
            admission: ManagedCreateAdmission::Rejected,
            http_status: None,
            box_id: None,
            source,
        }
    }
}

/// Box metadata and binding evidence from a single observation.
pub struct BoxDetails {
    pub info: crate::BoxInfo,
    /// None means that the backend did not supply binding evidence.
    pub binding: Option<ManagedProxyStatus>,
}

/// Redacted Cloud view of a Box's outbound proxy binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedProxyStatus {
    pub proxy: Option<String>,
    /// Absent for unbound Boxes and servers that omit the preference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udp: Option<crate::OutboundUdpMode>,
}

impl ManagedProxyStatus {
    /// Check a registration name before transferring creation options.
    pub fn validate_name(name: &str) -> BoxliteResult<()> {
        proxy_name(name).map(|_| ())
    }
}

pub(crate) fn proxy_name(name: &str) -> BoxliteResult<&str> {
    if !(1..=63).contains(&name.len())
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(BoxliteError::InvalidArgument(
            "invalid proxy registration name".into(),
        ));
    }
    Ok(name)
}

pub(crate) fn requires_cloud() -> BoxliteError {
    BoxliteError::Unsupported(
        "registered outbound proxies require a supported BoxLite Cloud server".into(),
    )
}

#[async_trait]
pub(crate) trait OutboundProxyBackend: Send + Sync {
    async fn list(&self) -> BoxliteResult<Vec<OutboundProxy>>;
    async fn get(&self, name: &str) -> BoxliteResult<OutboundProxy>;
    async fn create(
        &self,
        name: &str,
        url: &str,
        credential: Option<&ProxyCredential>,
    ) -> BoxliteResult<ProxyMutation>;
    async fn update(
        &self,
        name: &str,
        registration_id: &str,
        url: Option<&str>,
        credential: ProxyCredentialChange,
    ) -> BoxliteResult<ProxyMutation>;
    async fn remove(&self, name: &str, registration_id: &str) -> BoxliteResult<ProxyMutation>;
}

/// Organization registry for a Cloud REST runtime.
#[derive(Clone)]
pub struct OutboundProxyHandle(pub(crate) Arc<dyn OutboundProxyBackend>);

impl fmt::Debug for OutboundProxyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboundProxyHandle")
            .finish_non_exhaustive()
    }
}

impl OutboundProxyHandle {
    pub async fn list(&self) -> BoxliteResult<Vec<OutboundProxy>> {
        self.0.list().await
    }

    pub async fn get(&self, name: &str) -> BoxliteResult<OutboundProxy> {
        self.0.get(proxy_name(name)?).await
    }

    /// Register an organization proxy. The SDK omits `credential` for
    /// `None`, including an explicit null from a language binding. On POST
    /// the service treats null and omission as a proxy without a login.
    pub async fn create(
        &self,
        name: &str,
        url: &str,
        credential: Option<&ProxyCredential>,
    ) -> BoxliteResult<ProxyMutation> {
        self.0.create(proxy_name(name)?, url, credential).await
    }

    pub async fn update(
        &self,
        name: &str,
        registration_id: &str,
        url: Option<&str>,
        credential: ProxyCredentialChange,
    ) -> BoxliteResult<ProxyMutation> {
        if !valid_registration(registration_id)
            || (matches!(credential, ProxyCredentialChange::Set(_))
                && url.is_none_or(str::is_empty))
        {
            return Err(BoxliteError::InvalidArgument(
                "updates require a registration ID and URL for replacement credentials".into(),
            ));
        }
        self.0
            .update(proxy_name(name)?, registration_id, url, credential)
            .await
    }

    pub async fn remove(&self, name: &str, registration_id: &str) -> BoxliteResult<ProxyMutation> {
        if !valid_registration(registration_id) {
            return Err(BoxliteError::InvalidArgument(
                "invalid registration ID".into(),
            ));
        }
        self.0.remove(proxy_name(name)?, registration_id).await
    }
}
