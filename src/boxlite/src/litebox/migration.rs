//! Image defaults bundled with a single migrated disk.

use super::box_impl::BoxImpl;
use crate::images::{ContainerImageConfig, pinned_ref};
use crate::runtime::options::RootfsSpec;
use boxlite_shared::errors::BoxliteResult;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(crate) struct DiskRestart {
    pub(crate) image: String,
    pub(crate) config: ContainerImageConfig,
}

impl BoxImpl {
    pub(super) async fn migration_restart(&self) -> BoxliteResult<Option<DiskRestart>> {
        let RootfsSpec::Image(image) = &self.config.options.rootfs else {
            return Ok(None);
        };
        // Without a recorded build, look up the exact ref the source pulled.
        // A tag plus an index digest is cached under both parts of that ref.
        let pin = self
            .info()
            .resolved_image
            .map(|build| pinned_ref(image, &build.manifest_digest));
        let Some((cached, config)) = self
            .runtime
            .image_manager
            .cached_restart(pin.as_ref().unwrap_or(image))
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(DiskRestart {
            image: cached,
            config,
        }))
    }
}
