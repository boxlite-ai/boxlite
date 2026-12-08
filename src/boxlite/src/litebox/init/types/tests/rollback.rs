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
