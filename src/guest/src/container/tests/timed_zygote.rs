use super::*;
use crate::container::Container;
use crate::layout::GuestLayout;
use crate::service::exec::process_instance::ProcessGroup;
use crate::service::server::GuestServer;
use boxlite_shared::constants::executor;
use boxlite_shared::{ExecRequest, Execution};
use nix::pty::openpty;
use nix::sys::stat::fstat;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::Arc;
use tonic::Request as RpcRequest;

struct SpawnedCommand(Child);

impl Drop for SpawnedCommand {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn socket_pair() -> (OwnedFd, OwnedFd) {
    socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .unwrap()
}

#[tokio::test]
async fn timed_container_exec_receives_pty_alongside_group_descriptor() {
    let _guard = crate::reaper::reap_test_guard().await;
    let (client, peer) = socket_pair();
    assert!(ZYGOTE
        .set(Zygote {
            sock: Mutex::new(client)
        })
        .is_ok());
    let dir = tempfile::tempdir().unwrap();
    let mut container =
        Container::for_unit_test("timed", dir.path().into(), dir.path().join("bundle"));
    container.mark_running_for_unit_test();
    let child = SpawnedCommand(
        Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("start a child with its own process group"),
    );
    let child_pid = Pid::from_raw(child.0.id() as i32);
    let group = ProcessGroup::capture(child_pid).expect("capture the child's process group");

    let reply = std::thread::spawn(move || {
        for (terminal, send_group) in [(false, true), (true, true), (true, false)] {
            let (Request::Build(spec), fds) = recv_packet(peer.as_raw_fd(), 3).unwrap() else {
                panic!("expected container exec request");
            };
            assert_eq!(spec.container_id, "timed");
            assert_eq!(spec.process.args, ["/bin/true"]);
            assert!(spec.capture_timeout_group);
            assert_eq!(spec.pty_config.is_some(), terminal);
            assert_eq!(fds.len(), if terminal { 0 } else { 3 });

            // Use a real pidfd and PTY so swapping their order in the reply
            // cannot accidentally pass PTY attachment and resizing.
            let pty = terminal.then(|| openpty(None, None).unwrap());
            let mut reply_fds = Vec::new();
            if send_group {
                reply_fds.push(group.as_raw_fd());
            }
            if let Some(pty) = &pty {
                reply_fds.push(pty.master.as_raw_fd());
            }
            send_packet(
                peer.as_raw_fd(),
                &Response::Build(BuildResult::Spawned {
                    pid: child_pid.as_raw(),
                }),
                &reply_fds,
            )
            .unwrap();
        }
        let (Request::Build(spec), fds) = recv_packet(peer.as_raw_fd(), 3).unwrap() else {
            panic!("expected a timed request from the execution RPC");
        };
        assert!(spec.capture_timeout_group);
        assert!(spec.pty_config.is_none());
        assert_eq!(spec.process.args, ["/missing-program"]);
        assert_eq!(fds.len(), 3);
        send_packet(
            peer.as_raw_fd(),
            &Response::Build(BuildResult::Rejected {
                message: "program not found".into(),
                exit_code: 127,
            }),
            &[],
        )
        .unwrap();
    });

    for terminal in [false, true, true] {
        let mut command = container.cmd().program("/bin/true").with_timeout_group();
        if terminal {
            command = command.with_pty(PtyConfig {
                rows: 24,
                cols: 80,
                x_pixels: 0,
                y_pixels: 0,
                modes: Vec::new(),
            });
        }
        let handle = command.spawn().await.expect("assemble the exec handle");
        assert_eq!(handle.pid(), child_pid);
        let controller = handle.pty_controller();
        assert_eq!(controller.is_some(), terminal);
        if let Some(controller) = controller {
            let stat = fstat(controller.as_raw_fd()).unwrap();
            assert_ne!(stat.st_rdev, 0, "resize controller must be the PTY master");
        }
    }
    let server = GuestServer::new(GuestLayout::new());
    server
        .containers
        .lock()
        .await
        .insert("timed".into(), Arc::new(tokio::sync::Mutex::new(container)));
    let started = server
        .exec(RpcRequest::new(ExecRequest {
            program: "/missing-program".into(),
            env: [(executor::ENV_VAR.into(), "container=timed".into())].into(),
            timeout_ms: 500,
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(started.error.is_none());
    let exit = server.wait_execution(&started.execution_id).await.unwrap();
    assert_eq!(exit.exit_code, 127);
    reply.join().unwrap();
}

#[test]
fn timed_build_still_reports_unknown_container_without_descriptors() {
    let (client, peer) = socket_pair();
    let runner = RunnerRegistry::new().unwrap();
    let server = std::thread::spawn(move || serve(peer, runner));
    let zygote = Zygote {
        sock: Mutex::new(client),
    };
    let (stdio, _) = nix::unistd::pipe().unwrap();

    let result = zygote.build(
        BuildSpec {
            capture_timeout_group: true,
            container_id: "missing".into(),
            process: ProcessSpec {
                cwd: "/".into(),
                env: Default::default(),
                args: vec!["/bin/true".into()],
                uid: 0,
                gid: 0,
                capabilities: Default::default(),
            },
            ssh_workload: None,
            pty_config: None,
        },
        &[stdio.as_raw_fd(); 3],
    );
    assert!(matches!(result, Err(SpawnFailure::Failed(error))
        if error.to_string().contains("container missing is not running")));
    drop(zygote);
    server.join().unwrap();
}

#[test]
fn timed_pty_result_rejects_a_reply_without_its_master() {
    let result = build_result(BuildResult::Spawned { pid: 1 }, Vec::new(), true);
    assert!(matches!(result, Err(SpawnFailure::Failed(error))
        if error.to_string().contains("missing PTY fd")));
}
