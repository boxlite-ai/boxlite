use super::tests::{RecordingStopHandler, commit_test_box};
use super::*;
use crate::disk::{Disk, DiskFormat};
use crate::images::ResolvedImage;
use crate::images::test_support::registry_serving;
use crate::litebox::config::ContainerRuntimeConfig;
use crate::litebox::init::{BoxBuilder, ContainerRootfsTask, GuestInitTask, VmmSpawnTask};
use crate::metrics::BoxMetricsStorage;
use crate::pipeline::PipelineTask;
use crate::portal::interfaces::ContainerRootfsInitConfig;
use crate::rootfs::guest::{GuestRootfs, Strategy};
use crate::runtime::id::BoxIDMint;
use crate::runtime::options::{BoxOptions, BoxliteOptions, ImageRegistry, NetworkSpec, RootfsSpec};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;
use boxlite_shared::{Container as ContainerService, *};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const EMPTY_LAYERS_DIGEST: &str =
    "sha256-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn oci_manifest_fixture(cmd: &str) -> (String, String, Vec<u8>, Vec<u8>) {
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"Cmd":["{cmd}"]}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
    )
    .into_bytes();
    let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config)));
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest,
            "size": config.len(),
        },
        "layers": [],
    })
    .to_string()
    .into_bytes();
    let manifest_digest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));
    (manifest_digest, config_digest, manifest, config)
}

fn seed_empty_layers_base_disk(home_dir: &std::path::Path) {
    let disk_images_dir = home_dir.join("images/disk-images");
    std::fs::create_dir_all(&disk_images_dir).expect("create disk-images dir");
    std::fs::write(
        disk_images_dir.join(format!("{EMPTY_LAYERS_DIGEST}-r536870912.ext4")),
        vec![0u8; 64 * 1024],
    )
    .expect("seed base ext4 image");
}

#[tokio::test]
async fn commit_built_box_publishes_running_for_detached_box_when_shutdown_cancelled() {
    let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");
    box_impl.shutdown_token.cancel();

    let (_live_state, started) = box_impl
        .commit_built_box(built, false, true)
        .expect("detached commit must publish Running even when runtime shutdown is cancelled");
    assert!(started);
    assert!(box_impl.is_started());
    assert_eq!(
        stop_calls.load(Ordering::SeqCst),
        0,
        "detached commit during runtime shutdown must disarm guard without stopping VM"
    );
    assert_eq!(box_impl.state.read().status, BoxStatus::Running);
    let (_, persisted) = box_impl
        .runtime
        .box_manager
        .box_by_id(box_impl.id())
        .expect("query box")
        .expect("box record exists");
    assert_eq!(persisted.status, BoxStatus::Running);
}

