//! Run make test:integration:shared-gvproxy with shared and embedded networking.
//! BOXLITE_REPRO_ROOTFS names a local OCI layout with sh, sleep, mkfifo and nc.
#![cfg(target_os = "linux")]

use boxlite::runtime::options::{
    BoxOptions, BoxliteOptions, NetworkMode, NetworkSpec, OutboundNetworkConfig, PortSpec,
    RootfsSpec,
};
use boxlite::{BoxliteRuntime, LiteBox};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::time::{sleep, timeout};

fn server(tag: &str, host_port: Option<u16>) -> BoxOptions {
    BoxOptions {
        rootfs: RootfsSpec::RootfsPath(std::env::var("BOXLITE_REPRO_ROOTFS").unwrap()),
        auto_delete: Some(0),
        env: vec![("TAG".into(), tag.into())],
        cmd: Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"[ -p /tmp/requests ] || mkfifo /tmp/requests || exit 1
            while :; do
                { echo "$TAG"; while read -r n; do echo "$TAG-$n"; done </tmp/requests; } |
                    nc -l -p 18080 >/tmp/requests
            done"#
                .into(),
        ]),
        ports: vec![PortSpec {
            host_port,
            guest_port: 18080,
            host_ip: Some("127.0.0.1".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn connect(bx: &LiteBox, tag: &str) -> Lines<BufReader<TcpStream>> {
    let network = bx.info().await.unwrap().network.unwrap();
    let port = network.published_ports.unwrap()[0].host_port;
    timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await {
                let mut lines = BufReader::new(stream).lines();
                if let Ok(Ok(Some(line))) = timeout(Duration::from_secs(1), lines.next_line()).await
                {
                    assert_eq!(line, tag);
                    return lines;
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no reply from {tag} on {port}"))
}

async fn manager_pid(root: &Path) -> i32 {
    let sockets: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_socket())
        .map(|entry| entry.path())
        .collect();
    assert_eq!(sockets, [root.join("manager.sock")]);
    let stream = UnixStream::connect(&sockets[0]).await.unwrap();
    stream.peer_cred().unwrap().pid().unwrap()
}

async fn check_shared_network(root: &Path, bx: &LiteBox, pid: i32) {
    let dir = root.join(bx.id().as_str());
    let data = dir.join("data/net.sock").symlink_metadata().unwrap();
    assert!(data.file_type().is_socket());
    assert!(!dir.join("control.sock").try_exists().unwrap());
    assert_eq!(manager_pid(root).await, pid);
    assert!(bx.metrics().await.unwrap().network_bytes_received.is_some());
}

fn check_shim_mounts(home: &Path, id: &str) {
    // shim.pid identifies the outer bwrap process. The first child is the
    // supervisor in the shim's private mount namespace.
    let recorded = home.join("boxes").join(id).join("shim.pid");
    let pid = boxlite::util::PidFileReader::at(&recorded)
        .read()
        .unwrap()
        .pid;
    let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
    let child = children.split_whitespace().next().unwrap();
    let mounts = std::fs::read_to_string(format!("/proc/{child}/mountinfo")).unwrap();
    let root = home.join("gvproxy");
    let data = root.join(id).join("data");
    let mut found = false;
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let target = Path::new(fields.nth(4).unwrap());
        if target.starts_with(&root) {
            assert_eq!(target, data);
            let options = fields.next().unwrap();
            assert!(options.split(',').any(|option| option == "ro"));
            found = true;
        }
    }
    assert!(found, "missing per-Box data mount");
}

async fn check_unpublished_boxes(runtime: &BoxliteRuntime, root: &Path, pid: i32) {
    let options = BoxOptions {
        rootfs: RootfsSpec::RootfsPath(std::env::var("BOXLITE_REPRO_ROOTFS").unwrap()),
        cmd: Some(vec!["/bin/sleep".into(), "300".into()]),
        ..Default::default()
    };
    let disabled = BoxOptions {
        network: NetworkSpec::Disabled,
        ..options.clone()
    };
    let c = runtime.create(disabled, None).await.unwrap();
    let d = runtime.create(options, None).await.unwrap();
    tokio::try_join!(c.start(), d.start()).unwrap();
    d.network()
        .update_outbound(OutboundNetworkConfig {
            mode: NetworkMode::Disabled,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!root.join(c.id().as_str()).exists());
    let network = d.info().await.unwrap().network.unwrap();
    assert_eq!(network.outbound.mode, NetworkMode::Disabled);
    assert!(network.published_ports.unwrap().is_empty());
    check_shared_network(root, &d, pid).await;
    tokio::try_join!(c.stop(), d.stop()).unwrap();
}

fn open(home: &Path) -> BoxliteRuntime {
    BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.into(),
        image_registries: vec![],
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires KVM, a packaged Linux runtime and BOXLITE_REPRO_ROOTFS"]
async fn shared_gvproxy_preserves_peer_traffic_across_restart() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = open(home.path());
    let root = home.path().join("gvproxy");
    let shared = std::env::var("BOXLITE_GVPROXY_MODE").as_deref() == Ok("shared");
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let a = runtime.create(server("A", None), None).await.unwrap();
    let b = runtime.create(server("B", Some(port)), None).await.unwrap();
    let id = b.id().to_string();
    drop(listener);
    tokio::try_join!(a.start(), b.start()).unwrap();
    let mut a_stream = connect(&a, "A").await;
    let pid = if shared {
        let pid = manager_pid(&root).await;
        for bx in [&a, &b] {
            check_shared_network(&root, bx, pid).await;
            check_shim_mounts(home.path(), bx.id().as_str());
        }
        check_unpublished_boxes(&runtime, &root, pid).await;
        Some(pid)
    } else {
        assert!(!root.exists());
        None
    };

    let mut b = b;
    for n in 1..=2 {
        let mut stream = connect(&b, "B").await;
        assert_eq!(stream.get_ref().get_ref().peer_addr().unwrap().port(), port);
        b.stop().await.unwrap();
        drop(b);
        b = runtime.get(&id).await.unwrap().unwrap();
        b.start().await.unwrap();
        if let Some(pid) = pid {
            check_shared_network(&root, &b, pid).await;
        }
        let next = timeout(Duration::from_secs(2), async {
            let stream = a_stream.get_mut().get_mut();
            stream.write_all(format!("{n}\n").as_bytes()).await.unwrap();
            a_stream.next_line().await.unwrap().unwrap()
        })
        .await
        .expect("A should keep responding over its original TCP connection");
        assert_eq!(next, format!("A-{n}"));
    }
    drop(connect(&b, "B").await);
    tokio::try_join!(a.stop(), b.stop()).unwrap();
    if shared {
        timeout(Duration::from_secs(5), async {
            while std::fs::read_dir(&root).unwrap().next().is_some() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("manager and both network directories should retire");
    }
}

#[tokio::test]
#[ignore = "requires KVM, a packaged Linux runtime and BOXLITE_REPRO_ROOTFS"]
async fn shared_gvproxy_detached_reopen() {
    const CHILD_HOME: &str = "BOXLITE_TEST_DETACHED_HOME";
    const NAME: &str = "detached-forward";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let runtime = open(Path::new(&home));
        if std::env::var_os("BOXLITE_GVPROXY_MODE").is_some() {
            let mut options = server("detached", None);
            options.detach = true;
            let bx = runtime.create(options, Some(NAME.into())).await.unwrap();
            bx.start().await.unwrap();
            // Wait for the background container start before exiting this client.
            drop(connect(&bx, "detached").await);
        } else {
            let bx = runtime.get(NAME).await.unwrap().unwrap();
            // The first operation attaches to the running VM and reconciles
            // its live bindings. Metadata alone cannot discover dynamic ports.
            let pid = bx.info().await.unwrap().pid.unwrap();
            bx.start().await.unwrap();
            assert_eq!(bx.info().await.unwrap().pid, Some(pid));
            drop(connect(&bx, "detached").await);
            let dir = Path::new(&home).join("gvproxy").join(bx.id().as_str());
            assert!(!dir.join("control.sock").try_exists().unwrap());
            bx.network()
                .update_outbound(OutboundNetworkConfig {
                    mode: NetworkMode::Disabled,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        return;
    }

    // Neither client stays alive to hold the management socket or Runtime lock.
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--ignored", "--exact", "shared_gvproxy_detached_reopen"])
        .env(CHILD_HOME, home.path())
        .env(
            "BOXLITE_GVPROXY_MODE",
            std::env::var("BOXLITE_GVPROXY_MODE").unwrap_or_else(|_| "embedded".into()),
        );
    let started = child.status().unwrap();
    let root = home.path().join("gvproxy");
    let shared = std::env::var("BOXLITE_GVPROXY_MODE").as_deref() == Ok("shared");
    let pid = if shared {
        Some(manager_pid(&root).await)
    } else {
        None
    };
    let result = child.env_remove("BOXLITE_GVPROXY_MODE").status();
    let runtime = open(home.path());
    let bx = runtime.get(NAME).await.unwrap().unwrap();
    if let Some(pid) = pid {
        assert_eq!(manager_pid(&root).await, pid);
    }
    bx.stop().await.unwrap();
    assert!(started.success());
    assert!(result.unwrap().success());
}
