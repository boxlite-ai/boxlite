//! Named organization secrets. Only the create input contains a value.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::options::valid_outbound_hostname;
use crate::{BoxOptions, BoxliteError, BoxliteResult, Secret};

/// Bind by name and remove by immutable ID.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretIdentity {
    pub id: String,
    pub name: String,
}

/// The routing policy and guest placeholder of a saved secret.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretMetadata {
    pub id: String,
    pub name: String,
    pub hosts: Vec<String>,
    pub headers: BTreeMap<String, String>,
    pub placeholder: String,
}

#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait::async_trait]
pub(crate) trait SecretBackend: Send + Sync {
    fn check_secret_store(&self) -> BoxliteResult<()>;
    async fn create_secret(&self, secret: &Secret) -> BoxliteResult<SecretIdentity>;
    async fn list_secrets(&self) -> BoxliteResult<Vec<SecretMetadata>>;
    async fn remove_secret(&self, id: &str) -> BoxliteResult<()>;
}

/// Organization secret operations from [`BoxliteRuntime::secrets`](crate::BoxliteRuntime::secrets).
#[derive(Clone)]
pub struct SecretHandle {
    backend: Arc<dyn SecretBackend>,
}

impl std::fmt::Debug for SecretHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretHandle").finish_non_exhaustive()
    }
}

impl SecretHandle {
    pub(crate) fn new(backend: Arc<dyn SecretBackend>) -> Self {
        Self { backend }
    }

    /// Save a credential and its immutable header policy. Requires `write:secrets`.
    /// Supply bare hostnames or single-label wildcards such as `*.example.org`.
    /// A binding grants HTTPS access to those hosts even outside an outbound
    /// allowlist. Only trust hosts that keep injected headers private.
    pub async fn create(&self, secret: &Secret) -> BoxliteResult<SecretIdentity> {
        if !(1..=64).contains(&secret.name.chars().count()) || secret.name.contains('\0') {
            return Err(BoxliteError::InvalidArgument(
                "secret name must contain 1–64 non-NUL characters".into(),
            ));
        }
        if !(1..=65_536).contains(&secret.value.len()) {
            return Err(BoxliteError::InvalidArgument(
                "secret value must contain 1–65536 UTF-8 bytes".into(),
            ));
        }
        if secret.placeholder.contains('\0') {
            return Err(BoxliteError::InvalidArgument(
                "secret placeholder must not contain NUL".into(),
            ));
        }
        // The proxy matches TLS hostnames. Never echo a URL that may contain credentials.
        if secret.hosts.iter().any(|host| {
            host.len() > 253 || !valid_outbound_hostname(host.strip_prefix("*.").unwrap_or(host))
        }) {
            return Err(BoxliteError::InvalidArgument(
                "expected a bare hostname such as api.example.org or *.example.org".into(),
            ));
        }
        BoxOptions::validate_secret_entries(std::iter::once(secret))?;
        self.backend.create_secret(secret).await
    }

    /// Read metadata across all pages in server order. Requires `read:secrets`.
    pub async fn list(&self) -> BoxliteResult<Vec<SecretMetadata>> {
        self.backend.list_secrets().await
    }

    /// Delete by UUID with `write:secrets`. Even stopped Boxes retain their bindings.
    pub async fn remove(&self, id: &str) -> BoxliteResult<()> {
        if !is_secret_id(id) {
            return Err(BoxliteError::InvalidArgument(
                "expected a hyphenated secret UUID from the secret list".into(),
            ));
        }
        self.backend.remove_secret(id).await
    }
}

pub(crate) fn is_secret_id(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::try_parse(id).is_ok()
}