#[tokio::test]
async fn bootstrap_shutdown_token_preserves_detached_and_cancels_non_detached() {
    let (detached_box, detached_built, _stop_calls, _detached_dir) = commit_test_box(
        BoxStatus::Configured,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    drop(detached_built);
    let detached_token = detached_box.bootstrap_shutdown_token();
    detached_box.shutdown_token.cancel();
    assert!(
        !detached_token.is_cancelled(),
        "detached box bootstrap token must stay uncancelled on runtime shutdown"
    );

    let (non_detached_box, non_detached_built, _stop_calls, _non_detached_dir) = commit_test_box(
        BoxStatus::Configured,
        false,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    drop(non_detached_built);
    let non_detached_token = non_detached_box.bootstrap_shutdown_token();
    non_detached_box.shutdown_token.cancel();
    assert!(
        non_detached_token.is_cancelled(),
        "non-detached box bootstrap token must observe runtime shutdown immediately"
    );
}

#[derive(Clone, Default)]
struct BootstrapRegressionGuest {
    bootstrap_unimplemented: bool,
    container_start_calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl boxlite_shared::Guest for BootstrapRegressionGuest {
    async fn bootstrap(
        &self,
        _: Request<boxlite_shared::GuestBootstrapRequest>,
    ) -> Result<Response<boxlite_shared::GuestBootstrapResponse>, Status> {
        if self.bootstrap_unimplemented {
            return Err(Status::unimplemented("legacy guest"));
        }
        Ok(Response::new(boxlite_shared::GuestBootstrapResponse {
            guest_version: "0.15.0".to_string(),
            safe_volume_sub_path: true,
            container_init: Some(ContainerInitResponse {
                result: Some(container_init_response::Result::Success(
                    ContainerInitSuccess {
                        container_id: "c1".to_string(),
                    },
                )),
            }),
            started: true,
            error: String::new(),
        }))
    }

    async fn init(
        &self,
        _: Request<boxlite_shared::GuestInitRequest>,
    ) -> Result<Response<boxlite_shared::GuestInitResponse>, Status> {
        Ok(Response::new(boxlite_shared::GuestInitResponse {
            result: Some(boxlite_shared::guest_init_response::Result::Success(
                boxlite_shared::GuestInitSuccess {},
            )),
        }))
    }

    async fn ping(
        &self,
        _: Request<boxlite_shared::PingRequest>,
    ) -> Result<Response<boxlite_shared::PingResponse>, Status> {
        Ok(Response::new(boxlite_shared::PingResponse {
            version: "0.14.0".to_string(),
            safe_managed_volume_sub_path: true,
            records_boot_mounts: true,
        }))
    }

    async fn sync_clock(
        &self,
        _: Request<boxlite_shared::SyncClockRequest>,
    ) -> Result<Response<boxlite_shared::SyncClockResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn shutdown(
        &self,
        _: Request<boxlite_shared::ShutdownRequest>,
    ) -> Result<Response<boxlite_shared::ShutdownResponse>, Status> {
        Ok(Response::new(boxlite_shared::ShutdownResponse {}))
    }

    async fn quiesce(
        &self,
        _: Request<boxlite_shared::QuiesceRequest>,
    ) -> Result<Response<boxlite_shared::QuiesceResponse>, Status> {
        Ok(Response::new(boxlite_shared::QuiesceResponse {
            frozen_count: 0,
        }))
    }

    async fn thaw(
        &self,
        _: Request<boxlite_shared::ThawRequest>,
    ) -> Result<Response<boxlite_shared::ThawResponse>, Status> {
        Ok(Response::new(boxlite_shared::ThawResponse {
            thawed_count: 0,
        }))
    }

    async fn resize_filesystem(
        &self,
        _: Request<boxlite_shared::ResizeFilesystemRequest>,
    ) -> Result<Response<boxlite_shared::ResizeFilesystemResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

#[tonic::async_trait]
impl ContainerService for BootstrapRegressionGuest {
    async fn init(
        &self,
        request: Request<ContainerInitRequest>,
    ) -> Result<Response<ContainerInitResponse>, Status> {
        let container_id = request.into_inner().container_id;
        Ok(Response::new(ContainerInitResponse {
            result: Some(container_init_response::Result::Success(
                ContainerInitSuccess { container_id },
            )),
        }))
    }

    async fn start(
        &self,
        request: Request<ContainerStartRequest>,
    ) -> Result<Response<ContainerStartResponse>, Status> {
        self.container_start_calls.fetch_add(1, Ordering::SeqCst);
        let container_id = request.into_inner().container_id;
        Ok(Response::new(ContainerStartResponse {
            result: Some(container_start_response::Result::Success(
                ContainerStartSuccess { container_id },
            )),
        }))
    }

    async fn mount(
        &self,
        _: Request<boxlite_shared::ContainerMountRequest>,
    ) -> Result<Response<boxlite_shared::ContainerMountResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn detach(
        &self,
        _: Request<boxlite_shared::ContainerDetachRequest>,
    ) -> Result<Response<boxlite_shared::ContainerDetachResponse>, Status> {
        Err(Status::unimplemented("not used"))
    }
}

async fn spawn_bootstrap_regression_guest(
    guest: BootstrapRegressionGuest,
) -> (GuestSession, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind regression guest");
    let port = listener.local_addr().expect("local addr").port();
    let peer = guest.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(boxlite_shared::GuestServer::new(peer.clone()))
            .add_service(ContainerServer::new(peer))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("serve regression guest");
    });
    (GuestSession::new(BoxTransport::tcp(port)), server)
}

#[tokio::test]
async fn legacy_detached_boot_overlapping_shutdown_runs_default_command_once_and_recovers() {
    let guest = BootstrapRegressionGuest {
        bootstrap_unimplemented: true,
        ..Default::default()
    };
    let (guest_session, server) = spawn_bootstrap_regression_guest(guest.clone()).await;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create runtime");
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("alpine:latest".into()),
            detach: true,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    std::fs::create_dir_all(&config.box_home).expect("create box home");

    let mut state = BoxState::new();
    state.status = BoxStatus::Configured;
    let lock_id = runtime.lock_manager.allocate().expect("allocate lock");
    runtime
        .disk_lock_manager
        .allocate_and_retrieve(lock_id)
        .unwrap();
    state.set_lock_id(lock_id);
    runtime
        .box_manager
        .add_box(&config, &state)
        .expect("persist box");

    let box_impl = Arc::new(BoxImpl::new(
        config.clone(),
        state,
        runtime.clone(),
        runtime.shutdown_token.child_token(),
    ));
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");

    let mut ctx = crate::litebox::init::InitPipelineContext::new(
        config.clone(),
        runtime.clone(),
        false,
        false,
        None,
    );
    ctx.guard.set_box_state(Arc::clone(&box_impl.state));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    ctx.guard.set_handler(Box::new(RecordingStopHandler {
        pid: std::process::id(),
        stop_calls,
    }));
    ctx.guest_session = Some(guest_session.clone());
    ctx.container_image_config = Some(crate::images::ContainerImageConfig::default());
    ctx.volume_mgr = Some(crate::volumes::GuestVolumeManager::new());
    ctx.rootfs_init = Some(crate::portal::interfaces::ContainerRootfsInitConfig::Merged);
    ctx.container_mounts = Some(Vec::new());
    ctx.container_disk = Some(Disk::new(
        temp_dir.path().join("container.qcow2"),
        DiskFormat::Qcow2,
        true,
    ));
    let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

    let bootstrap_token = box_impl.bootstrap_shutdown_token();
    // Simulate runtime.shutdown() overlapping the detached boot.
    box_impl.shutdown_token.cancel();

    let started = Arc::new(AtomicBool::new(false));
    Box::new(GuestInitTask {
        auto_start: true,
        started: Arc::clone(&started),
        shutdown_token: bootstrap_token,
    })
    .run(Arc::clone(&ctx))
    .await
    .expect("legacy detached boot must complete despite overlapping runtime shutdown");

    assert!(
        started.load(Ordering::Relaxed),
        "legacy fallback must auto-start container and report started=true"
    );
    assert_eq!(
        guest.container_start_calls.load(Ordering::SeqCst),
        1,
        "legacy fallback must execute Container.Start for default command"
    );

    let built = {
        let mut guard = ctx.lock().await;
        crate::litebox::init::BuiltBox::from_context(
            &mut guard,
            BoxStatus::Configured,
            BoxMetricsStorage::new(),
            started.load(Ordering::Relaxed),
        )
        .expect("build BuiltBox")
    };
    let (_live_state, committed_started) = box_impl
        .commit_built_box(built, false, true)
        .expect("detached legacy boot must commit Running");
    assert!(committed_started);
    assert_eq!(box_impl.state.read().status, BoxStatus::Running);

    // Simulate recovery on a fresh runtime handle adopting the Running box:
    // drop the old runtime (releasing the home directory lock) first, then
    // verify start() sees container_start already set and returns Ok(())
    // without re-running Container.Start.
    drop(ctx);
    drop(_live_state);
    drop(box_impl);
    drop(runtime);
    let adopted_runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: temp_dir.path().to_path_buf(),
        image_registries: vec![],
        ..Default::default()
    })
    .expect("create recovery runtime");
    let (adopted_config, adopted_state) = adopted_runtime
        .box_manager
        .box_by_id(&config.id)
        .expect("load persisted box")
        .expect("persisted running box must exist");
    let adopted_box = Arc::new(BoxImpl::new(
        adopted_config.clone(),
        adopted_state,
        adopted_runtime.clone(),
        adopted_runtime.shutdown_token.child_token(),
    ));
    let mut adopt_ctx = crate::litebox::init::InitPipelineContext::new(
        adopted_config,
        adopted_runtime,
        false,
        true,
        None,
    );
    adopt_ctx.guard.disarm();
    adopt_ctx
        .guard
        .set_box_state(Arc::clone(&adopted_box.state));
    adopt_ctx.guard.set_handler(Box::new(RecordingStopHandler {
        pid: std::process::id(),
        stop_calls: Arc::new(AtomicUsize::new(0)),
    }));
    adopt_ctx.guest_session = Some(guest_session);
    adopt_ctx.container_disk = Some(Disk::new(
        temp_dir.path().join("container.qcow2"),
        DiskFormat::Qcow2,
        true,
    ));
    let adopt_built = crate::litebox::init::BuiltBox::from_context(
        &mut adopt_ctx,
        BoxStatus::Running,
        BoxMetricsStorage::new(),
        false,
    )
    .expect("build adopted BuiltBox");
    let (adopted_live, _) = adopted_box
        .commit_built_box(adopt_built, true, false)
        .expect("commit adopted Running box");
    adopted_box.live.set(adopted_live).ok();
    assert!(adopted_box.is_started());

    adopted_box
        .start()
        .await
        .expect("adopted start() must succeed");
    assert_eq!(
        guest.container_start_calls.load(Ordering::SeqCst),
        1,
        "default command must have executed once during initial boot and not twice on adoption"
    );

    server.abort();
}

