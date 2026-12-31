use super::tasks::VmmSpawnTask;
use super::types::InitPipelineContext;
use crate::litebox::config::{BoxConfig, ContainerRuntimeConfig};
use crate::net::{
    NetworkBackend, NetworkBackendConfig, NetworkBackendFactory, NetworkBackendSpec,
    NoBackendFactory,
};
use crate::runtime::advanced_options::NetworkRateLimit;
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use crate::runtime::options::{
    BoxOptions, BoxliteOptions, NetworkMode, NetworkSpec, OutboundNetworkConfig,
};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;
use crate::vmm::VmmKind;
use boxlite_shared::errors::BoxliteError;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug)]
struct OtherBackend(PathBuf);

impl NetworkBackend for OtherBackend {
    fn name(&self) -> &'static str {
        "other-backend"
    }

    fn spec(&self) -> NetworkBackendSpec {
        NetworkBackendSpec {
            outbound_disabled: false,
            socket_path: self.0.clone(),
            allow_net: Default::default(),
            secrets: Vec::new(),
            ca_cert_pem: None,
            ca_key_pem: None,
            rate_limit: Default::default(),
        }
    }
}

struct OtherBackendFactory;

impl NetworkBackendFactory for OtherBackendFactory {
    fn create(&self, cfg: &NetworkBackendConfig) -> Option<Box<dyn NetworkBackend>> {
        Some(Box::new(OtherBackend(cfg.socket_path.clone())))
    }
}

async fn build_spec_with(
    factory: Option<Arc<dyn NetworkBackendFactory>>,
    options: BoxOptions,
    outbound_policy: Option<OutboundNetworkConfig>,
) -> boxlite_shared::errors::BoxliteResult<crate::vmm::InstanceSpec> {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: dir.path().join("home"),
        ..Default::default()
    })
    .unwrap();
    if let Some(factory) = factory {
        Arc::get_mut(&mut runtime).unwrap().network_factory = factory;
    }
    let box_id = BoxIDMint::mint();
    let layout = BoxFilesystemLayout::new(
        dir.path().join(box_id.as_str()),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout.prepare().unwrap();
    let checkpoint_dir = layout.checkpoint_dir();
    std::fs::create_dir_all(&checkpoint_dir).unwrap();
    let files = crate::vmm::CheckpointFiles::in_dir(&checkpoint_dir);
    std::fs::write(&files.state_path, b"state").unwrap();
    std::fs::write(&files.memory_path, b"mem").unwrap();
    std::fs::write(layout.disk_path(), b"disk").unwrap();

    let config = BoxConfig {
        id: box_id,
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options,
        network_policy: None,
        engine_kind: VmmKind::Native,
        box_home: layout.root().to_path_buf(),
    };
    let mut ctx = InitPipelineContext::new(config, runtime, false, false, None);
    ctx.outbound_policy = outbound_policy;
    ctx.layout = Some(layout);
    ctx.checkpoint_restore = true;
    ctx.checkpoint_restore_guest_rootfs = Some(false);
    VmmSpawnTask::build_spec_for_test(&ctx).await
}

#[tokio::test]
async fn pre_spawn_rate_limit_guard_requires_gvproxy_backend() {
    // 1. Enabled network + bandwidth cap + NoBackendFactory -> Unsupported.
    let mut opts_kbps = BoxOptions::default();
    opts_kbps.advanced.network_rate_limit = NetworkRateLimit {
        tx_kbps: Some(10_000),
        rx_kbps: None,
    };
    let err = build_spec_with(Some(Arc::new(NoBackendFactory)), opts_kbps.clone(), None)
        .await
        .expect_err("missing gvproxy with bandwidth cap must fail fast");
    assert!(matches!(err, BoxliteError::Unsupported(_)), "got: {err:?}");
    assert!(err.to_string().contains("gvisor-tap-vsock"), "got: {err}");

    // 2. Enabled network + rate limit + non-gvproxy backend -> Unsupported.
    let err = build_spec_with(Some(Arc::new(OtherBackendFactory)), opts_kbps.clone(), None)
        .await
        .expect_err("non-gvproxy backend with rate limit must fail fast");
    assert!(matches!(err, BoxliteError::Unsupported(_)), "got: {err:?}");
    assert!(err.to_string().contains("other-backend"), "got: {err}");

    // 3. Enabled network + unlimited + NoBackendFactory -> Ok.
    let spec = build_spec_with(
        Some(Arc::new(NoBackendFactory)),
        BoxOptions::default(),
        None,
    )
    .await
    .expect("unlimited box without backend should not trigger guard");
    assert!(spec.network_backend_spec.is_none());

    // 4. Create-time NetworkSpec::Disabled (no NIC) -> Ok at spawn guard
    // (options sanitization rejects Disabled + non-zero rate limit with InvalidArgument).
    let opts_disabled = BoxOptions {
        network: NetworkSpec::Disabled,
        ..Default::default()
    };
    let spec = build_spec_with(Some(Arc::new(NoBackendFactory)), opts_disabled, None)
        .await
        .expect("create-time disabled network has no NIC and must not trip Unsupported");
    assert!(spec.disable_network);
    assert!(spec.network_backend_spec.is_none());

    // 5. Runtime outbound pause (outbound_policy.mode == Disabled) while
    // still holding gvproxy backend + rate limit -> Ok with outbound_disabled=true.
    let paused_policy = OutboundNetworkConfig {
        mode: NetworkMode::Disabled,
        ..Default::default()
    };
    let spec = build_spec_with(None, opts_kbps, Some(paused_policy))
        .await
        .expect("runtime outbound pause still holds gvproxy and must succeed");
    assert!(!spec.disable_network);
    let net_spec = spec
        .network_backend_spec
        .expect("gvproxy backend spec must stay attached while outbound is paused");
    assert!(net_spec.outbound_disabled);
    assert_eq!(net_spec.rate_limit.tx_kbps, 10_000);
}
