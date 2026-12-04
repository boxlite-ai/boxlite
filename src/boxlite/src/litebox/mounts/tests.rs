//! OpenSpec PR-3: stopped changes against real admission and SQLite. The
//! running paths are verified on KVM in `tests/runtime_mounts.rs`.

use std::path::{Path, PathBuf};

use boxlite_shared::errors::BoxliteError;
use chrono::Utc;

use crate::BoxID;
use crate::db::{BoxStore, Database, Mounts};
use crate::experimental::ExperimentalFeatures;
use crate::litebox::box_impl::BoxImpl;
use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
use crate::litebox::state::{BoxState, BoxStatus};
use crate::runtime::id::BoxIDMint;
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, MountSpec, MountType, RootfsSpec, VolumeSpec,
};
use crate::runtime::rt_impl::{RuntimeImpl, SharedRuntimeImpl};
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;

use super::{MountOptions, MountState};

const WORK: &str = "/work";

pub(crate) struct Fixture {
    /// Keeps the runtime's home alive.
    _home: tempfile::TempDir,
    pub(crate) runtime: SharedRuntimeImpl,
    pub(crate) id: BoxID,
    pub(crate) config: BoxConfig,
    pub(crate) source: PathBuf,
}

impl Fixture {
    pub(crate) fn new(status: BoxStatus) -> Self {
        Self::with_mounts(status, Vec::new())
    }

    /// A native box with its locks allocated, created with `mounts`.
    pub(crate) fn with_mounts(status: BoxStatus, mounts: Vec<MountSpec>) -> Self {
        Self::with(status, |_| BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            mounts,
            ..Default::default()
        })
    }

    /// A native box with its locks allocated, created with `options`, which
    /// may name a volume of the runtime it is created in.
    pub(crate) fn with(
        status: BoxStatus,
        options: impl FnOnce(&SharedRuntimeImpl) -> BoxOptions,
    ) -> Self {
        Self::with_features(
            status,
            options,
            ExperimentalFeatures::parse("native-vmm").unwrap(),
        )
    }

    /// [`Fixture::with`] under the runtime's experimental `features`.
    fn with_features(
        status: BoxStatus,
        options: impl FnOnce(&SharedRuntimeImpl) -> BoxOptions,
        features: ExperimentalFeatures,
    ) -> Self {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test_with_features(
            BoxliteOptions {
                home_dir: home.path().into(),
                image_registries: vec![],
                ..Default::default()
            },
            features,
        )
        .unwrap();
        let source = home.path().join("data");
        std::fs::create_dir(&source).unwrap();
        let lock_id = runtime.lock_manager.allocate().unwrap();
        runtime
            .disk_lock_manager
            .allocate_and_retrieve(lock_id)
            .unwrap();
        let mut state = BoxState::new();
        state.set_lock_id(lock_id);
        state.status = status;
        if matches!(status, BoxStatus::Paused | BoxStatus::Running) {
            state.set_pid(Some(4242));
        }
        let id = BoxIDMint::mint();
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options: options(&runtime),
            engine_kind: VmmKind::Native,
            box_home: runtime.layout.boxes_dir().join(id.as_str()),
        };
        runtime.box_manager.add_box(&config, &state).unwrap();
        Self {
            _home: home,
            runtime,
            id,
            config,
            source,
        }
    }

    /// The store as another process opens it.
    fn reopened(&self) -> BoxStore {
        BoxStore::new(Database::open(&self.runtime.layout.db_dir().join("boxlite.db")).unwrap())
    }

    pub(crate) fn handle(&self) -> BoxImpl {
        BoxImpl::new(
            self.config.clone(),
            self.runtime.box_manager.update_box(&self.id).unwrap(),
            self.runtime.clone(),
            self.runtime.shutdown_token.child_token(),
        )
    }

    pub(crate) fn request(&self) -> MountOptions {
        MountOptions {
            source: self.source.clone(),
            target: WORK.into(),
            read_only: false,
            managed_volume: None,
            sub_path: None,
        }
    }

    /// Whether the options of the next start carry a declaration at `WORK`.
    fn boots_with(&self, mounts: &Mounts) -> bool {
        let mut options = self.config.options.clone();
        mounts.apply_to_boot(&mut options);
        options.mounts.iter().any(|mount| mount.target == WORK)
            || options
                .volumes
                .iter()
                .any(|volume| volume.guest_path == WORK)
    }
}

