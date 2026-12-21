//! Persistent mounts for local Linux x86_64 native boxes: host directories
//! and managed volumes.
//!
//! SQLite holds the declarations a box boots with and the last committed
//! progress of its current VM. A running change also coordinates a shim export
//! with a guest mount.
//!
//! Only the native engine changes mounts; other builds carry the public types.
#![cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use boxlite_shared::constants::normalize_target;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use serde::{Deserialize, Serialize};

use crate::runtime::backend::BoxBackend;
#[cfg(all(test, feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod tests;

/// A directory to deliver and its destination in the container: a host
/// directory, or a managed volume of the local runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountOptions {
    /// Host directory to deliver. A symbolic link is refused at open. Empty
    /// when `managed_volume` is set; JSON for a volume may then omit it.
    #[serde(default)]
    pub source: PathBuf,
    /// Absolute container path below `/`, without `..`. Missing directories
    /// are created; a path that has entries, or one reached through a symbolic
    /// link, is refused.
    pub target: PathBuf,
    /// Whether the container sees the directory read-only.
    #[serde(default)]
    pub read_only: bool,
    /// A managed volume instead of `source`, by its id. `add` also takes a
    /// name and keeps the id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_volume: Option<String>,
    /// A relative directory inside `managed_volume` instead of all of it.
    /// Must be non-empty when set and only valid with `managed_volume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,
}

/// Last committed state of a directory mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MountState {
    /// Saved for delivery when the box starts.
    Configured,
    /// Reserved for delivery in the current VM run.
    Preparing,
    /// Visible in the container at the target path.
    Mounted,
    /// Removal is incomplete; repeating the removal finishes it.
    Detaching,
}

impl fmt::Display for MountState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configured => "configured",
            Self::Preparing => "preparing",
            Self::Mounted => "mounted",
            Self::Detaching => "detaching",
        })
    }
}

// SQLite retains the variant names; public mount details use lowercase states.
#[derive(Serialize, Deserialize)]
#[serde(remote = "MountState", rename_all = "snake_case")]
enum PublicMountState {
    Configured,
    Preparing,
    Mounted,
    Detaching,
}

/// A mount as callers see it. The identities the shim and the guest record stay internal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountInfo {
    /// Host directory the content comes from. Empty for a managed volume.
    pub source: PathBuf,
    /// Container path the directory is visible at.
    pub target: PathBuf,
    /// Whether the container sees the directory read-only.
    pub read_only: bool,
    /// The managed volume the content comes from, by its id, instead of `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_volume: Option<String>,
    /// The relative directory inside `managed_volume` when mounted with a `sub_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,
    /// Where the mount is in its lifecycle.
    #[serde(with = "PublicMountState")]
    pub state: MountState,
}

/// Last committed progress of one mount in one VM run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MountProgress {
    pub request: MountOptions,
    pub state: MountState,
    /// The request that owns the entry. A step of any other request leaves it alone.
    pub request_id: [u8; 16],
    /// The shim export of a runtime add, once its registration replied.
    pub export: Option<String>,
    /// Whether a start delivered the mount. The guest then recorded it under
    /// `request_id`, and the shim holds no export for it.
    pub delivered_at_start: bool,
}

impl MountOptions {
    /// The request as callers see it in `state`.
    pub(crate) fn info(&self, state: MountState) -> MountInfo {
        MountInfo {
            source: self.source.clone(),
            target: self.target.clone(),
            read_only: self.read_only,
            managed_volume: self.managed_volume.clone(),
            sub_path: self.sub_path.clone(),
            state,
        }
    }
}

/// A caller's target, checked and normalized.
pub(crate) fn target_key(target: &Path) -> BoxliteResult<String> {
    let target = target.to_str().ok_or_else(|| {
        BoxliteError::InvalidArgument(format!("mount target must be valid UTF-8: {target:?}"))
    })?;
    normalize_target(target).ok_or_else(|| {
        BoxliteError::InvalidArgument(format!(
            "mount target must be an absolute path below `/`, without `..`: {target:?}"
        ))
    })
}

/// Persistent directory mounts of a box, reached through [`LiteBox::mount`](super::LiteBox::mount).
#[derive(Clone)]
pub struct MountHandle {
    usage: crate::telemetry::usage::Usage,
    backend: Arc<dyn BoxBackend>,
}

impl fmt::Debug for MountHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountHandle")
            .field("box_id", self.backend.id())
            .finish()
    }
}

impl MountHandle {
    pub(crate) fn with_usage(mut self, usage: &crate::telemetry::usage::Usage) -> Self {
        self.usage = usage.clone();
        self
    }

    /// Retain the backend without starting it; the backend decides support.
    pub(super) fn new(backend: Arc<dyn BoxBackend>) -> Self {
        Self {
            usage: Default::default(),
            backend,
        }
    }

    /// Save a declaration, of a host directory or a managed volume. A stopped box
    /// returns [`MountState::Configured`]. A running box returns [`MountState::Mounted`]
    /// after guest confirmation and commit.
    pub async fn add(&self, options: MountOptions) -> BoxliteResult<MountInfo> {
        let mut keys = vec![
            "mount.add",
            if options.managed_volume.is_some() {
                "opt.mount.volume"
            } else {
                "opt.mount.bind"
            },
        ];
        if options.read_only {
            keys.push("opt.mount.readonly");
        }
        if options.sub_path.is_some() {
            keys.push("opt.mount.subpath");
        }
        self.backend
            .mount_add(options)
            .await
            .inspect(|_| self.usage.count(&keys))
    }

    /// Remove the declaration at `target`. On a running box the guest detaches the
    /// mount lazily, preserving open descriptors. A missing target returns `NotFound`.
    pub async fn remove(&self, target: impl AsRef<Path>) -> BoxliteResult<()> {
        self.backend
            .mount_remove(target.as_ref())
            .await
            .inspect(|_| self.usage.count(&["mount.remove"]))
    }

    /// Return only the two mount fields that a local disk export would write.
    /// Runtime mount listing omits archive format details and requires native VMM.
    #[cfg(feature = "runner-internal")]
    #[doc(hidden)]
    pub async fn runner_export_mounts(&self) -> BoxliteResult<serde_json::Value> {
        let local = Arc::clone(&self.backend)
            .as_any_arc()
            .downcast::<super::box_impl::BoxImpl>()
            .map_err(|_| BoxliteError::Unsupported("export mounts require a local box".into()))?;
        let options = local.options_for_copy().await?;
        Ok(serde_json::json!({
            "volumes": options.volumes,
            "mounts": options.mounts,
        }))
    }

    /// Read effective declarations and current delivery progress from the store.
    pub async fn list(&self) -> BoxliteResult<Vec<MountInfo>> {
        self.backend
            .mount_list()
            .await
            .inspect(|_| self.usage.count(&["mount.list"]))
    }

    /// Read the latest committed entry at `target`, or `None` if it is absent.
    pub async fn get(&self, target: impl AsRef<Path>) -> BoxliteResult<Option<MountInfo>> {
        self.backend
            .mount_get(target.as_ref())
            .await
            .inspect(|_| self.usage.count(&["mount.get"]))
    }
}