#[tokio::test]
async fn commit_built_box_clears_error_reason_when_transitioning_failed_to_running() {
    let (box_impl, built, stop_calls, _temp_dir) = commit_test_box(
        BoxStatus::Failed,
        true,
        false,
        GuestSession::new(boxlite_shared::BoxTransport::tcp(1)),
    );
    {
        let mut state = box_impl.state.write();
        state.mark_failed("previous initialization failure");
        box_impl
            .runtime
            .box_manager
            .save_box(box_impl.id(), &state)
            .expect("persist failed state with error_reason");
    }
    assert_eq!(
        box_impl.state.read().error_reason.as_deref(),
        Some("previous initialization failure")
    );
    std::fs::write(
        box_impl.layout.pid_file_path(),
        std::process::id().to_string(),
    )
    .expect("write pid file");

    let (_live_state, started) = box_impl
        .commit_built_box(built, false, false)
        .expect("retrying Failed box must transition to Running");
    assert!(started);
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

    {
        let cached = box_impl.state.read();
        assert_eq!(cached.status, BoxStatus::Running);
        assert_eq!(
            cached.error_reason, None,
            "in-memory error_reason must be cleared on transition to Running"
        );
        assert!(cached.started_at.is_some());
    }
    let (_, persisted) = box_impl
        .runtime
        .box_manager
        .box_by_id(box_impl.id())
        .expect("query box")
        .expect("box record exists");
    assert_eq!(persisted.status, BoxStatus::Running);
    assert_eq!(
        persisted.error_reason, None,
        "persisted error_reason must be cleared on transition to Running"
    );
    assert!(persisted.started_at.is_some());
}

