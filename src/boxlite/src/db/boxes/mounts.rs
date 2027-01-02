//! A directory declaration belongs to the box; delivery progress belongs to
//! one VM run. Both live in the `mounts` object of the box's state row, next to
//! the outbound policy, and every write is one short transaction.
//!
//! Only the native engine reads or changes them: its mount operations, a
//! start, a clone or an export.
#![cfg_attr(
    not(all(feature = "native", target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]

use std::collections::{BTreeMap, BTreeSet};

use boxlite_shared::constants::{normalize_target, path_is_below};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::fmt::Display;

use super::BoxStore;
use crate::db::db_err;
use crate::litebox::mounts::{MountInfo, MountOptions, MountProgress, MountState};
use crate::runtime::advanced_options::AdvancedBoxOptions;
use crate::runtime::options::{BoxOptions, MountSpec, MountType, VolumeSpec};
use crate::runtime::types::BoxState;
use crate::volumes::{ContainerMount, MountRecord};

/// What the row keeps besides the creation options.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// Added directories, and `None` where a directory was removed.
    #[serde(default)]
    changes: BTreeMap<String, Option<MountOptions>>,
    /// The progress of the run that last wrote one. No other run shows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<Run>,
}

impl Saved {
    fn load(conn: &Connection, id: &str) -> BoxliteResult<Option<(BoxState, Self)>> {
        // Read state and progress from the same WAL snapshot, without inspecting sources.
        let row: Option<(String, Option<String>)> = db_err!(
            conn.query_row(
                "SELECT json, json ->> '$.mounts' FROM box_state WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        )?;
        let Some((state, saved)) = row else {
            return Ok(None);
        };
        let state: BoxState = db_err!(serde_json::from_str(&state))?;
        let mut saved: Self = match saved {
            Some(json) => db_err!(serde_json::from_str(&json))?,
            None => Self::default(),
        };
        saved.run = saved
            .run
            .filter(|run| Some(run.pid) == state.pid && run.started_at == state.started_at);
        Ok(Some((state, saved)))
    }
}

#[derive(Serialize, Deserialize)]
struct Run {
    pid: u32,
    started_at: Option<DateTime<Utc>>,
    targets: BTreeMap<String, MountProgress>,
}

/// The directory declarations of a box, with the progress of its current VM run.
#[derive(Debug)]
pub(crate) struct Mounts {
    /// The state the declarations were read with. A start stores its live
    /// state again together with the mounts it confirmed.
    pub state: BoxState,
    /// The directories the box boots with, by normalized target: host
    /// directories and managed volumes, the ones it was created with, with
    /// every committed change applied.
    pub declarations: BTreeMap<String, MountOptions>,
    /// Last committed progress of the current VM run, by target.
    pub progress: BTreeMap<String, MountProgress>,
    /// Creation targets whose source is a file: no directory can sit below one.
    pub(crate) files: BTreeSet<String>,
    /// Creation targets backed by a cloud bind mount (FUSE/NFS): always
    /// directories and validated by the bounded cloud probe during boot rather
    /// than unbounded `std::fs::metadata` calls here.
    cloud_targets: BTreeSet<String>,
    changes: BTreeMap<String, Option<MountOptions>>,
}

/// The mounts of the creation formats, split by what their sources are on the
/// host.
struct Creation {
    declarations: BTreeMap<String, MountOptions>,
    files: BTreeSet<String>,
    cloud_targets: BTreeSet<String>,
}

impl Creation {
    /// No write changes the creation options after create, so they are read
    /// apart from the state row. The split inspects the host filesystem, so
    /// callers take the connection for this read alone and open no transaction
    /// around it.
    fn read(conn: &Connection, id: &str) -> BoxliteResult<Self> {
        let (volumes, mounts): (String, String) = db_err!(
            conn.query_row(
                "SELECT coalesce(json ->> '$.options.volumes', '[]'),
                    coalesce(json ->> '$.options.mounts', '[]') FROM box_config WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        )?
        .ok_or_else(|| BoxliteError::NotFound(id.to_owned()))?;
        let volumes: Vec<VolumeSpec> = db_err!(serde_json::from_str(&volumes))?;
        let mounts: Vec<MountSpec> = db_err!(serde_json::from_str(&mounts))?;
        let mut this = Self {
            declarations: BTreeMap::new(),
            files: BTreeSet::new(),
            cloud_targets: BTreeSet::new(),
        };
        // Managed volumes first, in both formats: a target that also names a
        // directory keeps the volume as its declaration. Cloud bind mounts carry
        // the empty compatibility marker and belong with host directories below.
        let managed = volumes
            .iter()
            .filter(|volume| !volume.has_cloud_compat_marker())
            .filter_map(|volume| {
                Some((
                    volume.managed_volume.as_deref()?,
                    volume.guest_path.as_str(),
                    volume.read_only,
                    None,
                ))
            })
            .chain(
                mounts
                    .iter()
                    .filter(|mount| mount.mount_type == MountType::Volume)
                    .filter_map(|mount| {
                        Some((
                            mount.source.as_deref()?,
                            mount.target.as_str(),
                            mount.read_only,
                            mount.sub_path.as_deref(),
                        ))
                    }),
            );
        for (volume, target, read_only, sub_path) in managed {
            let Some(key) = normalize_target(target) else {
                continue;
            };
            this.declarations.insert(
                key.clone(),
                MountOptions {
                    source: "".into(),
                    target: key.into(),
                    read_only,
                    managed_volume: Some(volume.to_owned()),
                    sub_path: sub_path.map(str::to_owned),
                },
            );
        }
        let directories = volumes
            .iter()
            .filter(|volume| volume.managed_volume.is_none() || volume.has_cloud_compat_marker())
            .map(|volume| {
                (
                    volume.host_path.as_str(),
                    volume.guest_path.as_str(),
                    volume.read_only,
                    volume.sub_path.as_deref(),
                    volume.has_cloud_compat_marker(),
                )
            })
            .chain(
                mounts
                    .iter()
                    .filter(|mount| mount.mount_type == MountType::Bind)
                    .filter_map(|mount| {
                        Some((
                            mount.source.as_deref()?,
                            mount.target.as_str(),
                            mount.read_only,
                            None,
                            false,
                        ))
                    }),
            );
        for (source, target, read_only, sub_path, is_cloud) in directories {
            let Some(key) = normalize_target(target) else {
                continue;
            };
            if this
                .declarations
                .get(&key)
                .is_some_and(|declaration| declaration.managed_volume.is_some())
            {
                continue;
            }
            if is_cloud {
                this.cloud_targets.insert(key.clone());
            } else {
                this.cloud_targets.remove(&key);
            }
            // Both creation formats take a file in the same field. A bind whose
            // source is gone still counts as a directory, so it stays removable.
            // Cloud bind roots are always directories and must not trigger
            // unbounded host stat calls before the bounded boot probe.
            if !is_cloud
                && sub_path.is_none()
                && std::fs::metadata(source).is_ok_and(|metadata| !metadata.is_dir())
            {
                this.files.insert(key);
            } else {
                this.declarations.insert(
                    key.clone(),
                    MountOptions {
                        source: source.into(),
                        target: key.into(),
                        read_only,
                        managed_volume: None,
                        sub_path: sub_path.map(str::to_owned),
                    },
                );
            }
        }
        Ok(this)
    }
}

impl Mounts {
    fn load(conn: &Connection, id: &str, creation: Creation) -> BoxliteResult<Self> {
        let (state, saved) =
            Saved::load(conn, id)?.ok_or_else(|| BoxliteError::NotFound(id.to_owned()))?;
        let mut this = Self {
            progress: saved.run.map(|run| run.targets).unwrap_or_default(),
            state,
            declarations: creation.declarations,
            files: creation.files,
            cloud_targets: creation.cloud_targets,
            changes: BTreeMap::new(),
        };
        for (target, change) in saved.changes {
            this.apply(&target, change);
        }
        Ok(this)
    }

    /// Refuse a progress write once the box no longer runs the given VM.
    pub(crate) fn ensure_run(
        &self,
        pid: u32,
        started_at: Option<DateTime<Utc>>,
    ) -> BoxliteResult<()> {
        if Some(pid) == self.state.pid && self.state.started_at == started_at {
            Ok(())
        } else {
            Err(BoxliteError::Stopped(
                "the box's VM run ended; use runtime.get() for its next run".into(),
            ))
        }
    }

    /// Whether a target has a mount on record.
    pub(crate) fn occupied(&self, target: &str) -> bool {
        self.declarations.contains_key(target)
            || self.files.contains(target)
            || self.progress.contains_key(target)
    }

    /// A mount on record below `target`. A mount applied at `target` after it
    /// would cover it, and a lazy detach of `target` would take it along.
    pub(crate) fn below(&self, target: &str) -> Option<&str> {
        self.declarations
            .keys()
            .chain(self.files.iter())
            .chain(self.progress.keys())
            .find(|other| path_is_below(other, target))
            .map(String::as_str)
    }

    /// Whether `target` was added through `mount()`, not created with the box.
    pub(crate) fn is_added(&self, target: &str) -> bool {
        self.changes.get(target).is_some_and(Option::is_some)
    }

    pub(crate) fn is_cloud_target(&self, target: &str) -> bool {
        self.cloud_targets.contains(target)
    }

    /// Whether every declared directory mount originates from a creation-time
    /// plain host volume (no managed volume, no `sub_path`, no cloud
    /// compatibility marker, and no runtime mount/unmount change).
    pub(crate) fn has_only_plain_creation_volumes(&self) -> bool {
        self.changes.is_empty()
            && self.cloud_targets.is_empty()
            && self
                .declarations
                .values()
                .all(|decl| decl.managed_volume.is_none() && decl.sub_path.is_none())
    }

    /// Record what a change did to the target: a directory is declared there,
    /// or the target is free again, whatever its source is now.
    fn apply(&mut self, target: &str, change: Option<MountOptions>) {
        self.cloud_targets.remove(target);
        self.changes.insert(target.to_owned(), change.clone());
        match change {
            Some(request) => {
                self.declarations.insert(target.to_owned(), request);
            }
            None => {
                self.declarations.remove(target);
                self.files.remove(target);
            }
        }
    }

    /// Save a declaration for the next start.
    pub(crate) fn declare(&mut self, request: MountOptions) {
        let target = request.target.to_string_lossy().into_owned();
        self.apply(&target, Some(request));
    }

    /// Drop the declaration at `target`.
    pub(crate) fn forget(&mut self, target: &str) {
        self.apply(target, None);
    }

    pub(crate) fn lookup(&self, target: &str) -> Option<MountInfo> {
        self.progress
            .get(target)
            .map(|entry| entry.request.info(entry.state))
            .or_else(|| {
                self.declarations
                    .get(target)
                    .map(|request| request.info(MountState::Configured))
            })
    }

    pub(crate) fn visible(&self) -> Vec<MountInfo> {
        self.progress
            .values()
            .map(|entry| entry.request.info(entry.state))
            .chain(
                self.declarations
                    .iter()
                    .filter(|(target, _)| !self.progress.contains_key(*target))
                    .map(|(_, request)| request.info(MountState::Configured)),
            )
            .collect()
    }

    /// Check the next boot before reserving or saving a new mount. Removed
    /// creation targets no longer constrain the choice of format.
    pub(crate) fn check_add(
        &self,
        typed_creation: bool,
        request: &MountOptions,
    ) -> BoxliteResult<()> {
        let typed = typed_creation
            && (!self.files.is_empty() || self.declarations.keys().any(|key| !self.is_added(key)));
        self.sub_path_type(
            typed,
            self.cloud_targets.first().map(String::as_str),
            Some(request),
        )?;
        Ok(())
    }

    /// Host subdirectories need VolumeSpec, managed subdirectories need MountSpec.
    fn sub_path_type(
        &self,
        typed: bool,
        cloud: Option<&str>,
        adding: Option<&MountOptions>,
    ) -> BoxliteResult<Option<MountType>> {
        let mut changes = self.changes.values().flatten().chain(adding);
        let managed = changes
            .clone()
            .find(|request| request.managed_volume.is_some() && request.sub_path.is_some());
        if let (Some(request), Some(cloud)) = (managed, cloud) {
            return Err(BoxliteError::InvalidState(format!(
                "cannot apply the directory declared at {}: a mount with a sub_path cannot be \
                 combined with the cloud volume mount at {cloud}; remove either mount",
                request.target.display()
            )));
        }
        if !changes.any(|request| request.managed_volume.is_none() && request.sub_path.is_some()) {
            return Ok(managed.map(|_| MountType::Volume));
        }
        if managed.is_some() {
            return Err(BoxliteError::InvalidState(
                "cannot combine a host bind mount with sub_path and a managed volume mount with sub_path on the same box"
                    .into(),
            ));
        }
        if typed {
            return Err(BoxliteError::InvalidState(
                "cannot combine a host bind mount with sub_path and typed mounts on the same box"
                    .into(),
            ));
        }
        Ok(Some(MountType::Bind))
    }

    fn remove_changed_targets(&self, options: &mut BoxOptions) {
        let changed = |target: &str| {
            normalize_target(target).is_some_and(|key| self.changes.contains_key(&key))
        };
        options
            .volumes
            .retain(|volume| !changed(&volume.guest_path));
        options.mounts.retain(|mount| !changed(&mount.target));
    }

    /// Present committed directory changes in the same format the Runner
    /// inspects at creation. The Runner must still match each host root,
    /// guest target, subpath and access mode to an authorized volume.
    #[cfg(feature = "runner-internal")]
    pub(crate) fn apply_to_migration(&self, options: &mut BoxOptions) -> BoxliteResult<()> {
        self.remove_changed_targets(options);
        for request in self.changes.values().flatten() {
            if request.managed_volume.is_some() {
                return Err(BoxliteError::Unsupported(
                    "a local managed volume cannot migrate between Runners".into(),
                ));
            }
            let source = request.source.to_string_lossy();
            let target = request.target.to_string_lossy();
            let bind = if request.read_only || request.sub_path.is_some() {
                VolumeSpec::cloud_bind_mount(
                    source,
                    target,
                    request.sub_path.as_deref().unwrap_or_default(),
                    request.read_only,
                )
            } else {
                VolumeSpec::bind_mount(source, target)
            };
            options.volumes.push(bind);
        }
        Ok(())
    }

    /// Apply committed changes to the in-memory options for the next boot.
    pub(crate) fn apply_to_boot(&self, options: &mut BoxOptions) -> BoxliteResult<()> {
        if self.changes.is_empty() {
            return Ok(());
        }
        self.remove_changed_targets(options);
        let cloud = options
            .volumes
            .iter()
            .find(|volume| volume.has_cloud_compat_marker())
            .map(|volume| volume.guest_path.as_str());
        let sub_path_type = self.sub_path_type(!options.mounts.is_empty(), cloud, None)?;
        // Promote legacy volumes when a managed subdirectory needs typed mounts.
        if sub_path_type == Some(MountType::Volume) {
            let promoted = options.volumes.drain(..).map(|volume| {
                if let Some(managed) = volume.managed_volume {
                    MountSpec {
                        read_only: volume.read_only,
                        sub_path: volume.sub_path,
                        ..MountSpec::volume_mount(managed, volume.guest_path)
                    }
                } else {
                    MountSpec {
                        read_only: volume.read_only,
                        ..MountSpec::bind_mount(volume.host_path, volume.guest_path)
                    }
                }
            });
            options.mounts.extend(promoted);
        }
        let legacy = !options.volumes.is_empty() || sub_path_type == Some(MountType::Bind);
        for request in self.changes.values().flatten() {
            // A declaration always comes from a checked request.
            let (source, target) = (
                request.source.to_string_lossy(),
                request.target.to_string_lossy(),
            );
            match (&request.managed_volume, legacy) {
                // The payload of a volume is the store's to resolve at start.
                (Some(volume), true) => options.volumes.push(VolumeSpec {
                    read_only: request.read_only,
                    ..VolumeSpec::managed_volume(volume, target)
                }),
                (Some(volume), false) => options.mounts.push(MountSpec {
                    read_only: request.read_only,
                    sub_path: request.sub_path.clone(),
                    ..MountSpec::volume_mount(volume, target)
                }),
                (None, true) => options.volumes.push(VolumeSpec {
                    read_only: request.read_only,
                    sub_path: request.sub_path.clone(),
                    ..VolumeSpec::bind_mount(source, target)
                }),
                (None, false) => options.mounts.push(MountSpec {
                    read_only: request.read_only,
                    ..MountSpec::bind_mount(source, target)
                }),
            }
        }
        Ok(())
    }

    /// Refuse a declared host directory that is no longer a directory, before
    /// the volume resolver runs: it would mount a file in the directory's
    /// place, or fail without naming the target. A directory added through
    /// `mount()` also refuses a link, as it did when it was added. A managed
    /// volume is the resolver's to report, by its id.
    pub(crate) fn check_sources(&self) -> BoxliteResult<()> {
        let host_directories = self
            .declarations
            .iter()
            .filter(|(_, request)| request.managed_volume.is_none());
        for (target, request) in host_directories {
            if self.is_cloud_target(target) {
                // Cloud bind mounts are probed with a bounded deadline in
                // `resolve_user_volumes`; skip unbounded host metadata here.
                continue;
            }
            let metadata = if self.is_added(target) {
                // A trailing separator or dot would make the kernel follow a final link.
                std::fs::symlink_metadata(request.source.components().as_path())
            } else {
                std::fs::metadata(&request.source)
            };
            let problem = match metadata {
                Ok(metadata) if metadata.is_dir() => continue,
                Ok(_) => "is not a directory anymore".to_owned(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    "does not exist".to_owned()
                }
                Err(error) => format!("cannot be inspected: {error}"),
            };
            return Err(undeliverable(request, problem));
        }
        Ok(())
    }

    /// Have the guest record the mount the container runtime makes for each
    /// declared host directory or managed volume, so an online removal can
    /// select it. Returns the progress the start confirms for them.
    pub(crate) fn record(
        &self,
        mounts: &mut [ContainerMount],
        advanced: &AdvancedBoxOptions,
    ) -> BTreeMap<String, MountProgress> {
        let permits = advanced.permits_aggregate_mounts();
        let mut confirmed = BTreeMap::new();
        for mount in mounts {
            let Some((target, request)) = normalize_target(&mount.destination).and_then(|target| {
                self.declarations
                    .get(&target)
                    .map(|request| (target, request))
            }) else {
                continue;
            };
            let added = self.is_added(&target);
            // A directory created with the box keeps its static delivery
            // unless the container may detach it.
            if !added && !permits {
                continue;
            }
            let key = uuid::Uuid::new_v4();
            mount.record = Some(MountRecord {
                key: key.to_string(),
                added,
            });
            confirmed.insert(
                target,
                MountProgress {
                    request: request.clone(),
                    state: MountState::Mounted,
                    request_id: key.into_bytes(),
                    export: None,
                    delivered_at_start: true,
                },
            );
        }
        confirmed
    }
}

/// A start cannot use a declared directory. The target leads the message: it
/// is what the caller can query, and remove, while the box is stopped.
fn undeliverable(request: &MountOptions, cause: impl Display) -> BoxliteError {
    BoxliteError::InvalidState(format!(
        "cannot deliver the directory declared at {}: source {} {cause}",
        request.target.display(),
        request.source.display()
    ))
}
impl BoxStore {
    /// The declarations of box `id` and the progress of its current VM run.
    pub(crate) fn mounts(&self, id: &str) -> BoxliteResult<Mounts> {
        let creation = Creation::read(&self.db.conn(), id)?;
        Mounts::load(&self.db.conn(), id, creation)
    }

    /// Whether box `id` declares managed volume `volume` or retains it in the
    /// current VM's delivery progress. No source paths are inspected while
    /// removal holds the registry lock.
    pub(crate) fn declares_volume(
        &self,
        id: &str,
        options: &BoxOptions,
        volume: &str,
    ) -> BoxliteResult<bool> {
        let saved = Saved::load(&self.db.conn(), id)?
            .map(|(_, saved)| saved)
            .unwrap_or_default();
        let changes = &saved.changes;
        let replaced =
            |target: &str| normalize_target(target).is_some_and(|key| changes.contains_key(&key));
        let of_volume = |selector: Option<&str>| selector == Some(volume);
        let created = options.volumes.iter().any(|mount| {
            of_volume(mount.managed_volume.as_deref()) && !replaced(&mount.guest_path)
        }) || options.mounts.iter().any(|mount| {
            mount.mount_type == MountType::Volume
                && of_volume(mount.source.as_deref())
                && !replaced(&mount.target)
        });
        let declared = |request: &MountOptions| of_volume(request.managed_volume.as_deref());
        let in_flight = saved
            .run
            .as_ref()
            .is_some_and(|run| run.targets.values().any(|entry| declared(&entry.request)));
        Ok(created || changes.values().flatten().any(declared) || in_flight)
    }

    /// Apply `change` to the declarations and progress of box `id`, with the
    /// state they were read with, in one write transaction.
    pub(crate) fn update_mounts<T>(
        &self,
        id: &str,
        change: impl FnOnce(&mut Mounts) -> BoxliteResult<T>,
    ) -> BoxliteResult<T> {
        // Before the transaction, so that the inspection in `Creation::read`
        // holds neither the connection nor the database write lock.
        let creation = Creation::read(&self.db.conn(), id)?;
        let mut conn = self.db.conn();
        let tx = db_err!(conn.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let mut mounts = Mounts::load(&tx, id, creation)?;
        let result = change(&mut mounts)?;
        let saved = db_err!(serde_json::to_string(&Saved {
            changes: mounts.changes,
            run: (!mounts.progress.is_empty()).then(|| Run {
                pid: mounts.state.pid.unwrap_or_default(),
                started_at: mounts.state.started_at,
                targets: mounts.progress,
            }),
        }))?;
        Self::write_state(&tx, id, &mounts.state, Some(&saved))?;
        db_err!(tx.commit())?;
        Ok(result)
    }
}
