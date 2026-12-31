//! Named-volume operations handle.
//!
//! Provides [`VolumeHandle`] for managing named volumes (create, list, get,
//! remove). This mirrors [`ImageHandle`](crate::runtime::ImageHandle): volume
//! management is a distinct capability, surfaced via `BoxliteRuntime::volumes()`
//! and backed by either a local runtime or a REST runtime.
//!
//! The trait is `#[async_trait]` like the other capability backends
//! ([`ImageBackend`](crate::runtime::images::ImageBackend),
//! [`AuthBackend`](crate::runtime::auth::AuthBackend)) so REST backends can
//! perform network calls. LocalRuntime delegates to `LocalVolumeStore`.

use std::sync::Arc;

use async_trait::async_trait;

use crate::BoxliteResult;
use crate::volumes::VolumeInfo;

#[derive(serde::Serialize)]
pub(crate) struct VolumeOptions<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<&'a str>,
    #[serde(rename = "storageBackend", skip_serializing_if = "Option::is_none")]
    pub storage_backend: Option<&'a str>,
}

/// Internal trait for named-volume management.
///
/// Implemented by `LocalRuntime` and the REST runtime.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates a must-use boxed future"
)]
#[async_trait]
pub(crate) trait VolumeBackend: Send + Sync {
    /// Create a volume, returning its server-assigned metadata (including id).
    /// `name` is optional; the server names the volume after its id without one.
    /// `storage_backend` is optional and cloud-only (`"standard"` | `"performance"`).
    async fn create_volume(&self, options: VolumeOptions<'_>) -> BoxliteResult<VolumeInfo>;

    /// List all volumes.
    async fn list_volumes(&self) -> BoxliteResult<Vec<VolumeInfo>>;

    /// Get metadata for a single volume by id.
    async fn get_volume(&self, id: &str) -> BoxliteResult<VolumeInfo>;

    /// Remove a volume by id. `force` makes a missing volume a no-op.
    async fn remove_volume(&self, id: &str, force: bool) -> BoxliteResult<()>;
}

/// Handle for performing named-volume operations.
///
/// Obtained via [`BoxliteRuntime::volumes()`](crate::BoxliteRuntime::volumes).
#[derive(Clone)]
pub struct VolumeHandle {
    usage: crate::telemetry::usage::Usage,
    backend: Arc<dyn VolumeBackend>,
}

impl VolumeHandle {
    /// Internal constructor used by `BoxliteRuntime`.
    pub(crate) fn new(
        backend: Arc<dyn VolumeBackend>,
        usage: &crate::telemetry::usage::Usage,
    ) -> Self {
        Self {
            usage: usage.clone(),
            backend,
        }
    }

    /// Create a volume, returning its metadata (including the assigned id).
    ///
    /// A named volume can be mounted by that name instead of its id. Without
    /// a name the server uses the id, so the volume is still mountable.
    pub async fn create(&self, name: Option<&str>) -> BoxliteResult<VolumeInfo> {
        self.create_with_backend(name, None).await
    }

    /// Create a volume with an optional storage backend (e.g. `"standard"` or `"performance"`).
    /// Local runtimes reject non-`None` backends with `Unsupported`.
    pub async fn create_with_backend(
        &self,
        name: Option<&str>,
        storage_backend: Option<&str>,
    ) -> BoxliteResult<VolumeInfo> {
        self.backend
            .create_volume(VolumeOptions {
                name,
                storage_backend,
            })
            .await
            .inspect(|_| self.usage.count(&["volume.create"]))
    }

    /// List all volumes.
    pub async fn list(&self) -> BoxliteResult<Vec<VolumeInfo>> {
        self.backend
            .list_volumes()
            .await
            .inspect(|_| self.usage.count(&["volume.list"]))
    }

    /// Get metadata for a single volume by id.
    pub async fn get(&self, id: &str) -> BoxliteResult<VolumeInfo> {
        self.backend
            .get_volume(id)
            .await
            .inspect(|_| self.usage.count(&["volume.get"]))
    }

    /// Remove a volume by id. With `force`, a missing volume is a no-op.
    pub async fn remove(&self, id: &str, force: bool) -> BoxliteResult<()> {
        self.backend
            .remove_volume(id, force)
            .await
            .inspect(|_| self.usage.count(&["volume.delete"]))
    }
}
