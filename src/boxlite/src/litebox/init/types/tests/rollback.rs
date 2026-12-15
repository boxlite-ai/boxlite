use super::*;

#[tokio::test]
async fn watcher_registration_rollback_stops_detached_shim_after_handler_handoff() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = crate::runtime::rt_impl::RuntimeImpl::new_for_test(crate::BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let bx = runtime
        .create(
            crate::BoxOptions {
                detach: true,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = bx.id().clone();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut state = runtime.box_manager.update_box(&id).unwrap();
    state.mark_started();
    state.status = crate::litebox::BoxStatus::Running;
    state.pid = Some(pid);
    runtime.box_manager.save_box(&id, &state).unwrap();
    let mut guard = CleanupGuard::new(runtime.clone(), id.clone());
    guard.set_handler(Box::new(crate::vmm::controller::ShimHandler::from_pid(
        pid,
        id.clone(),
    )));
    let _live_handler = guard.handler().unwrap();
    guard.set_last_error(&BoxliteError::Internal(
        "watcher executor unavailable".into(),
    ));
    drop(guard);
    let stopped = !crate::util::is_process_alive(pid);
    if !stopped {
        let _ = child.kill();
    }
    let _ = child.wait();
    assert!(stopped, "detached shim survived the armed guard");
    assert_eq!(
        runtime.box_manager.update_box(&id).unwrap().status,
        crate::litebox::BoxStatus::Failed
    );
}

#[test]
fn cleanup_guard_drop_syncs_cached_box_state_to_failed() {
    use crate::litebox::config::ContainerRuntimeConfig;
    use crate::runtime::options::{BoxOptions, BoxliteOptions, RootfsSpec};
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::runtime::types::{BoxState, BoxStatus, ContainerID};
    use crate::vmm::VmmKind;
    use chrono::Utc;

    let tmp = tempfile::tempdir().expect("create tempdir");
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: tmp.path().to_path_buf(),
        ..Default::default()
    })
    .expect("create runtime");

    let box_id = BoxID::parse("01HJK4TNRPQSXYZ8WM6NCVT9CG2").unwrap();
    let config = BoxConfig {
        id: box_id.clone(),
        name: None,
        created_at: Utc::now(),
        container: ContainerRuntimeConfig {
            id: ContainerID::new(),
        },
        options: BoxOptions {
            rootfs: RootfsSpec::Image("test:latest".to_string()),
            ..Default::default()
        },
        engine_kind: VmmKind::Libkrun,
        box_home: PathBuf::from("/tmp/box-sync"),
    };
    let initial_state = BoxState::new();
    runtime
        .box_manager
        .add_box(&config, &initial_state)
        .expect("seed Configured box");

    let cached_state = std::sync::Arc::new(parking_lot::RwLock::new(initial_state));
    let err = BoxliteError::Stopped("Container start cancelled".to_string());
    let err_display = err.to_string();

    {
        let mut guard = CleanupGuard::new(runtime.clone(), box_id.clone());
        guard.set_box_state(std::sync::Arc::clone(&cached_state));
        guard.set_last_error(&err);
    }

    let cached = cached_state.read();
    assert_eq!(cached.status, BoxStatus::Failed);
    assert!(
        cached
            .error_reason
            .as_deref()
            .is_some_and(|reason| reason.contains(&err_display)),
        "cached error_reason should contain {err_display:?}, got {:?}",
        cached.error_reason
    );

    let persisted = runtime.box_manager.update_box(&box_id).unwrap();
    assert_eq!(persisted.status, BoxStatus::Failed);
}
