//! Image defaults for a single migrated disk. Only a Runner import stages
//! this file. A public archive cannot populate another Box's image cache.

use super::box_impl::BoxImpl;
use crate::images::{ContainerImageConfig, ImageManager, pinned_ref};
use crate::runtime::options::RootfsSpec;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};
use std::path::Path;

const RESTART_FILE: &str = "runner-restart.json";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DiskRestart {
    pub(crate) image: String,
    pub(crate) config: ContainerImageConfig,
}

impl DiskRestart {
    fn check_image(&self, expected: &str) -> BoxliteResult<()> {
        if self.image != expected {
            return Err(BoxliteError::Storage(
                "restart configuration differs from the pinned image".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn read(home: &Path, image: &str) -> BoxliteResult<Option<Self>> {
        if !image.contains('@') {
            return Ok(None);
        }
        let bytes = match tokio::fs::read(home.join(RESTART_FILE)).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let saved: Self = serde_json::from_slice(&bytes)?;
        saved.check_image(image)?;
        Ok(Some(saved))
    }

    pub(crate) async fn for_import(
        images: &ImageManager,
        image: &str,
        bundled: Option<Self>,
    ) -> BoxliteResult<Self> {
        crate::images::restart_digest(image)?;
        let mut restart = if let Some(restart) = bundled {
            restart.check_image(image)?;
            restart
        } else {
            // A source may still know the disk's immutable build after its
            // local cache was reclaimed. Resolve only that build before handoff.
            let pulled = images.pull(image).await?;
            Self {
                image: image.to_owned(),
                config: pulled.restart_config().await?,
            }
        };
        // The platform supplies these via Box options. A missing optional
        // value (including trace context) must also stay absent.
        restart.config.env.retain(|entry| {
            !matches!(
                entry.split('=').next(),
                Some(
                    "BOXLITE_BOX_ID"
                        | "BOXLITE_ORGANIZATION_ID"
                        | "BOXLITE_REGION_ID"
                        | "BOXLITE_TRACEPARENT"
                        | "BOXLITE_TRACESTATE"
                        | "BOXLITE_OTEL_ENDPOINT"
                )
            )
        });
        Ok(restart)
    }

    pub(crate) fn stage(&self, home: &Path) -> BoxliteResult<()> {
        std::fs::write(home.join(RESTART_FILE), serde_json::to_vec(self)?)?;
        Ok(())
    }
}

impl BoxImpl {
    pub(super) async fn migration_restart(&self) -> BoxliteResult<Option<DiskRestart>> {
        let RootfsSpec::Image(image) = &self.config.options.rootfs else {
            return Ok(None);
        };
        if let Some(saved) = DiskRestart::read(&self.config.box_home, image).await? {
            return Ok(Some(saved));
        }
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