/// A managed volume at `target`, instead of a host directory.
fn volume_request(selector: &str, target: &str) -> MountOptions {
    MountOptions {
        source: PathBuf::new(),
        target: target.into(),
        read_only: false,
        managed_volume: Some(selector.into()),
        sub_path: None,
    }
}

/// The options the box's next start boots with.
fn next_options(fx: &Fixture) -> BoxOptions {
    let mut options = fx.config.options.clone();
    fx.reopened()
        .mounts(fx.id.as_str())
        .unwrap()
        .apply_to_boot(&mut options);
    options
}

#[tokio::test]
async fn stopped_changes_are_persistent_and_do_not_start_a_vm() {
    for status in [BoxStatus::Configured, BoxStatus::Stopped] {
        let fx = Fixture::new(status);
        let bx = fx.handle();
        assert!(bx.mount_get(Path::new(WORK)).await.unwrap().is_none());
        let added = bx.mount_add(fx.request()).await.unwrap();
        assert_eq!(added.state, MountState::Configured);
        assert_eq!(
            bx.mount_list().await.unwrap().as_slice(),
            std::slice::from_ref(&added)
        );
        assert_eq!(
            fx.reopened().mounts(fx.id.as_str()).unwrap().lookup(WORK),
            Some(added)
        );
        assert!(fx.boots_with(&fx.reopened().mounts(fx.id.as_str()).unwrap()));
        let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
        assert_eq!((state.status, state.pid), (status, None));
        assert!(matches!(
            bx.mount_add(fx.request()).await,
            Err(BoxliteError::InvalidState(_))
        ));

        // A declaration whose source is gone still goes.
        std::fs::remove_dir(&fx.source).unwrap();
        bx.mount_remove(Path::new(WORK)).await.unwrap();
        assert!(bx.mount_get(Path::new(WORK)).await.unwrap().is_none());
        let mounts = fx.reopened().mounts(fx.id.as_str()).unwrap();
        assert!(mounts.lookup(WORK).is_none() && !fx.boots_with(&mounts));
        assert!(matches!(
            bx.mount_remove(Path::new(WORK)).await,
            Err(BoxliteError::NotFound(_))
        ));
    }
}

