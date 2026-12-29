//! Run with `make cp-api-runner-kvm` on a Linux x86_64 host.
#[expect(
    dead_code,
    reason = "Only box_lifecycle uses the shared mock runtime and recovery helpers"
)]
mod support;

use boxlite_rest::{
    BoxCommand, BoxID, ContainerID, GuestSession,
    runtime::layout::{BoxFilesystemLayout, FilesystemLayout},
};
use boxlite_shared::{BoxTransport, constants::executor};
use cp_contracts::dispatch::Resources;
use cp_runner::next::{InstanceRuntime, LocalRuntime, RuntimeError};
use futures::FutureExt;
use serde_json::json;
use std::{
    collections::HashSet,
    env,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use support::{Rig, Test, Timeouts, response};
use tokio::{fs, io::AsyncReadExt, process::Command, time::timeout};
use uuid::Uuid;

// An SSH session can create a cgroup yet lack permission to move a process
// into it. Check with a disposable child before starting a detached VM.
async fn require_cgroup_access(groups: &Path) -> Test {
    let parent = if fs::try_exists(groups).await? {
        groups
    } else {
        groups.parent().ok_or("missing cgroup parent")?
    };
    let probe = parent.join(format!("api-runner-{}", Uuid::new_v4()));
    fs::create_dir(&probe).await?;
    let joined = Command::new("sh")
        .current_dir(&probe)
        .args(["-c", "test -w cgroup.kill && echo 0 > cgroup.procs"])
        .status()
        .await;
    fs::remove_dir(&probe).await?;
    assert!(
        joined?.success(),
        "need cgroup migration and cgroup.kill under {}; try systemd-run --user --scope make cp-api-runner-kvm",
        parent.display()
    );
    Ok(())
}

// Connect to the running guest directly. A probe must never start a stopped Box.
async fn boot_ids(layout: &BoxFilesystemLayout, script: &str) -> Test<(Uuid, Uuid)> {
    let session = GuestSession::new(BoxTransport::unix(layout.socket_path()));
    let mut execution = session.execution().await?;
    // The main session ID selects the Alpine container and its writable disk.
    // Without this selector, exec runs in the guest service's own rootfs.
    let main = execution
        .list_executions()
        .await?
        .into_iter()
        .find(|e| e.is_main_session)
        .ok_or("no live container session")?;
    assert!(ContainerID::is_valid(&main.execution_id));
    let command = BoxCommand::new("sh").args(["-ec", script]).env(
        executor::ENV_VAR,
        format!("{}={}", executor::CONTAINER_KEY, main.execution_id),
    );
    let mut exec = execution.exec(command, Default::default()).await?;
    drop(exec.stdin_tx);
    let mut stdout = String::new();
    while let Some(chunk) = exec.stdout_rx.recv().await {
        stdout.push_str(&chunk);
    }
    let status = exec.result_rx.recv().await.ok_or("no guest exit status")?;
    assert_eq!(
        status.exit_code,
        0,
        "boot probe: {:?}",
        exec.stderr_rx.try_recv()
    );
    let mut lines = stdout.lines();
    let saved = Uuid::try_parse(lines.next().ok_or("missing saved boot ID")?)?;
    let current = Uuid::try_parse(lines.next().ok_or("missing kernel boot ID")?)?;
    assert!(lines.next().is_none(), "unexpected guest output: {stdout}");
    println!("Guest boot IDs: saved={saved}, current={current}");
    Ok((saved, current))
}

async fn exec_and_replay(rig: &Rig<LocalRuntime>, path: &str, boot: Uuid) -> Test {
    let key = Uuid::new_v4().to_string();
    let run = || async {
        let res = rig
            .post(path)
            .header("Idempotency-Key", &key)
            .json(&json!({
                "sync": true,
                "command": "sh",
                "args": ["-ec", "cat /proc/sys/kernel/random/boot_id >> /root/exec-runs; \
                                sync; cat /root/exec-runs; echo err >&2; exit 7"]
            }))
            .send()
            .await?;
        assert_eq!(res.status(), 200, "{}", res.text().await?);
        res.bytes().await
    };
    let first = run().await?;
    let output: serde_json::Value = serde_json::from_slice(&first)?;
    assert_eq!(output["exit_code"], 7);
    assert_eq!(output["stdout"], format!("{boot}\n"));
    assert_eq!(output["stderr"], "err\n");
    assert_eq!(run().await?, first);
    Ok(())
}

async fn lifecycle(
    rig: &Rig<LocalRuntime>,
    home: &FilesystemLayout,
    instances: &mut HashSet<String>,
) -> Test {
    let spec = json!({"image":"alpine:latest","cpus":2,"memory_mib":4096,"disk_size_gb":10});
    let created = response(rig.post("").json(&spec), 201).await?;
    assert_eq!(created["status"], "running");
    let id = created["box_id"].as_str().unwrap();
    assert!(BoxID::is_valid(id));
    let (state, version, epoch, instance) = rig.record(id).await?;
    assert_eq!((state.as_str(), version, epoch), ("STARTED", 1, 1));
    assert!(BoxID::is_valid(&instance));
    // Destroy removes the directory before the final assertions and shutdown.
    instances.insert(instance.clone());
    let group_empty = || async {
        rig.runtime
            .processes_empty(instance.clone())
            .await
            .expect("read the instance cgroup")
    };
    assert!(
        !group_empty().await,
        "Create left the instance cgroup empty"
    );
    let layout = home.box_layout(&instance, false)?;
    let probe_timeout = Duration::from_secs(30);
    let (saved, first) = timeout(
        probe_timeout,
        boot_ids(
            &layout,
            "cat /proc/sys/kernel/random/boot_id > /root/runner-boot-id && sync && \
             cat /root/runner-boot-id /proc/sys/kernel/random/boot_id",
        ),
    )
    .await??;
    assert_eq!(saved, first);

    let exec = format!("/{id}/exec");
    exec_and_replay(rig, &exec, first).await?;
    // A fresh request sees every append, even if the duplicate returned a saved reply.
    let read_runs = || {
        rig.post(&exec).json(&json!({
            "sync": true, "command": "cat",
            "args": ["/root/exec-runs", "/proc/sys/kernel/random/boot_id"]
        }))
    };
    let runs = response(read_runs(), 200).await?;
    assert_eq!(runs["exit_code"], 0);
    assert_eq!(runs["stdout"], format!("{first}\n{first}\n"));
    let slow = rig.post(&exec).json(&json!({
        "sync": true, "command": "sleep", "args": ["5"], "timeout_seconds": 0.3
    }));
    assert_eq!(response(slow, 408).await?["code"], "timeout");

    let stopped = response(rig.post(&format!("/{id}/stop")), 200).await?;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(response(read_runs(), 409).await?["code"], "invalid_state");
    assert_eq!(
        rig.record(id).await?,
        ("STOPPED".into(), 2, 1, instance.clone())
    );
    // Check Stop before Start gets a chance to replace the first VM.
    timeout(Duration::from_secs(5), async {
        while !group_empty().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Stop left processes in the instance cgroup");
    assert_eq!(
        rig.runner.progress().allocated,
        Resources {
            disk_bytes: 10 << 30,
            ..Default::default()
        }
    );
    let mut header = [0; 8];
    fs::File::open(layout.disk_path())
        .await?
        .read_exact(&mut header)
        .await?;
    assert_eq!(&header, b"QFI\xfb\x00\x00\x00\x03", "expected QCOW2 v3");

    let started = response(rig.post(&format!("/{id}/start")), 200).await?;
    assert_eq!(started["status"], "running");
    assert_eq!(
        rig.record(id).await?,
        ("STARTED".into(), 3, 2, instance.clone())
    );
    assert!(!group_empty().await, "Start left the instance cgroup empty");
    let (retained, second) = timeout(
        probe_timeout,
        boot_ids(
            &layout,
            "cat /root/runner-boot-id /proc/sys/kernel/random/boot_id",
        ),
    )
    .await??;
    assert_eq!(retained, first, "guest disk lost the first boot ID");
    assert_ne!(second, first, "Start did not boot a new kernel");
    let runs = response(read_runs(), 200).await?;
    assert_eq!(runs["exit_code"], 0);
    assert_eq!(runs["stdout"], format!("{first}\n{second}\n"));

    let url = format!("{}/{id}", rig.url());
    response(
        rig.client
            .delete(format!("{url}?force=true"))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    response(rig.client.get(url).bearer_auth("owner"), 404).await?;
    assert!(
        group_empty().await,
        "Destroy left processes in the instance cgroup"
    );
    assert_eq!(rig.record(id).await?, ("DESTROYED".into(), 4, 2, instance));
    assert!(!fs::try_exists(layout.root()).await?);
    rig.assert_lifecycle_settled(id).await
}

// A failed Create can leave a detached VM before the HTTP client sees a Box ID.
// Only inspect this test's private home, after Runner has drained.
async fn cleanup_instances(
    runtime: &LocalRuntime,
    home: &FilesystemLayout,
    instances: &mut HashSet<String>,
) -> Test {
    let mut boxes = fs::read_dir(home.boxes_dir()).await?;
    while let Some(entry) = boxes.next_entry().await? {
        let id = entry
            .file_name()
            .into_string()
            .map_err(|_| "invalid instance ID")?;
        if BoxID::is_valid(&id) {
            instances.insert(id.clone());
            match runtime.remove(id.clone()).await {
                Ok(()) | Err(RuntimeError::Missing) => {}
                Err(e) => return Err(format!("could not remove test instance {id}: {e:?}").into()),
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Linux KVM, native runtime, PostgreSQL and Valkey through Envoy"]
async fn http_create_stop_start_destroy_qcow2() -> Test {
    let dir = tempfile::tempdir()?;
    let home = FilesystemLayout::new(dir.path().to_owned(), Default::default());
    let groups = PathBuf::from(env::var("RUNNER_CGROUP_PARENT")?);
    let kernel = env::var("VMM_KERNEL")?;
    require_cgroup_access(&groups).await?;
    let rig = Rig::with_runtime(
        Resources {
            cpu_milli: 4000,
            mem_mib: 8192,
            disk_bytes: 32 << 30,
        },
        // Allow for a cold image pull and Runner's 120-second native runtime timeout.
        Timeouts {
            operation: Duration::from_secs(150),
            request: Duration::from_secs(165),
            registration: Duration::from_secs(45),
            drain: Duration::from_secs(150),
        },
        Uuid::new_v4().simple().to_string(),
        Uuid::new_v4().to_string(),
        |heartbeat| Arc::new(heartbeat),
        |settings| {
            let rt = LocalRuntime::open_for_runner(
                settings,
                home.home_dir().to_owned(),
                groups.clone(),
                kernel.into(),
            );
            async move { rt.await.map(Arc::new) }
        },
    )
    .await?;
    let runtime = rig.runtime.clone();
    let mut instances = HashSet::new();
    let result = AssertUnwindSafe(async {
        timeout(
            Duration::from_secs(600),
            lifecycle(&rig, &home, &mut instances),
        )
        .await
        .expect("HTTP lifecycle timed out")
    })
    .catch_unwind()
    .await;
    let shutdown = AssertUnwindSafe(rig.shutdown()).catch_unwind().await;
    if !matches!(result, Ok(Ok(())))
        && let Err(error) = cleanup_instances(&runtime, &home, &mut instances).await
    {
        eprintln!("Runtime cleanup failed: {error}");
    }
    // Clean up before propagating either failure, without masking the cause.
    let mut cleanup = Ok(());
    for id in instances {
        if let Err(error) = fs::remove_dir(groups.join(&id)).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("Could not remove test cgroup {id}: {error}");
            cleanup = Err(error.into());
        }
    }
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    shutdown.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    cleanup
}
