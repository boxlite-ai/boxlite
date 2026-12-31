//! OpenSpec PR-3: stopped changes against real admission and SQLite. The
//! running paths are verified on KVM in `tests/runtime_mounts.rs`.

use std::path::{Path, PathBuf};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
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
        Self::with_options(status, |options| options.mounts = mounts)
    }

    /// A native box with its locks allocated, created with legacy `volumes`.
    pub(crate) fn with_legacy_volumes(status: BoxStatus, volumes: Vec<VolumeSpec>) -> Self {
        Self::with_options(status, |options| options.volumes = volumes)
    }

    /// A native box with its locks allocated, created with the options that
    /// `customize` sets on the defaults.
    fn with_options(status: BoxStatus, customize: impl FnOnce(&mut BoxOptions)) -> Self {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = RuntimeImpl::new_for_test_with_features(
            BoxliteOptions {
                home_dir: home.path().into(),
                image_registries: vec![],
                ..Default::default()
            },
            ExperimentalFeatures::default(),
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
        let mut options = BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            ..Default::default()
        };
        customize(&mut options);
        let config = BoxConfig {
            id: id.clone(),
            name: None,
            created_at: Utc::now(),
            container: ContainerRuntimeConfig {
                id: ContainerID::new(),
            },
            options,
            network_policy: None,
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
        mounts.apply_to_boot(&mut options).unwrap();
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

/// The options the box's next start boots with, or its refusal.
fn next_options(fx: &Fixture) -> BoxliteResult<BoxOptions> {
    let mut options = fx.config.options.clone();
    fx.reopened()
        .mounts(fx.id.as_str())?
        .apply_to_boot(&mut options)?;
    Ok(options)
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
async fn a_volume_request_is_checked_before_anything_is_declared() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    let volumes = &fx.runtime.local_volume_store;
    let volume = volumes.create(Some("data")).unwrap();
    let request = volume_request("data", "/data");
    for invalid in [
        MountOptions {
            source: fx.source.clone(),
            ..request.clone()
        },
        MountOptions {
            managed_volume: None,
            ..request.clone()
        },
        MountOptions {
            sub_path: Some(String::new()),
            ..fx.request()
        },
        MountOptions {
            sub_path: Some("../escape".into()),
            ..fx.request()
        },
        MountOptions {
            sub_path: Some(String::new()),
            ..request.clone()
        },
        MountOptions {
            sub_path: Some("../escape".into()),
            ..request.clone()
        },
    ] {
        assert!(matches!(
            bx.mount_add(invalid).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
    assert!(matches!(
        bx.mount_add(volume_request("missing-volume", "/data"))
            .await,
        Err(BoxliteError::NotFound(_))
    ));
    assert!(bx.mount_list().await.unwrap().is_empty());

    let added = bx.mount_add(request).await.unwrap();
    assert_eq!(added.managed_volume.as_deref(), Some(volume.id.as_str()));
    assert_eq!(added.state, MountState::Configured);
    let boot = next_options(&fx).unwrap();
    assert_eq!(boot.mounts[0].mount_type, MountType::Volume);
    assert_eq!(boot.mounts[0].source.as_deref(), Some(volume.id.as_str()));
    assert!(matches!(
        bx.mount_add(volume_request(&volume.id, "/again")).await,
        Err(BoxliteError::InvalidState(_))
    ));
    assert!(matches!(
        volumes.remove(&volume.id, false),
        Err(BoxliteError::InvalidState(_))
    ));
    bx.mount_remove(Path::new("/data")).await.unwrap();
    assert!(next_options(&fx).unwrap().mounts.is_empty());
    volumes.remove(&volume.id, false).unwrap();
}

#[tokio::test]
async fn duplicate_creation_binds_keep_last_source() {
    let first = tempfile::tempdir_in("/tmp").unwrap();
    let second = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_mounts(
        BoxStatus::Stopped,
        vec![
            MountSpec::bind_mount(first.path().to_str().unwrap(), WORK),
            MountSpec::bind_mount(second.path().to_str().unwrap(), WORK),
        ],
    );
    let entry = fx
        .handle()
        .mount_get(Path::new(WORK))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entry.source, second.path());
}

#[tokio::test]
async fn a_volume_sub_path_validates_symlinks_existence_and_promotes_legacy_boot() {
    use std::os::unix::fs::symlink;

    let bind_dir = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::new(BoxStatus::Stopped);
    let volumes = &fx.runtime.local_volume_store;
    let volume = volumes.create(Some("workspace")).unwrap();
    let payload = volumes.payload_dir(&volume.id);
    std::fs::create_dir_all(payload.join("team/backend")).unwrap();
    std::fs::write(payload.join("team/file"), b"not-a-dir").unwrap();
    symlink(bind_dir.path(), payload.join("team/escape")).unwrap();

    let bx = fx.handle();
    let with_sub = |sub: &str, target: &str| MountOptions {
        sub_path: Some(sub.into()),
        ..volume_request("workspace", target)
    };
    assert!(matches!(
        bx.mount_add(with_sub("team/missing", "/work")).await,
        Err(BoxliteError::NotFound(_))
    ));
    for bad in [
        "team/escape",
        "team/file",
        "/abs",
        "team/",
        "team/../backend",
    ] {
        assert!(
            matches!(
                bx.mount_add(with_sub(bad, "/work")).await,
                Err(BoxliteError::InvalidArgument(_))
            ),
            "expected InvalidArgument for sub_path {bad:?}"
        );
    }
    assert!(bx.mount_list().await.unwrap().is_empty());

    let added = bx
        .mount_add(with_sub("team/backend", "/work"))
        .await
        .unwrap();
    assert_eq!(added.managed_volume.as_deref(), Some(volume.id.as_str()));
    assert_eq!(added.sub_path.as_deref(), Some("team/backend"));
    assert_eq!(added.state, MountState::Configured);

    // A second mount of the same volume (even at a different sub_path) is refused.
    std::fs::create_dir_all(payload.join("team/other")).unwrap();
    assert!(matches!(
        bx.mount_add(with_sub("team/other", "/other")).await,
        Err(BoxliteError::InvalidState(_))
    ));

    // Typed boot keeps sub_path on the MountSpec.
    let boot = next_options(&fx).unwrap();
    assert_eq!(boot.mounts.len(), 1);
    assert_eq!(boot.mounts[0].mount_type, MountType::Volume);
    assert_eq!(boot.mounts[0].source.as_deref(), Some(volume.id.as_str()));
    assert_eq!(boot.mounts[0].sub_path.as_deref(), Some("team/backend"));

    // Legacy `-v` box options promote to MountSpec in memory so sub_path survives restart.
    let mut legacy_options = BoxOptions {
        volumes: vec![crate::runtime::options::VolumeSpec::bind_mount(
            bind_dir.path().to_str().unwrap(),
            "/legacy",
        )],
        ..Default::default()
    };
    fx.reopened()
        .mounts(fx.id.as_str())
        .unwrap()
        .apply_to_boot(&mut legacy_options)
        .unwrap();
    assert!(legacy_options.volumes.is_empty());
    assert_eq!(legacy_options.mounts.len(), 2);
    let promoted_vol = legacy_options
        .mounts
        .iter()
        .find(|m| m.target == "/work")
        .unwrap();
    assert_eq!(promoted_vol.mount_type, MountType::Volume);
    assert_eq!(promoted_vol.source.as_deref(), Some(volume.id.as_str()));
    assert_eq!(promoted_vol.sub_path.as_deref(), Some("team/backend"));
}

#[tokio::test]
async fn cloud_overlap_uses_the_export_root_even_when_the_sub_path_is_missing() {
    let cloud = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_legacy_volumes(
        BoxStatus::Stopped,
        vec![VolumeSpec::cloud_bind_mount(
            cloud.path().to_str().unwrap(),
            "/cloud",
            "missing",
            false,
        )],
    );
    let bx = fx.handle();
    let sibling = cloud.path().join("sibling");
    std::fs::create_dir(&sibling).unwrap();
    let request = MountOptions {
        source: sibling,
        ..fx.request()
    };
    assert!(matches!(
        bx.mount_add(request).await,
        Err(BoxliteError::InvalidState(_))
    ));
    bx.mount_add(fx.request()).await.unwrap();
}

#[tokio::test]
async fn host_sub_path_requires_removing_typed_creation_mounts_first() {
    let data = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_mounts(
        BoxStatus::Stopped,
        vec![MountSpec::bind_mount(
            data.path().to_str().unwrap(),
            "/data",
        )],
    );
    let bx = fx.handle();
    let request = MountOptions {
        sub_path: Some("team".into()),
        ..fx.request()
    };
    assert!(matches!(
        bx.mount_add(request.clone()).await,
        Err(BoxliteError::InvalidState(_))
    ));
    assert_eq!(next_options(&fx).unwrap().mounts[0].target, "/data");
    bx.mount_remove(Path::new("/data")).await.unwrap();
    bx.mount_add(request).await.unwrap();
    assert_eq!(next_options(&fx).unwrap().volumes[0].guest_path, WORK);
}

#[tokio::test]
async fn host_and_managed_sub_paths_are_rejected_in_either_order() {
    for host_first in [true, false] {
        let fx = Fixture::new(BoxStatus::Stopped);
        let volumes = &fx.runtime.local_volume_store;
        let volume = volumes.create(Some("data")).unwrap();
        std::fs::create_dir(volumes.payload_dir(&volume.id).join("team")).unwrap();
        let host = MountOptions {
            sub_path: Some("team".into()),
            ..fx.request()
        };
        let managed = MountOptions {
            sub_path: Some("team".into()),
            ..volume_request("data", "/data")
        };
        let (first, second) = if host_first {
            (host, managed)
        } else {
            (managed, host)
        };
        let bx = fx.handle();
        let added = bx.mount_add(first).await.unwrap();
        assert!(matches!(
            bx.mount_add(second).await,
            Err(BoxliteError::InvalidState(_))
        ));
        assert_eq!(
            fx.reopened().mounts(fx.id.as_str()).unwrap().visible(),
            [added]
        );
    }
}

#[tokio::test]
async fn a_managed_sub_path_is_rejected_before_saving_beside_a_cloud_volume() {
    let cloud_root = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_legacy_volumes(
        BoxStatus::Stopped,
        vec![VolumeSpec::cloud_bind_mount(
            cloud_root.path().to_str().unwrap(),
            "/cloud",
            "team",
            true,
        )],
    );
    let volumes = &fx.runtime.local_volume_store;
    let volume = volumes.create(Some("data")).unwrap();
    std::fs::create_dir_all(volumes.payload_dir(&volume.id).join("team/backend")).unwrap();
    let bx = fx.handle();
    let request = MountOptions {
        sub_path: Some("team/backend".into()),
        ..volume_request("data", WORK)
    };
    assert!(matches!(
        bx.mount_add(request.clone()).await,
        Err(BoxliteError::InvalidState(_))
    ));
    assert_eq!(bx.mount_get(Path::new(WORK)).await.unwrap(), None);
    let boot = next_options(&fx).unwrap();
    assert!(boot.mounts.is_empty());
    assert_eq!(boot.volumes.len(), 1);
    assert!(boot.volumes[0].has_cloud_compat_marker());
    assert_eq!(boot.volumes[0].guest_path, "/cloud");
    assert_eq!(boot.volumes[0].sub_path.as_deref(), Some("team"));

    bx.mount_remove(Path::new("/cloud")).await.unwrap();
    bx.mount_add(request).await.unwrap();
    let boot = next_options(&fx).unwrap();
    assert!(boot.volumes.is_empty());
    assert_eq!(boot.mounts.len(), 1);
    assert_eq!(boot.mounts[0].mount_type, MountType::Volume);
    assert_eq!(boot.mounts[0].source.as_deref(), Some(volume.id.as_str()));
    assert_eq!(boot.mounts[0].sub_path.as_deref(), Some("team/backend"));
}

#[tokio::test]
async fn host_bind_mount_supports_sub_path_and_cloud_creation_round_trips() {
    let cloud_root = tempfile::tempdir_in("/tmp").unwrap();
    let fx = Fixture::with_legacy_volumes(
        BoxStatus::Stopped,
        vec![VolumeSpec::cloud_bind_mount(
            cloud_root.path().to_str().unwrap(),
            "/cloud",
            "initial/sub",
            true,
        )],
    );
    let bx = fx.handle();

    // Creation-time cloud bind mount is exposed as a host directory mount with sub_path,
    // never misclassified as a managed volume with an empty ID.
    let listed = bx.mount_list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].managed_volume, None);
    assert_eq!(listed[0].source, cloud_root.path());
    assert_eq!(listed[0].target, Path::new("/cloud"));
    assert_eq!(listed[0].sub_path.as_deref(), Some("initial/sub"));
    assert!(listed[0].read_only);

    // Runtime host bind mount with sub_path: RW creates missing subpath, RO rejects missing subpath.
    let second_root = tempfile::tempdir_in("/tmp").unwrap();
    let ro_missing = MountOptions {
        source: second_root.path().to_path_buf(),
        managed_volume: None,
        sub_path: Some("missing/dir".into()),
        target: PathBuf::from("/ro-missing"),
        read_only: true,
    };
    assert!(matches!(
        bx.mount_add(ro_missing).await,
        Err(BoxliteError::NotFound(_))
    ));
    assert!(!second_root.path().join("missing").exists());

    let rw_create = MountOptions {
        source: second_root.path().to_path_buf(),
        managed_volume: None,
        sub_path: Some("team/app".into()),
        target: PathBuf::from(WORK),
        read_only: false,
    };
    let added = bx.mount_add(rw_create).await.unwrap();
    assert_eq!(added.managed_volume, None);
    assert_eq!(added.sub_path.as_deref(), Some("team/app"));
    assert!(second_root.path().join("team/app").is_dir());

    // Only the creation mount uses the cloud backend.
    let boot = next_options(&fx).unwrap();
    assert!(boot.mounts.is_empty());
    assert_eq!(boot.volumes.len(), 2);
    let work_vol = boot.volumes.iter().find(|v| v.guest_path == WORK).unwrap();
    assert!(!work_vol.cloud_volume);
    assert_eq!(work_vol.managed_volume, None);
    assert_eq!(work_vol.sub_path.as_deref(), Some("team/app"));
}

#[tokio::test]
async fn sibling_host_sub_paths_boot_as_separate_local_directories() {
    let fx = Fixture::new(BoxStatus::Stopped);
    let bx = fx.handle();
    let siblings = [("a", "/first", false), ("b", "/second", true)];
    for (sub_path, target, read_only) in siblings {
        std::fs::create_dir(fx.source.join(sub_path)).unwrap();
        bx.mount_add(MountOptions {
            target: target.into(),
            sub_path: Some(sub_path.into()),
            read_only,
            ..fx.request()
        })
        .await
        .unwrap();
    }

    let state = fx.runtime.box_manager.update_box(&fx.id).unwrap();
    let (_, ctx) =
        crate::litebox::init::BoxBuilder::new(fx.runtime.clone(), fx.config, state, None)
            .unwrap()
            .prepare_context()
            .unwrap();
    let options = &ctx.config.options;
    assert!(options.mounts.is_empty());
    assert_eq!(options.volumes.len(), 2);
    for (sub_path, target, read_only) in siblings {
        let bind = options
            .volumes
            .iter()
            .find(|v| v.guest_path == target)
            .unwrap();
        assert!(!bind.cloud_volume);
        assert_eq!(bind.managed_volume, None);
        assert_eq!(Path::new(&bind.host_path), fx.source);
        assert_eq!(bind.sub_path.as_deref(), Some(sub_path));
        assert_eq!(bind.read_only, read_only);
    }
}
