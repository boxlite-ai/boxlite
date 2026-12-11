use super::*;
use crate::reaper::ExitSlot;
use crate::service::exec::exec_handle::{ExecHandle, ExitStatus};
use boxlite_shared::ExecutionInfo;
use nix::unistd::{pipe, Pid};
use std::os::fd::OwnedFd;

fn metadata(id: &str) -> ExecutionInfo {
    ExecutionInfo {
        execution_id: id.into(),
        argv: vec!["sleep".into(), "3600".into()],
        started_at: 1000,
        tty: true,
        is_main_session: true,
        status: "running".into(),
    }
}

fn state_with_pipes(metadata: ExecutionInfo, exit: ExitSlot) -> (ExecutionState, Vec<OwnedFd>) {
    let (stdin_peer, stdin) = pipe().unwrap();
    let (stdout, stdout_peer) = pipe().unwrap();
    let (stderr, stderr_peer) = pipe().unwrap();
    let handle = ExecHandle::new(Pid::from_raw(25_000), stdin, stdout, Some(stderr)).unwrap();
    (
        ExecutionState::new_for_test(handle, exit).with_metadata(metadata),
        vec![stdin_peer, stdout_peer, stderr_peer],
    )
}

#[tokio::test]
async fn inventory_observes_reaper_before_eof_without_claiming_reader() {
    for exit_status in [
        ExitStatus::Code(0),
        ExitStatus::Code(137),
        ExitStatus::Signal(Signal::SIGKILL),
    ] {
        let registry = ExecutionRegistry::new();
        let (exit, sender) = ExitSlot::pending_for_test();
        let (state, peers) = state_with_pipes(metadata("pipe-open"), exit);
        assert!(registry.register("pipe-open".into(), state.clone()).await);
        assert_eq!(registry.list_executions().await[0].status, "running");
        assert!(!state.has_active_reader());

        sender.send(Some(exit_status)).unwrap();
        let executions =
            tokio::time::timeout(Duration::from_millis(100), registry.list_executions())
                .await
                .expect("inventory must not wait for pipe EOF");
        assert_eq!(executions[0].status, "completed");
        assert_eq!(executions[0].argv, ["sleep", "3600"]);
        assert!(!state.has_active_reader());
        let reader = state
            .attach("pipe-open")
            .await
            .expect("listing must leave output attachable");
        assert_eq!(registry.list_executions().await[0].status, "completed");
        state.release_resources().await;
        drop((reader, peers));
    }
}