#[tokio::test]
async fn failed_box_retry_reuses_rootfs_and_pinned_provenance_only_when_disk_exists() {
    let (pinned_digest, pinned_cfg_digest, pinned_manifest, pinned_cfg) =
        oci_manifest_fixture("pinned-build");
    let (moved_digest, moved_cfg_digest, moved_manifest, moved_cfg) =
        oci_manifest_fixture("moved-tag");

    let host = registry_serving(vec![
        (
            format!("/v2/acme/app/manifests/{pinned_digest}"),
            200,
            MANIFEST_TYPE,
            pinned_manifest,
        ),
        (
            format!("/v2/acme/app/blobs/{pinned_cfg_digest}"),
            200,
            "application/json",
            pinned_cfg,
        ),
        (
            "/v2/acme/app/manifests/v1".to_string(),
            200,
            MANIFEST_TYPE,
            moved_manifest,
        ),
        (
            format!("/v2/acme/app/blobs/{moved_cfg_digest}"),
            200,
            "application/json",
            moved_cfg,
        ),
    ])
    .await;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let home_dir = temp_dir.path().join("runtime");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home_dir.clone(),
        image_registries: vec![ImageRegistry::http(&host)],
        ..Default::default()
    })
    .expect("create runtime");
    seed_empty_layers_base_disk(&home_dir);

    let image_ref = format!("{host}/acme/app:v1");
    let pinned = ResolvedImage {
        manifest_digest: pinned_digest.clone(),
        total_layer_size: 0,
    };

    // Case 1: Failed box WITH an existing rootfs disk reuses disk and pinned provenance.
    let with_disk_id = BoxIDMint::mint();
    let with_disk_config = BoxConfig {
        id: with_disk_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image(image_ref.clone()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(with_disk_id.as_str()),
    };
    let with_disk_layout = runtime
        .layout
        .box_layout(with_disk_id.as_str(), false)
        .expect("box layout");
    std::fs::create_dir_all(with_disk_layout.disk_path().parent().unwrap())
        .expect("create disk dir");
    std::fs::write(with_disk_layout.disk_path(), b"existing-cow-disk").expect("seed existing disk");

    let mut with_disk_state = BoxState::new();
    with_disk_state.mark_started();
    with_disk_state.record_resolved_image(Some(pinned.clone()));
    with_disk_state.mark_failed("transient restart failure");
    runtime
        .box_manager
        .add_box(&with_disk_config, &with_disk_state)
        .expect("persist failed box with disk");

    let (_, mut with_disk_ctx) =
        BoxBuilder::new(runtime.clone(), with_disk_config, with_disk_state, None)
            .expect("builder")
            .prepare_context()
            .expect("prepare context");
    assert!(
        with_disk_ctx.reuse_rootfs,
        "Failed box with existing disk must set reuse_rootfs=true"
    );
    with_disk_ctx.layout = Some(with_disk_layout.clone());
    with_disk_ctx.guard.disarm();
    let with_disk_ctx = Arc::new(tokio::sync::Mutex::new(with_disk_ctx));
    Box::new(ContainerRootfsTask)
        .run(Arc::clone(&with_disk_ctx))
        .await
        .expect("Failed retry with existing disk must reuse pinned image");
    {
        let guard = with_disk_ctx.lock().await;
        assert_eq!(
            guard
                .container_image_config
                .as_ref()
                .expect("image config")
                .final_cmd(),
            ["pinned-build"]
        );
        assert!(
            guard.resolved_image.is_none(),
            "reusing existing disk must not overwrite resolved_image"
        );
        assert_eq!(
            std::fs::read(with_disk_layout.disk_path()).expect("read disk"),
            b"existing-cow-disk"
        );
    }

    // Case 2: Failed box WITHOUT a rootfs disk takes the fresh-build path.
    let no_disk_id = BoxIDMint::mint();
    let no_disk_config = BoxConfig {
        id: no_disk_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image(image_ref),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(no_disk_id.as_str()),
    };
    let no_disk_layout = runtime
        .layout
        .box_layout(no_disk_id.as_str(), false)
        .expect("box layout");
    std::fs::create_dir_all(no_disk_layout.root()).expect("create box dir");
    assert!(!no_disk_layout.disk_path().exists());

    let mut no_disk_state = BoxState::new();
    no_disk_state.record_resolved_image(Some(pinned));
    no_disk_state.mark_failed("initial pull failed before disk creation");
    runtime
        .box_manager
        .add_box(&no_disk_config, &no_disk_state)
        .expect("persist failed box without disk");

    let (_, mut no_disk_ctx) =
        BoxBuilder::new(runtime.clone(), no_disk_config, no_disk_state, None)
            .expect("builder")
            .prepare_context()
            .expect("prepare context");
    assert!(
        !no_disk_ctx.reuse_rootfs,
        "Failed box without disk must set reuse_rootfs=false"
    );
    no_disk_ctx.layout = Some(no_disk_layout.clone());
    no_disk_ctx.guard.disarm();
    let no_disk_ctx = Arc::new(tokio::sync::Mutex::new(no_disk_ctx));
    Box::new(ContainerRootfsTask)
        .run(Arc::clone(&no_disk_ctx))
        .await
        .expect("Failed retry without disk must pull fresh tag and create disk");
    {
        let mut guard = no_disk_ctx.lock().await;
        assert_eq!(
            guard
                .container_image_config
                .as_ref()
                .expect("image config")
                .final_cmd(),
            ["moved-tag"]
        );
        assert_eq!(
            guard
                .resolved_image
                .as_ref()
                .map(|img| img.manifest_digest.as_str()),
            Some(moved_digest.as_str())
        );
        assert!(no_disk_layout.disk_path().exists());
        if let Some(disk) = guard.container_disk.take() {
            let _ = disk.leak();
        }
    }
}

