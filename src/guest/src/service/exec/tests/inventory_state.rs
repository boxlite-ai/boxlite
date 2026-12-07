use super::*;
use crate::reaper::ExitSlot;
use crate::service::exec::exec_handle::ExitStatus;
use crate::service::exec::registry::ExecutionRegistry;
use nix::unistd::{pipe, Pid};
use std::time::Duration;

#[tokio::test]
async fn inventory_does_not_wait_for_the_execution_resource_lock() {
    let (_stdin_peer, stdin) = pipe().unwrap();
    let (stdout, _stdout_peer) = pipe().unwrap();
    let (stderr, _stderr_peer) = pipe().unwrap();
    let handle = ExecHandle::new(Pid::from_raw(25_001), stdin, stdout, Some(stderr)).unwrap();
    let (exit, sender) = ExitSlot::pending_for_test();
    let state =
        ExecutionState::new_for_test(handle, exit).with_metadata(boxlite_shared::ExecutionInfo {
            execution_id: "locked".into(),
            argv: vec!["sleep".into()],
            started_at: 1,
            tty: false,
            is_main_session: false,
            status: "running".into(),
        });
    let registry = ExecutionRegistry::new();
    assert!(registry.register("locked".into(), state.clone()).await);
    let resources = state.inner.lock().await;
    for (exit_status, expected) in [(None, "running"), (Some(ExitStatus::Code(7)), "completed")] {
        let _ = sender.send_replace(exit_status);
        let executions =
            tokio::time::timeout(Duration::from_millis(100), registry.list_executions())
                .await
                .expect("inventory must not acquire the execution resource lock");
        assert_eq!(executions[0].status, expected);
    }
    drop(resources);
    state.release_resources().await;
}