#[tokio::test]
async fn paused_unsupported_and_unsafe_changes_are_refused() {
    let fx = Fixture::new(BoxStatus::Paused);
    let refused = [
        fx.handle().mount_add(fx.request()).await.map(|_| ()),
        fx.handle().mount_remove(Path::new(WORK)).await,
    ];
    assert!(
        refused
            .iter()
            .all(|result| matches!(result, Err(BoxliteError::InvalidState(_))))
    );

    let mut fx = Fixture::new(BoxStatus::Stopped);
    for target in ["/", "relative", "/a/../b"] {
        let request = MountOptions {
            target: target.into(),
            ..fx.request()
        };
        assert!(matches!(
            fx.handle().mount_add(request).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
    let request = MountOptions {
        source: fx.source.join("missing"),
        ..fx.request()
    };
    assert!(matches!(
        fx.handle().mount_add(request).await,
        Err(BoxliteError::NotFound(_))
    ));
    fx.config.engine_kind = VmmKind::Libkrun;
    assert!(matches!(
        fx.handle().mount_add(fx.request()).await,
        Err(BoxliteError::Unsupported(_))
    ));
    fx.config.engine_kind = VmmKind::Native;
    fx.config.options.advanced.set_privileged(true);
    assert!(matches!(
        fx.handle().mount_add(fx.request()).await,
        Err(BoxliteError::Unsupported(_))
    ));
    assert!(
        fx.reopened()
            .mounts(fx.id.as_str())
            .unwrap()
            .visible()
            .is_empty()
    );
}

#[tokio::test]
async fn an_added_source_is_refused_once_it_is_a_link_in_any_spelling() {
    for slash in ["", "/"] {
        let fx = Fixture::new(BoxStatus::Stopped);
        let real = fx._home.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let request = MountOptions {
            source: PathBuf::from(format!("{}{slash}", fx.source.display())),
            ..fx.request()
        };
        fx.handle().mount_add(request).await.unwrap();
        std::fs::remove_dir(&fx.source).unwrap();
        std::os::unix::fs::symlink(&real, &fx.source).unwrap();
        let error = fx
            .reopened()
            .mounts(fx.id.as_str())
            .unwrap()
            .check_sources()
            .unwrap_err();
        assert!(matches!(error, BoxliteError::InvalidState(_)), "{error}");
    }
}

#[tokio::test]
async fn a_source_that_overlaps_a_delivered_directory_is_refused() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    let (parent, sibling) = (fx.source.join("parent"), fx.source.join("sibling"));
    let child = parent.join("child");
    for directory in [&parent, &child, &sibling] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let add = |source: &Path, target: &str| MountOptions {
        source: source.into(),
        target: target.into(),
        read_only: false,
        managed_volume: None,
        sub_path: None,
    };
    bx.mount_add(add(&parent, "/parent")).await.unwrap();

    // The same directory, below it, and above it: the next start could not
    // deliver the two as separate shares.
    std::os::unix::fs::symlink(&parent, fx.source.join("alias")).unwrap();
    for (source, target) in [
        (parent.clone(), "/again"),
        (child.clone(), "/child"),
        (fx.source.join("alias/child"), "/alias"),
        (fx.source.clone(), "/above"),
    ] {
        let error = bx.mount_add(add(&source, target)).await.unwrap_err();
        assert!(
            matches!(error, BoxliteError::InvalidState(_)) && error.to_string().contains("/parent"),
            "{target}: {error}"
        );
        assert_eq!(bx.mount_get(Path::new(target)).await.unwrap(), None);
    }

    // A directory beside it is delivered on its own.
    let sibling = bx.mount_add(add(&sibling, "/sibling")).await.unwrap();
    assert_eq!(sibling.state, MountState::Configured);
    assert_eq!(bx.mount_list().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_target_at_or_around_the_containers_own_mounts_is_refused() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    // The target is normalized first; the full matrix lives with the shared helper.
    for target in ["/dev/", "/tmp/work"] {
        let request = MountOptions {
            target: target.into(),
            ..fx.request()
        };
        let error = bx.mount_add(request).await.unwrap_err();
        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{target}: {error}"
        );
    }

    // A path that only shares the spelling is another directory.
    let beside = MountOptions {
        target: "/tmpwork".into(),
        ..fx.request()
    };
    assert_eq!(
        bx.mount_add(beside).await.unwrap().state,
        MountState::Configured
    );
    assert_eq!(bx.mount_list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_target_with_a_mount_below_it_is_refused() {
    let data = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_mounts(
        BoxStatus::Stopped,
        vec![MountSpec::bind_mount(
            data.path().to_str().unwrap(),
            "/work/inner",
        )],
    );
    let bx = fx.handle();
    // Applied after the box's own mounts, the directory would cover this one.
    let request = MountOptions {
        target: "/work".into(),
        ..fx.request()
    };
    let error = bx.mount_add(request).await.unwrap_err();
    assert!(
        matches!(error, BoxliteError::InvalidState(_)) && error.to_string().contains("/work/inner"),
        "{error}"
    );
    assert_eq!(bx.mount_get(Path::new("/work")).await.unwrap(), None);

    // Below that mount, nothing is covered.
    let request = MountOptions {
        target: "/work/inner/deeper".into(),
        ..fx.request()
    };
    assert_eq!(
        bx.mount_add(request).await.unwrap().state,
        MountState::Configured
    );
}

#[tokio::test]
async fn a_target_below_a_file_the_box_was_created_with_is_refused() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let file = home.path().join("config");
    std::fs::write(&file, b"static").unwrap();
    let fx = Fixture::with_mounts(
        BoxStatus::Stopped,
        vec![MountSpec::bind_mount(file.to_str().unwrap(), "/config")],
    );
    let bx = fx.handle();
    // The file's mount leaves no path to mount a directory at.
    for target in ["/config/cache", "/config/deeper/still"] {
        let request = MountOptions {
            target: target.into(),
            ..fx.request()
        };
        let error = bx.mount_add(request).await.unwrap_err();
        assert!(
            matches!(error, BoxliteError::InvalidState(_)) && error.to_string().contains("/config"),
            "{target}: {error}"
        );
        assert_eq!(bx.mount_get(Path::new(target)).await.unwrap(), None);
    }

    // A path that only shares the spelling is another directory.
    let request = MountOptions {
        target: "/config-cache".into(),
        ..fx.request()
    };
    assert_eq!(
        bx.mount_add(request).await.unwrap().state,
        MountState::Configured
    );
}

#[tokio::test]
async fn a_creation_volume_is_listed_and_removable_while_stopped() {
    for legacy in [false, true] {
        let mut created = None;
        let fx = Fixture::with(BoxStatus::Stopped, |runtime| {
            created = Some(runtime.local_volume_store.create(Some("data")).unwrap().id);
            let id = created.as_deref().unwrap();
            if legacy {
                BoxOptions {
                    volumes: vec![VolumeSpec::managed_volume(id, "/data")],
                    ..Default::default()
                }
            } else {
                let mut mount = MountSpec::volume_mount(id, "/data");
                mount.sub_path = Some("team/backend".to_string());
                BoxOptions {
                    mounts: vec![mount],
                    ..Default::default()
                }
            }
        });
        let id = created.unwrap();
        let bx = fx.handle();
        let listed = bx
            .mount_get(Path::new("/data"))
            .await
            .unwrap()
            .expect("the creation volume is declared");
        assert_eq!(
            (
                listed.managed_volume.as_deref(),
                listed.sub_path.as_deref(),
                listed.state,
            ),
            (
                Some(id.as_str()),
                (!legacy).then_some("team/backend"),
                MountState::Configured,
            )
        );
        assert_eq!(bx.mount_list().await.unwrap(), [listed]);

        // As created, the next start carries the volume.
        let options = next_options(&fx);
        assert_eq!(
            (
                options
                    .volumes
                    .iter()
                    .map(|volume| volume.managed_volume.as_deref())
                    .collect::<Vec<_>>(),
                options
                    .mounts
                    .iter()
                    .map(|mount| (mount.source.as_deref(), mount.sub_path.as_deref()))
                    .collect::<Vec<_>>(),
            ),
            if legacy {
                (vec![Some(id.as_str())], vec![])
            } else {
                (vec![], vec![(Some(id.as_str()), Some("team/backend"))])
            }
        );

        // Declared, the volume is held by the box.
        let error = fx
            .runtime
            .local_volume_store
            .remove(&id, false)
            .unwrap_err();
        assert!(
            matches!(error, BoxliteError::InvalidState(_))
                && error.to_string().contains(fx.id.as_str()),
            "{error}"
        );
        bx.mount_remove(Path::new("/data")).await.unwrap();
        assert!(bx.mount_get(Path::new("/data")).await.unwrap().is_none());
        let options = next_options(&fx);
        assert!(options.volumes.is_empty() && options.mounts.is_empty());
        assert!(matches!(
            bx.mount_remove(Path::new("/data")).await,
            Err(BoxliteError::NotFound(_))
        ));
        let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
        assert_eq!((state.status, state.pid), (BoxStatus::Stopped, None));
        // With the declaration gone, the volume is free.
        fx.runtime.local_volume_store.remove(&id, false).unwrap();
    }
}

#[tokio::test]
async fn typed_sources_share_legacy_declarations() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    fx.runtime.local_volume_store.create(Some("data")).unwrap();
    for (mount_type, source, legacy) in [
        (MountType::Bind, fx.source.clone(), fx.request()),
        (
            MountType::Volume,
            PathBuf::from("data"),
            volume_request("data", WORK),
        ),
    ] {
        let typed = MountSpec {
            mount_type,
            source: Some(source.into_os_string().into_string().unwrap()),
            target: WORK.into(),
            read_only: false,
            sub_path: None,
        };
        typed.validate().unwrap();
        let added = bx.mount_add(typed.into()).await.unwrap();
        assert_eq!(
            bx.mount_get(Path::new(WORK)).await.unwrap(),
            Some(added.clone())
        );
        bx.mount_remove(Path::new(WORK)).await.unwrap();
        let compatible = bx.mount_add(legacy).await.unwrap();
        assert_eq!(added, compatible);
        bx.mount_remove(Path::new(WORK)).await.unwrap();

        let spec = MountSpec {
            mount_type,
            source: None,
            target: WORK.into(),
            read_only: false,
            sub_path: None,
        };
        assert!(matches!(
            bx.mount_add(spec.into()).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
        assert!(bx.mount_list().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_volume_request_is_checked_before_anything_is_declared() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    let volume = fx.runtime.local_volume_store.create(Some("data")).unwrap();

    // Exactly one source, and no sub_path.
    for request in [
        MountOptions {
            source: fx.source.clone(),
            ..volume_request("data", "/data")
        },
        MountOptions {
            managed_volume: None,
            ..volume_request("data", "/data")
        },
        MountOptions {
            sub_path: Some("team".into()),
            ..volume_request("data", "/data")
        },
    ] {
        let error = bx.mount_add(request).await.unwrap_err();
        assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
    }
    // A missing volume names nothing to open.
    assert!(matches!(
        bx.mount_add(volume_request("missing-volume", "/data"))
            .await,
        Err(BoxliteError::NotFound(_))
    ));
    assert!(bx.mount_list().await.unwrap().is_empty());

    // A stopped add keeps the volume's id, and the next start names it.
    let added = bx.mount_add(volume_request("data", "/data")).await.unwrap();
    assert_eq!(
        (added.state, added.managed_volume.as_deref()),
        (MountState::Configured, Some(volume.id.as_str()))
    );
    assert!(matches!(
        next_options(&fx).mounts.as_slice(),
        [MountSpec {
            mount_type: MountType::Volume,
            target,
            read_only: false,
            sub_path: None,
            source,
        }] if target == "/data" && source.as_deref() == Some(volume.id.as_str())
    ));

    // The box already mounts the volume, whatever other target is asked for.
    let error = bx
        .mount_add(volume_request(&volume.id, "/again"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::InvalidState(_)) && error.to_string().contains("/data"),
        "{error}"
    );
    assert!(bx.mount_get(Path::new("/again")).await.unwrap().is_none());

    // A box created in the legacy format gets the volume there too.
    let mut fx = Fixture::with(BoxStatus::Stopped, |_| BoxOptions {
        volumes: vec![VolumeSpec::bind_mount("/srv/data", "/srv")],
        ..Default::default()
    });
    let volume = fx.runtime.local_volume_store.create(Some("data")).unwrap();
    fx.handle()
        .mount_add(volume_request(&volume.id, "/data"))
        .await
        .unwrap();
    assert!(matches!(
        next_options(&fx).volumes.as_slice(),
        [_, VolumeSpec {
            managed_volume: Some(id),
            guest_path,
            host_path,
            read_only: false,
        }] if id == &volume.id && guest_path == "/data" && host_path.is_empty()
    ));

    // Admission comes first: an unsupported box refuses a volume it never resolves.
    fx.config.engine_kind = VmmKind::Libkrun;
    assert!(matches!(
        fx.handle()
            .mount_add(volume_request("missing-volume", "/late"))
            .await,
        Err(BoxliteError::Unsupported(_))
    ));
    fx.config.engine_kind = VmmKind::Native;
    fx.config.options.advanced.set_privileged(true);
    assert!(matches!(
        fx.handle()
            .mount_add(volume_request("missing-volume", "/late"))
            .await,
        Err(BoxliteError::Unsupported(_))
    ));
}

#[tokio::test]
async fn a_disabled_flag_refuses_volumes_like_directories() {
    let fx = Fixture::with_features(
        BoxStatus::Stopped,
        |_| BoxOptions::default(),
        ExperimentalFeatures::default(),
    );
    let bx = fx.handle();
    let directory = bx.mount_add(fx.request()).await.unwrap_err();
    let volume = bx
        .mount_add(volume_request("missing-volume", WORK))
        .await
        .unwrap_err();

    assert!(matches!(directory, BoxliteError::Config(_)), "{directory}");
    assert_eq!(volume.to_string(), directory.to_string());
    assert!(!fx.boots_with(&fx.reopened().mounts(fx.id.as_str()).unwrap()));
}

#[tokio::test]
async fn a_privileged_box_keeps_its_creation_volume() {
    for status in [BoxStatus::Stopped, BoxStatus::Running] {
        let mut created = None;
        let mut fx = Fixture::with(status, |runtime| {
            created = Some(runtime.local_volume_store.create(Some("data")).unwrap().id);
            BoxOptions {
                mounts: vec![MountSpec::volume_mount(
                    created.as_deref().unwrap(),
                    "/data",
                )],
                ..Default::default()
            }
        });
        fx.config.options.advanced.set_privileged(true);

        let error = fx
            .handle()
            .mount_remove(Path::new("/data"))
            .await
            .unwrap_err();
        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error}");
        assert_eq!(
            fx.handle()
                .mount_get(Path::new("/data"))
                .await
                .unwrap()
                .map(|mount| mount.managed_volume),
            Some(created)
        );
    }
}

#[tokio::test]
async fn a_volume_mounted_through_mount_cannot_be_deleted() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let volume = fx.runtime.local_volume_store.create(Some("data")).unwrap();
    fx.handle()
        .mount_add(volume_request(&volume.id, "/data"))
        .await
        .unwrap();

    let error = fx
        .runtime
        .local_volume_store
        .remove(&volume.id, false)
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::InvalidState(_))
            && error.to_string().contains(fx.id.as_str()),
        "{error}"
    );
    fx.handle().mount_remove(Path::new("/data")).await.unwrap();
    fx.runtime
        .local_volume_store
        .remove(&volume.id, false)
        .unwrap();
}

#[tokio::test]
async fn a_box_without_a_state_row_is_judged_by_its_creation_mounts() {
    let mut held = None;
    let fx = Fixture::with(BoxStatus::Stopped, |runtime| {
        held = Some(runtime.local_volume_store.create(Some("held")).unwrap().id);
        BoxOptions {
            mounts: vec![MountSpec::volume_mount(held.as_deref().unwrap(), "/data")],
            ..Default::default()
        }
    });
    let held = held.unwrap();
    // A configuration may be kept without a state row.
    fx.reopened()
        .db()
        .conn()
        .execute("DELETE FROM box_state WHERE id = ?1", [fx.id.as_str()])
        .unwrap();

    let free = fx.runtime.local_volume_store.create(Some("free")).unwrap();
    fx.runtime
        .local_volume_store
        .remove(&free.id, false)
        .unwrap();
    let error = fx
        .runtime
        .local_volume_store
        .remove(&held, false)
        .unwrap_err();
    assert!(
        matches!(error, BoxliteError::InvalidState(_))
            && error.to_string().contains(fx.id.as_str()),
        "{error}"
    );
}
