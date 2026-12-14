use super::*;

#[tokio::test]
async fn build_failure_syncs_cached_box_state_to_failed() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::{
        id::BoxIDMint,
        options::{BoxOptions, BoxliteOptions, RootfsSpec},
        rt_impl::RuntimeImpl,
        types::ContainerID,
    };

    let home = tempfile::tempdir().unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().into(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap();
    let id = BoxIDMint::mint();
    let config = BoxConfig {
        id: id.clone(),
        name: None,
        created_at: chrono::Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::RootfsPath("/nonexistent/boxlite/test/rootfs".into()),
            auto_delete: Some(0),
            ..Default::default()
        },
        engine_kind: crate::vmm::VmmKind::Libkrun,
        box_home: runtime.layout.boxes_dir().join(id.as_str()),
    };
    let state = BoxState::new();
    runtime.box_manager.add_box(&config, &state).unwrap();
    let cached_state = Arc::new(parking_lot::RwLock::new(state.clone()));

    let builder = BoxBuilder::new(
        runtime.clone(),
        config,
        state,
        Some(Arc::clone(&cached_state)),
    )
    .unwrap();
    let err = builder
        .build(false, CancellationToken::new())
        .await
        .err()
        .expect("missing rootfs path must fail build");
    assert!(!err.to_string().is_empty());

    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(cached.error_reason.is_some());

    let persisted = runtime.box_manager.update_box(&id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
}