#[tokio::test]
async fn initial_start_failure_after_disk_creation_preserves_resolved_image_and_resize_on_retry() {
    assert_fresh_disk_and_retry(None).await;
}

#[tokio::test]
async fn protected_fresh_allocation_builds_its_own_disk_and_reuses_it_on_retry() {
    assert_fresh_disk_and_retry(Some(crate::net::OutboundRevision::fresh())).await;
}

#[tokio::test]
async fn protected_checkpoint_reopens_only_the_verified_disk_on_first_boot_and_retry() {
    use crate::litebox::archive::{ArchiveManifest, disk::build_archive, sha256_file};
    use crate::runtime::options::BoxArchive;

    let (digest, config_digest, manifest, config) = oci_manifest_fixture("saved-command");
    let host = registry_serving(vec![
        (
            format!("/v2/acme/app/manifests/{digest}"),
            200,
            MANIFEST_TYPE,
            manifest,
        ),
        (
            format!("/v2/acme/app/blobs/{config_digest}"),
            200,
            "application/json",
            config,
        ),
    ])
    .await;
    let home = TempDir::new_in("/tmp").unwrap();
    let options = BoxliteOptions {
        home_dir: home.path().join("runtime"),
        image_registries: vec![ImageRegistry::http(&host)],
        ..Default::default()
    };
    let runtime = RuntimeImpl::new_for_test(options.clone()).unwrap();
    let source = home.path().join("root.qcow2");
    crate::disk::qcow2::write_test_qcow2(&source, None);
    let checksum = sha256_file(&source).unwrap();
    let archive = home.path().join("restore.boxlite");
    build_archive(
        &archive,
        &ArchiveManifest {
            version: 3,
            box_name: None,
            image: "acme/app:mutable".into(),
            box_options: None,
            guest_disk_checksum: String::new(),
            container_disk_checksum: checksum.clone(),
            exported_at: Utc::now().to_rfc3339(),
        },
        &source,
        1,
    )
    .unwrap();
    let attempt = crate::net::OutboundRevision::fresh();
    let pinned = format!("{host}/acme/app@{digest}");
    let unpinned =
        BoxArchive::runner_checkpoint(&archive, attempt.clone(), "acme/app:latest".into());
    let error = runtime
        .import_box(unpinned, Some("restored".into()))
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("Invalid protected checkpoint"));
    let import = BoxArchive::runner_checkpoint(&archive, attempt.clone(), pinned.clone());
    let restored = runtime
        .import_box(import, Some("restored".into()))
        .await
        .unwrap();
    let id = restored.id().clone();
    drop(restored);
    runtime.shutdown_token.cancel();
    drop(runtime);

    let runtime = RuntimeImpl::new_for_test(options).unwrap();
    let (config, state) = runtime.box_manager.box_by_id(&id).unwrap().unwrap();
    assert_eq!(state.status, BoxStatus::Configured);
    assert_eq!(config.options.advanced.runner_allocation(), Some(&attempt));
    assert!(matches!(config.options.network, NetworkSpec::Disabled));
    assert!(!config.options.removes_on_stop());
    assert!(matches!(&config.options.rootfs, RootfsSpec::Image(image) if image == &pinned));
    let layout = runtime.layout.box_layout(id.as_str(), false).unwrap();
    let prepare = |state| {
        let (_, mut ctx) = BoxBuilder::new(runtime.clone(), config.clone(), state, None)
            .unwrap()
            .prepare_context()
            .unwrap();
        ctx.guard.disarm();
        assert!(ctx.reuse_rootfs);
        ctx.layout = Some(layout.clone());
        Arc::new(tokio::sync::Mutex::new(ctx))
    };
    Box::new(ContainerRootfsTask)
        .run(prepare(state.clone()))
        .await
        .unwrap();
    assert_eq!(sha256_file(&layout.disk_path()).unwrap(), checksum);
    let mut retry = state;
    retry.mark_failed("interrupted before spawn");
    Box::new(ContainerRootfsTask)
        .run(prepare(retry.clone()))
        .await
        .unwrap();
    assert_eq!(sha256_file(&layout.disk_path()).unwrap(), checksum);
    std::fs::write(layout.disk_path(), b"different").unwrap();
    assert!(
        Box::new(ContainerRootfsTask)
            .run(prepare(retry.clone()))
            .await
            .is_err()
    );
    std::fs::remove_file(layout.disk_path()).unwrap();
    assert!(
        Box::new(ContainerRootfsTask)
            .run(prepare(retry))
            .await
            .is_err()
    );
    assert!(!layout.disk_path().exists());
}

