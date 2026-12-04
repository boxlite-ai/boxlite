use std::str::FromStr;

use boxlite::runtime::options::{MountSpec, MountType};
use boxlite::{BoxliteError, MountHandle, MountInfo, MountOptions};
use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::util::map_err;

#[napi(object)]
pub struct JsMountOptions {
    #[napi(js_name = "type")]
    pub kind: Option<String>,
    pub source: Option<String>,
    pub target: String,
    pub read_only: Option<bool>,
    pub managed_volume: Option<String>,
}

#[napi(object, use_nullable = true)]
pub struct JsMountInfo {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    pub state: String,
    pub managed_volume: Option<String>,
    pub sub_path: Option<String>,
}

impl From<MountInfo> for JsMountInfo {
    fn from(info: MountInfo) -> Self {
        Self {
            source: info.source.display().to_string(),
            target: info.target.display().to_string(),
            read_only: info.read_only,
            state: info.state.to_string(),
            managed_volume: info.managed_volume,
            sub_path: info.sub_path,
        }
    }
}

/// Runtime directory and managed volume mounts of one box, reached as `box.mount`.
///
/// A mount's `state` is `configured` while it is saved for the box's next
/// start, `preparing` until the guest confirms it, `mounted` once it is
/// visible in the container and `detaching` while its removal is incomplete.
/// No operation starts the box.
#[napi]
pub struct JsMountHandle(pub(crate) MountHandle);

#[napi]
impl JsMountHandle {
    /// Deliver a host directory or local managed volume into the container.
    ///
    /// A running box answers once the guest confirmed the mount. A stopped
    /// box saves it for its next start and answers `configured`.
    #[napi]
    pub async fn add(&self, options: JsMountOptions) -> Result<JsMountInfo> {
        let mount_options = if let Some(kind) = options.kind {
            let mount_type = MountType::from_str(&kind).map_err(map_err)?;
            if options.managed_volume.is_some() {
                return Err(map_err(BoxliteError::InvalidArgument(
                    "an explicit mount type cannot be combined with managed_volume".into(),
                )));
            }
            let spec = MountSpec {
                mount_type,
                source: options.source,
                target: options.target,
                read_only: options.read_only.unwrap_or_default(),
                sub_path: None,
            };
            spec.validate().map_err(map_err)?;
            spec.into()
        } else {
            MountOptions {
                source: options.source.unwrap_or_default().into(),
                target: options.target.into(),
                read_only: options.read_only.unwrap_or_default(),
                managed_volume: options.managed_volume,
                sub_path: None,
            }
        };
        self.0
            .add(mount_options)
            .await
            .map(JsMountInfo::from)
            .map_err(map_err)
    }

    /// Remove the mount at `target`, saved or live. Fails with code
    /// `not_found` when no mount is there.
    #[napi]
    pub async fn remove(&self, target: String) -> Result<()> {
        self.0.remove(target).await.map_err(map_err)
    }

    /// Every mount of the box, saved or live.
    #[napi]
    pub async fn list(&self) -> Result<Vec<JsMountInfo>> {
        Ok(self
            .0
            .list()
            .await
            .map_err(map_err)?
            .into_iter()
            .map(JsMountInfo::from)
            .collect())
    }

    /// The mount at `target`, or `null` when no mount is there.
    #[napi]
    pub async fn get(&self, target: String) -> Result<Option<JsMountInfo>> {
        Ok(self
            .0
            .get(target)
            .await
            .map_err(map_err)?
            .map(JsMountInfo::from))
    }
}
