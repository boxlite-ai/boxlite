//! Image defaults for a single migrated disk. Only a Runner import stages
//! this file. A public archive cannot populate another Box's image cache.

mod legacy;

use super::box_impl::BoxImpl;
use super::checkpoint::LaunchDisks;
use super::state::BoxStatus;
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

fn validate_key(key: &str) -> BoxliteResult<()> {
    let canonical = |s: &str| uuid::Uuid::parse_str(s).is_ok_and(|id| id.to_string() == s);
    if !key
        .split_once(':')
        .is_some_and(|(op, job)| canonical(op) && canonical(job))
    {
        return Err(BoxliteError::InvalidArgument(
            "invalid migration identity".into(),
        ));
    }
    Ok(())
}

impl BoxImpl {
    pub(super) fn ensure_start_allowed(&self) -> BoxliteResult<()> {
        if self.state.read().migration_source.is_some() {
            return Err(BoxliteError::InvalidState(
                "box is held offline for migration".into(),
            ));
        }
        Ok(())
    }

    /// Called under lifecycle admission, after refreshing the persisted row.
    fn ensure_offline(&self) -> BoxliteResult<()> {
        let state = self.state.read();
        let status = state.status;
        let blocked =
            |why: &str| BoxliteError::InvalidState(format!("migration source {status}: {why}"));
        if !matches!(status, BoxStatus::Stopped | BoxStatus::Failed) {
            return Err(blocked("expected an inactive box"));
        }
        if state.pid.is_some() {
            return Err(blocked("recorded PID"));
        }
        if state.pending_memory_restore {
            return Err(blocked("pending memory restore"));
        }
        if state.pending_app_restore {
            return Err(blocked("pending app snapshot restore"));
        }
        if status == BoxStatus::Failed {
            if state.rootfs_initialized == Some(false) {
                return Err(blocked("root filesystem initialization incomplete"));
            }
            // A failed launch can leave a partial PID record that the normal
            // shutdown check treats as absent. Only definite absence is safe.
            match std::fs::symlink_metadata(self.layout.pid_file_path()) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(blocked("unverified shim record")),
            }
            if self.config.options.advanced.security.jailer_enabled {
                crate::jailer::verify_jailed_cgroup_empty_if_available(self.id())
                    .map_err(|e| blocked(&e.to_string()))?;
            }
        }
        drop(state);
        self.ensure_disk_mutable()
            .map_err(|e| blocked(&e.to_string()))
    }

    pub(super) async fn migration_capture(
        &self,
        key: &str,
        expected: BoxStatus,
    ) -> BoxliteResult<(Option<LaunchDisks>, Option<DiskRestart>)> {
        validate_key(key)?;
        self.ensure_start_allowed()?;
        self.ensure_offline()?;
        let needs_proof = {
            let state = self.state.read();
            if state.status != expected {
                return Err(BoxliteError::InvalidState(format!(
                    "migration source changed from {expected} to {}",
                    state.status
                )));
            }
            state.rootfs_initialized.is_none()
                && state.started_at.is_none()
                && state.resolved_image.is_none()
        };
        if expected == BoxStatus::Failed {
            let disks =
                LaunchDisks::open_for_migration(&self.layout, &self.runtime.layout.bases_dir())
                    .map_err(|e| {
                        BoxliteError::InvalidState(format!(
                            "migration source failed: unverified disk: {e}"
                        ))
                    })?;
            let restart = if needs_proof {
                Some(self.verify_legacy_disk(&disks).await.map_err(|e| {
                    BoxliteError::InvalidState(format!(
                        "migration source failed: cannot verify disk initialization: {e}"
                    ))
                })?)
            } else {
                self.migration_restart().await?
            };
            return Ok((Some(disks), restart));
        }
        Ok((None, self.migration_restart().await?))
    }

    pub(super) fn hold_migration(&self, key: &str) -> BoxliteResult<()> {
        self.ensure_offline()?;
        self.runtime.box_manager.store().change_migration_source(
            self.id().as_str(),
            None,
            Some(key),
        )?;
        self.state.write().migration_source = Some(key.to_owned());
        Ok(())
    }

    #[cfg(feature = "runner-internal")]
    fn require_migration(&self, key: &str) -> BoxliteResult<()> {
        validate_key(key)?;
        if self.state.read().migration_source.as_deref() != Some(key) {
            return Err(BoxliteError::InvalidState(
                "migration source identity mismatch".into(),
            ));
        }
        self.ensure_offline()
    }

    #[cfg(feature = "runner-internal")]
    pub(super) async fn check_migration(&self, key: &str) -> BoxliteResult<()> {
        self.with_operation(async {
            if key.is_empty() {
                self.ensure_start_allowed()
            } else {
                self.require_migration(key)
            }
        })
        .await
    }

    #[cfg(feature = "runner-internal")]
    pub(super) async fn release_migration(&self, key: &str) -> BoxliteResult<()> {
        validate_key(key)?;
        self.with_operation(async {
            if self.state.read().migration_source.as_deref() == Some(key) {
                self.runtime.box_manager.store().change_migration_source(
                    self.id().as_str(),
                    Some(key),
                    None,
                )?;
                self.state.write().migration_source = None;
            }
            Ok(())
        })
        .await
    }

    #[cfg(feature = "runner-internal")]
    pub(super) async fn remove_migration(&self, key: &str) -> BoxliteResult<()> {
        self.with_operation(async {
            self.require_migration(key)?;
            self.runtime.remove_box_locked(self.id(), false)
        })
        .await
    }
}