async fn assert_fresh_disk_and_retry(allocation: Option<crate::net::OutboundRevision>) {
    let (initial_digest, initial_cfg_digest, initial_manifest, initial_cfg) =
        oci_manifest_fixture("initial-build");

    let host = registry_serving(vec![
        (
            "/v2/acme/app/manifests/v1".to_string(),
            200,
            MANIFEST_TYPE,
            initial_manifest.clone(),
        ),
        (
            format!("/v2/acme/app/manifests/{initial_digest}"),
            200,
            MANIFEST_TYPE,
            initial_manifest,
        ),
        (
            format!("/v2/acme/app/blobs/{initial_cfg_digest}"),
            200,
            "application/json",
            initial_cfg,
        ),
    ])
    .await;

    let temp_dir = TempDir::new_in("/tmp").expect("create temp dir");
    let home_dir = temp_dir.path().join("runtime");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home_dir.clone(),
        image_registries: vec![ImageRegistry::http(&host)],
        ..Default::default()
    })
    .expect("create runtime");
    seed_empty_layers_base_disk(&home_dir);

    let fake_guest_disk = temp_dir.path().join("fake-guest-rootfs.ext4");
    std::fs::write(&fake_guest_disk, vec![0u8; 4096]).expect("write fake guest rootfs");
    runtime
        .guest_rootfs
        .set(
            GuestRootfs::new(
                fake_guest_disk.clone(),
                Strategy::Disk {
                    disk_path: fake_guest_disk,
                    device_path: None,
                },
                None,
                None,
                vec![],
            )
            .expect("create guest rootfs"),
        )
        .ok();

    let id = BoxIDMint::mint();
    let mut config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image(format!("{host}/acme/app:v1")),
            disk_size_gb: Some(20),
            network: NetworkSpec::Disabled,
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let layout = runtime
        .layout
        .box_layout(id.as_str(), false)
        .expect("box layout");
    std::fs::create_dir_all(layout.root()).expect("create box dir");
    std::fs::create_dir_all(layout.shared_dir()).expect("create shared dir");

    assert!(!layout.disk_path().exists());
    if let Some(attempt) = allocation {
        config.options.advanced.set_runner_allocation(attempt);
    }
    let initial_state = BoxState::new();
    runtime
        .box_manager
        .add_box(&config, &initial_state)
        .expect("persist configured box");
    let cached_state = Arc::new(RwLock::new(initial_state.clone()));

    // First start: ContainerRootfsTask creates COW disk, then a subsequent stage fails.
    {
        let (_, mut ctx) = BoxBuilder::new(
            runtime.clone(),
            config.clone(),
            initial_state,
            Some(Arc::clone(&cached_state)),
        )
        .expect("builder")
        .prepare_context()
        .expect("prepare context");
        assert!(!ctx.reuse_rootfs);
        assert!(ctx.never_started);
        ctx.layout = Some(layout.clone());
        let ctx = Arc::new(tokio::sync::Mutex::new(ctx));

        Box::new(ContainerRootfsTask)
            .run(Arc::clone(&ctx))
            .await
            .expect("initial ContainerRootfsTask must create COW disk");
        assert!(layout.disk_path().exists());

        // Simulate failure after disk creation (e.g. VmmSpawn or GuestConnect error).
        let mut guard = ctx.lock().await;
        guard.guard.set_last_error(&BoxliteError::Internal(
            "simulated vmm_spawn failure".into(),
        ));
    }

    // CleanupGuard::drop persisted Failed with resolved_image and kept started_at=None.
    let persisted_failed = runtime
        .box_manager
        .update_box(&id)
        .expect("load failed box");
    assert_eq!(persisted_failed.status, BoxStatus::Failed);
    assert!(persisted_failed.started_at.is_none());
    assert_eq!(
        persisted_failed
            .resolved_image
            .as_ref()
            .map(|img| img.manifest_digest.as_str()),
        Some(initial_digest.as_str()),
        "CleanupGuard::drop must persist resolved_image when initial start fails after disk creation"
    );
    {
        let cached = cached_state.read();
        assert_eq!(cached.status, BoxStatus::Failed);
        assert!(cached.started_at.is_none());
        assert_eq!(cached.resolved_image, persisted_failed.resolved_image);
    }

    // Retry from Failed: disk exists so reuse_rootfs=true, and started_at is still None
    // so never_started=true -> need_resize must remain true when disk_size_gb is set.
    let (_, mut retry_ctx) = BoxBuilder::new(
        runtime.clone(),
        config.clone(),
        persisted_failed.clone(),
        Some(Arc::clone(&cached_state)),
    )
    .expect("retry builder")
    .prepare_context()
    .expect("prepare retry context");
    assert!(retry_ctx.reuse_rootfs);
    assert!(retry_ctx.never_started);
    assert_eq!(
        retry_ctx
            .built_from
            .as_ref()
            .map(|img| img.manifest_digest.as_str()),
        Some(initial_digest.as_str())
    );
    retry_ctx.layout = Some(layout.clone());
    retry_ctx.boot_assets = Some(crate::litebox::init::PreparedBootAssets::default());
    retry_ctx.guard.disarm();
    let retry_ctx = Arc::new(tokio::sync::Mutex::new(retry_ctx));

    Box::new(ContainerRootfsTask)
        .run(Arc::clone(&retry_ctx))
        .await
        .expect("retry ContainerRootfsTask must reuse existing disk");

    let retry_rootfs_init = {
        let guard = retry_ctx.lock().await;
        VmmSpawnTask::build_rootfs_init_for_test(&guard)
            .await
            .expect("build_config on retry")
    };
    assert!(
        matches!(
            retry_rootfs_init,
            ContainerRootfsInitConfig::DiskImage {
                need_resize: true,
                ..
            }
        ),
        "retry of never-started Failed box with disk_size_gb must request need_resize=true, got {retry_rootfs_init:?}"
    );

    // Contrast: once a box has previously reached Running (started_at.is_some()),
    // retrying a later Failed restart reuses the disk without requesting resize again.
    let mut previously_started_failed = persisted_failed;
    previously_started_failed.mark_started();
    previously_started_failed.mark_failed("later restart failure");
    let (_, mut restart_ctx) =
        BoxBuilder::new(runtime.clone(), config, previously_started_failed, None)
            .expect("restart builder")
            .prepare_context()
            .expect("prepare restart context");
    assert!(restart_ctx.reuse_rootfs);
    assert!(!restart_ctx.never_started);
    restart_ctx.layout = Some(layout);
    restart_ctx.boot_assets = Some(crate::litebox::init::PreparedBootAssets::default());
    restart_ctx.container_image_config = Some(crate::images::ContainerImageConfig::default());
    restart_ctx.container_disk = Some(Disk::new(
        PathBuf::from("/tmp/existing-disk.qcow2"),
        DiskFormat::Qcow2,
        true,
    ));
    restart_ctx.guard.disarm();
    let restart_rootfs_init = VmmSpawnTask::build_rootfs_init_for_test(&restart_ctx)
        .await
        .expect("build_config on previously-started Failed retry");
    assert!(
        matches!(
            restart_rootfs_init,
            ContainerRootfsInitConfig::DiskImage {
                need_resize: false,
                ..
            }
        ),
        "previously-started Failed retry must skip resize, got {restart_rootfs_init:?}"
    );
}
