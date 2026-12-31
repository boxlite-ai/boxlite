//! Native KVM first-box acceptance: initramfs PID 1 boot, ready notification and exec.
//! Run with `make test:integration:vmm:native` on Linux x86_64 with /dev/kvm.

mod common;

use anyhow::{Context, ensure};
use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder, native_vmm};
use boxlite::runtime::layout::{BoxFilesystemLayout, FilesystemLayout};
use boxlite::runtime::options::BoxliteOptions;
use boxlite::{BoxliteError, BoxliteRuntime, LiteBox, ResizeOptions, VmmKind};
use boxlite_test_utils::home::PerTestBoxHome;
use futures::{FutureExt, StreamExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// Console lines the diskless initramfs boot must reach, in order.
const PROGRESS: &[&str] = &[
    "virtio_blk virtio0: [vda]",
    "Run /boxlite/bin/boxlite-guest as init process",
    "[guest] T+0ms: agent starting",
    "tracing initialized",
    "init bootstrap completed",
    "zygote started",
    "tmpfs mounted",
    "kernel hardening applied",
    "loopback ready",
    "server bound (vsock:2695)",
];

fn native_runtime(home: &PerTestBoxHome) -> BoxliteRuntime {
    RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::CustomKernel)
    .enable(ExperimentalFeature::NativeVmm)
    .build()
    .expect("create the native runtime")
}

/// Asserts that each of `steps` is found in `log`, in that order.
fn assert_in_order(log: &str, steps: &[&str]) {
    let mut rest = log;
    for step in steps {
        let Some(at) = rest.find(step) else {
            panic!("missing {step:?} after the earlier steps; console:\n{log}");
        };
        rest = &rest[at + step.len()..];
    }
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a boxlite-shim built with native"]
async fn first_box_runs_boxlite_guest_as_pid_1_on_initramfs() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);

    let mut options = common::alpine_opts();
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel)
            .with_format(KernelFormat::Elf)
            // Linux passes these variables to PID 1. Enable device logging
            // so the console can distinguish a plain mount from a resize.
            .with_command_line(
                "console=hvc0 panic=-1 reboot=k BOXLITE_GUEST_BOOT_TIMING=1 \
                 RUST_LOG=warn,boxlite_guest::storage::block_device=debug",
            ),
    );
    native_vmm::configure(&mut options);
    let bx = runtime.create(options, None).await.expect("create the box");

    bx.start().await.expect("native box must become ready");
    let setup = bx
        .exec(boxlite::BoxCommand::new("sh").args([
            "-c",
            "printf '#!/bin/sh\nexit 23\n' > /tmp/native-entrypoint; chmod +x /tmp/native-entrypoint",
        ]))
        .await
        .expect("create a script entrypoint");
    assert_eq!(setup.wait().await.unwrap().exit_code, 0);
    let execution = bx
        .exec(boxlite::BoxCommand::new("/tmp/native-entrypoint").user("root"))
        .await
        .expect("native exec of a shebang script");
    assert_eq!(execution.wait().await.unwrap().exit_code, 23);

    let console_log = home
        .path
        .join("boxes")
        .join(bx.id().as_str())
        .join("logs")
        .join("console.log");
    let console = std::fs::read_to_string(&console_log)
        .unwrap_or_else(|e| panic!("read {}: {e}", console_log.display()));
    println!("--- console.log ---\n{console}");

    assert_in_order(&console, PROGRESS);
    assert!(
        !console.contains("virtio_blk virtio1: [vdb]"),
        "native initramfs boot must not attach a vdb guest rootfs disk; console:\n{console}"
    );
    assert!(
        !console.contains("Mounted root (ext4 filesystem)"),
        "native initramfs boot must not mount an ext4 guest root; console:\n{console}"
    );
    assert!(
        !console.contains("Unable to mount root fs"),
        "the kernel did not mount the guest root"
    );
    assert!(!console.contains("Failed to connect to notify vsock"));
    assert!(!console.contains("Kernel panic"), "console:\n{console}");
    assert!(
        console.contains("Mounted block device:"),
        "console:\n{console}"
    );
    assert!(
        !console.contains("Resizing ext4 filesystem on"),
        "default disk sizing must not resize the mounted root filesystem"
    );

    bx.stop().await.expect("stop the native box");
    runtime
        .remove(bx.id().as_str(), true)
        .await
        .expect("remove the native box");
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm and a boxlite-shim with embedded boot assets"]
async fn first_box_boots_from_builtin_kernel_and_initramfs() {
    let home = PerTestBoxHome::new();
    let runtime = RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .build()
    .expect("create the native runtime without custom kernel feature");

    let mut options = common::alpine_opts();
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.expect("create the box");

    bx.start()
        .await
        .expect("native box must boot from built-in kernel and initramfs");
    let output = shell_output(&bx, "printf builtin-ok").await;
    assert_eq!(output, "builtin-ok");

    let cmdline = shell_output(&bx, "cat /proc/cmdline").await;
    assert!(
        cmdline.contains("rdinit=/boxlite/bin/boxlite-guest"),
        "builtin boot must pass rdinit=/boxlite/bin/boxlite-guest; cmdline: {cmdline}"
    );
    assert!(
        !cmdline.contains("root=/dev/vdb"),
        "builtin boot must not pass root=/dev/vdb; cmdline: {cmdline}"
    );

    let console_log = home
        .path
        .join("boxes")
        .join(bx.id().as_str())
        .join("logs")
        .join("console.log");
    let console = std::fs::read_to_string(&console_log)
        .unwrap_or_else(|e| panic!("read {}: {e}", console_log.display()));
    println!("--- console.log ---\n{console}");

    // DEFAULT_CMDLINE includes `quiet`, suppressing kernel pr_info boot lines on
    // the serial console. Ordered console boot assertions live in
    // `first_box_runs_boxlite_guest_as_pid_1_on_initramfs`, which omits `quiet`.
    assert!(
        !console.contains("virtio_blk virtio1: [vdb]"),
        "native builtin boot must not attach a vdb guest rootfs disk; console:\n{console}"
    );
    assert!(
        !console.contains("Mounted root (ext4 filesystem)"),
        "native builtin boot must not mount an ext4 guest root; console:\n{console}"
    );
    assert!(
        !console.contains("Unable to mount root fs"),
        "the kernel did not mount the guest root"
    );
    assert!(!console.contains("Failed to connect to notify vsock"));
    assert!(!console.contains("Kernel panic"), "console:\n{console}");

    bx.stop().await.expect("stop the native box");
    runtime
        .remove(bx.id().as_str(), true)
        .await
        .expect("remove the native box");
}

async fn shell_output(bx: &LiteBox, script: &str) -> String {
    let mut execution = bx
        .exec(boxlite::BoxCommand::new("sh").args(["-c", script]))
        .await
        .unwrap();
    let mut output = String::new();
    if let Some(mut stdout) = execution.stdout() {
        while let Some(chunk) = stdout.next().await {
            output.push_str(&chunk);
        }
    }
    assert_eq!(
        execution.wait().await.unwrap().exit_code,
        0,
        "script: {script}"
    );
    output
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with KVM, VMM_KERNEL and a native runtime"]
async fn online_cpu_resize_survives_restart() {
    let home = PerTestBoxHome::new_in("/tmp");
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.cpus = Some(1.0);
    options.max_cpus = Some(4);
    options.detach = true;
    options.advanced.security.jailer_enabled = false;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(std::env::var_os("VMM_KERNEL").unwrap()).with_format(KernelFormat::Elf),
    );
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.unwrap();
    bx.start().await.unwrap();
    let online = "cat /sys/devices/system/cpu/online";
    assert_eq!(shell_output(&bx, online).await.trim(), "0");
    // Make resize the first operation on a fresh handle to the running VM.
    let id = bx.id().to_string();
    drop(bx);
    drop(runtime);
    let runtime = native_runtime(&home);
    let bx = runtime.get(&id).await.unwrap().unwrap();
    for (cores, ids) in [(4.0, "0-3"), (2.0, "0-1")] {
        let result = bx
            .resize(ResizeOptions {
                cpus: Some(cores),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.cpus.unwrap().cores(), cores);
        assert_eq!(shell_output(&bx, online).await.trim(), ids);
    }
    bx.stop().await.unwrap();
    drop(bx);
    let restarted = runtime.get(&id).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    assert_eq!(shell_output(&restarted, online).await.trim(), "0-1");
    let result = restarted
        .resize(ResizeOptions {
            cpus: Some(4.0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(result.max_cpus, 4);
    assert_eq!(shell_output(&restarted, online).await.trim(), "0-3");
    restarted.stop().await.unwrap();
}

async fn root_capacity_kib(bx: &LiteBox) -> u64 {
    shell_output(bx, "df -Pk / | awk 'NR==2 {print $2}'")
        .await
        .trim()
        .parse()
        .unwrap()
}

async fn guest_managed_bytes(bx: &LiteBox) -> u64 {
    let kib = shell_output(bx, "awk '/^MemTotal:/ {print $2}' /proc/meminfo").await;
    kib.trim().parse::<u64>().unwrap() << 10
}

async fn mapped_hotplug_mib(home: &PerTestBoxHome, bx: &LiteBox) -> u64 {
    let layout = BoxFilesystemLayout::new(
        home.path.join("boxes").join(bx.id().as_str()),
        Default::default(),
        false,
    );
    let exchange = async {
        let mut socket = UnixStream::connect(layout.sockets().vmm_sock())
            .await
            .unwrap();
        let body = r#"{"target_mib":null}"#;
        let request = format!(
            "POST /v1/memory HTTP/1.1\r\nHost: vmm\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(
            head.starts_with("HTTP/1.1 200 "),
            "unexpected shim reply: {response}"
        );
        let reply: serde_json::Value = serde_json::from_str(body).unwrap();
        reply["Ok"]["memory"]["mapped_mib"].as_u64().unwrap()
    };
    tokio::time::timeout(Duration::from_secs(5), exchange)
        .await
        .expect("read mapped hotplug slots from the live shim")
}

fn open_box_db(home: &PerTestBoxHome, flags: rusqlite::OpenFlags) -> rusqlite::Connection {
    let layout = FilesystemLayout::new(home.path.clone(), Default::default());
    rusqlite::Connection::open_with_flags(layout.db_dir().join("boxlite.db"), flags).unwrap()
}

fn configured_disk_size_gb(
    db: &rusqlite::Connection,
    bx: &LiteBox,
) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT json_extract(json, '$.options.disk_size_gb') FROM box_config WHERE id = ?1",
        [bx.id().as_str()],
        |row| row.get(0),
    )
}

fn completed_disk_size_gb(
    db: &rusqlite::Connection,
    bx: &LiteBox,
) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT json_extract(json, '$.disk_size_gb') FROM box_state WHERE id = ?1",
        [bx.id().as_str()],
        |row| row.get(0),
    )
}

async fn resize_with_lost_shim_reply(
    bx: &LiteBox,
    target: ResizeOptions,
    socket_path: &Path,
    db: &rusqlite::Connection,
) -> anyhow::Result<()> {
    let target_gib = target.disk_size_gb.context("expected an explicit target")?;
    let previous_target = completed_disk_size_gb(db, bx)?;
    let shim_path = socket_path.with_file_name("resize-shim.sock");
    std::fs::rename(socket_path, &shim_path).context("move the live shim socket")?;

    let exchange = async {
        let listener = UnixListener::bind(socket_path)?;
        let proxy = async {
            let (mut client, _) = listener.accept().await?;
            // Sample the database before the shim can receive the request.
            let target_at_dispatch = completed_disk_size_gb(db, bx);
            let mut shim = UnixStream::connect(&shim_path).await?;
            let (mut shim_read, mut shim_write) = shim.split();
            let mut reply = String::new();
            // The shim closes after its HTTP response. Dropping the client here
            // leaves the response unread by the runtime.
            tokio::select! {
                result = shim_read.read_to_string(&mut reply) => { result?; }
                result = tokio::io::copy(&mut client, &mut shim_write) => {
                    result?;
                    anyhow::bail!("resize client closed before the shim replied");
                }
            }
            Ok::<_, anyhow::Error>((target_at_dispatch?, reply))
        };
        let (resize, intercepted) = tokio::join!(bx.resize(target), proxy);
        Ok::<_, anyhow::Error>((resize, intercepted?))
    };
    let exchange = tokio::time::timeout(Duration::from_secs(20), exchange).await;
    std::fs::rename(&shim_path, socket_path).context("restore the live shim socket")?;
    let (resize, (target_at_dispatch, reply)) =
        exchange.context("intercept the resize reply")??;

    let (headers, body) = reply
        .split_once("\r\n\r\n")
        .context("read the shim response")?;
    ensure!(
        headers.starts_with("HTTP/1.1 200 "),
        "shim response: {reply}"
    );
    let body: serde_json::Value = serde_json::from_str(body)?;
    ensure!(
        body == serde_json::json!({"Ok":{"disk_size":target_gib << 30}}),
        "shim resize result: {body}"
    );
    ensure!(
        matches!(&resize, Err(BoxliteError::Engine(message))
            if message.contains("completion is unknown") && message.contains("retry the target")),
        "unexpected resize result after dropping the successful shim reply: {resize:?}"
    );
    ensure!(
        target_at_dispatch == previous_target,
        "dispatch changed the completed disk target from {previous_target:?} to {target_at_dispatch:?}"
    );
    ensure!(
        completed_disk_size_gb(db, bx)? == previous_target,
        "a lost reply changed the completed disk target"
    );
    Ok(())
}

fn write_newc_entry(
    out: &mut impl std::io::Write,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> std::io::Result<()> {
    let namesize = u32::try_from(name.len() + 1)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "name too long"))?;
    let filesize = u32::try_from(data.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "data too large"))?;
    let header = format!(
        "070701{ino:08X}{mode:08X}{uid:08X}{gid:08X}{nlink:08X}{mtime:08X}{filesize:08X}\
         {devmajor:08X}{devminor:08X}{rdevmajor:08X}{rdevminor:08X}{namesize:08X}{check:08X}",
        uid = 0u32,
        gid = 0u32,
        mtime = 0u32,
        devmajor = 0u32,
        devminor = 0u32,
        rdevmajor = 0u32,
        rdevminor = 0u32,
        check = 0u32,
    );
    out.write_all(header.as_bytes())?;
    out.write_all(name.as_bytes())?;
    out.write_all(&[0])?;
    let pad = [0u8; 3];
    let name_pad = (4 - ((header.len() + name.len() + 1) % 4)) % 4;
    if name_pad > 0 {
        out.write_all(&pad[..name_pad])?;
    }
    out.write_all(data)?;
    let data_pad = (4 - (data.len() % 4)) % 4;
    if data_pad > 0 {
        out.write_all(&pad[..data_pad])?;
    }
    Ok(())
}

/// Build an uncompressed `newc` cpio initramfs matching `src/shim/build_initramfs.rs`,
/// substituting `resize2fs_path` at `/boxlite/bin/resize2fs`.
fn build_probe_initramfs(
    guest_path: &Path,
    mke2fs_path: &Path,
    resize2fs_path: &Path,
    output_path: &Path,
) -> anyhow::Result<()> {
    const MODE_DIR_755: u32 = 0o040_755;
    const MODE_DIR_1777: u32 = 0o041_777;
    const MODE_REG_755: u32 = 0o100_755;
    const MODE_SYMLINK: u32 = 0o120_777;

    let mut out = std::io::BufWriter::new(std::fs::File::create(output_path)?);
    let mut ino = 1u32;
    for (dir, mode) in [
        ("boxlite", MODE_DIR_755),
        ("boxlite/bin", MODE_DIR_755),
        ("dev", MODE_DIR_755),
        ("proc", MODE_DIR_755),
        ("sys", MODE_DIR_755),
        ("tmp", MODE_DIR_1777),
        ("var", MODE_DIR_755),
        ("var/tmp", MODE_DIR_1777),
        ("run", MODE_DIR_755),
    ] {
        write_newc_entry(&mut out, ino, mode, 2, dir, &[])?;
        ino += 1;
    }
    for (entry, source) in [
        ("boxlite/bin/boxlite-guest", guest_path),
        ("boxlite/bin/mke2fs", mke2fs_path),
        ("boxlite/bin/resize2fs", resize2fs_path),
    ] {
        let data = std::fs::read(source)
            .with_context(|| format!("read {} for probe initramfs", source.display()))?;
        write_newc_entry(&mut out, ino, MODE_REG_755, 1, entry, &data)?;
        ino += 1;
    }
    for (link, target) in [
        ("boxlite/bin/mkfs.ext4", "mke2fs"),
        ("init", "boxlite/bin/boxlite-guest"),
    ] {
        write_newc_entry(&mut out, ino, MODE_SYMLINK, 1, link, target.as_bytes())?;
        ino += 1;
    }
    write_newc_entry(&mut out, 0, 0, 1, "TRAILER!!!", &[])?;
    std::io::Write::flush(&mut out)?;
    Ok(())
}

#[test]
fn probe_initramfs_contains_expected_layout_and_probe_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let guest = dir.path().join("boxlite-guest");
    let mke2fs = dir.path().join("guest-mke2fs");
    let probe = dir.path().join("guest-boot-probe");
    let initramfs = dir.path().join("probe-initramfs.cpio");
    std::fs::write(&guest, b"guest-bin-1").unwrap();
    std::fs::write(&mke2fs, b"mke2fs-12").unwrap();
    std::fs::write(&probe, b"resize-probe-123").unwrap();

    build_probe_initramfs(&guest, &mke2fs, &probe, &initramfs).unwrap();

    let bytes = std::fs::read(&initramfs).unwrap();
    assert_eq!(bytes.len() % 4, 0, "newc archive must be 4-byte aligned");
    let mut pos = 0usize;
    let mut entries = Vec::new();
    while pos < bytes.len() {
        assert_eq!(&bytes[pos..pos + 6], b"070701");
        let h = &bytes[pos + 6..pos + 110];
        let hex = |range: std::ops::Range<usize>| {
            u32::from_str_radix(std::str::from_utf8(&h[range]).unwrap(), 16).unwrap()
        };
        let mode = hex(8..16);
        let nlink = hex(32..40);
        let filesize = hex(48..56) as usize;
        let namesize = hex(88..96) as usize;
        pos += 110;
        let name = std::str::from_utf8(&bytes[pos..pos + namesize - 1])
            .unwrap()
            .to_string();
        assert_eq!(bytes[pos + namesize - 1], 0);
        pos += namesize;
        pos += (4 - (pos % 4)) % 4;
        let data = bytes[pos..pos + filesize].to_vec();
        pos += filesize;
        pos += (4 - (pos % 4)) % 4;
        entries.push((name, mode, nlink, data));
    }

    let names: Vec<&str> = entries.iter().map(|(n, _, _, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "boxlite",
            "boxlite/bin",
            "dev",
            "proc",
            "sys",
            "tmp",
            "var",
            "var/tmp",
            "run",
            "boxlite/bin/boxlite-guest",
            "boxlite/bin/mke2fs",
            "boxlite/bin/resize2fs",
            "boxlite/bin/mkfs.ext4",
            "init",
            "TRAILER!!!",
        ]
    );
    assert_eq!(entries[5].1, 0o041_777); // tmp
    assert_eq!(entries[7].1, 0o041_777); // var/tmp
    assert_eq!(entries[9].1, 0o100_755);
    assert_eq!(entries[9].3, b"guest-bin-1");
    assert_eq!(entries[10].1, 0o100_755);
    assert_eq!(entries[10].3, b"mke2fs-12");
    assert_eq!(entries[11].1, 0o100_755);
    assert_eq!(entries[11].3, b"resize-probe-123");
    assert_eq!(entries[12].1, 0o120_777);
    assert_eq!(entries[12].3, b"mke2fs");
    assert_eq!(entries[13].1, 0o120_777);
    assert_eq!(entries[13].3, b"boxlite/bin/boxlite-guest");
    assert_eq!(entries[14].1, 0);
    assert_eq!(entries[14].2, 1);
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn online_resize_allows_other_execs_to_exit() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL");
    let guest = std::env::var_os("VMM_GUEST")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            boxlite::util::find_binary("boxlite-guest").expect("find boxlite-guest")
        });
    let mke2fs = boxlite::util::find_binary("guest-mke2fs").expect("find guest-mke2fs");
    let original_resize2fs =
        boxlite::util::find_binary("guest-resize2fs").expect("find guest-resize2fs");
    let probe = std::path::PathBuf::from(
        std::env::var_os("VMM_GUEST_PROBE")
            .filter(|value| !value.is_empty())
            .expect("set VMM_GUEST_PROBE"),
    );

    let fixture = tempfile::tempdir().unwrap();
    let initramfs_path = fixture.path().join("probe-initramfs.cpio");
    build_probe_initramfs(&guest, &mke2fs, &probe, &initramfs_path).unwrap();

    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.cpus = Some(1.0);
    options.disk_size_gb = Some(10);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel)
            .with_format(KernelFormat::Elf)
            .with_initramfs(&initramfs_path),
    );
    native_vmm::configure(&mut options);
    let bx = runtime.create(options, None).await.unwrap();
    let layout = BoxFilesystemLayout::new(
        home.path.join("boxes").join(bx.id().as_str()),
        Default::default(),
        false,
    );
    let gate = layout.shared_dir().join("resize-reaper-probe");
    std::fs::create_dir_all(&gate).unwrap();
    std::fs::copy(original_resize2fs, gate.join("resize2fs")).unwrap();
    bx.start().await.unwrap();

    let mut exec = bx
        .exec(boxlite::BoxCommand::new("sh").args(["-c", "read -r input; exit 23"]))
        .await
        .unwrap();
    let mut stdin = exec.stdin().unwrap();
    std::fs::write(gate.join("armed"), b"").unwrap();
    let resize = bx.resize(ResizeOptions {
        disk_size_gb: Some(20),
        ..ResizeOptions::default()
    });
    tokio::pin!(resize);
    let (exec_wait, ssh_disable) = tokio::select! {
        result = &mut resize => panic!("resize returned before reaching the gate: {result:?}"),
        concurrent = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !gate.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("resize2fs never reached the gate");
            stdin.write_all(b"exit\n").await.unwrap();
            let ssh = bx.ssh();
            let deadline = Duration::from_secs(3);
            tokio::join!(
                tokio::time::timeout(deadline, exec.wait()),
                tokio::time::timeout(deadline, ssh.disable()),
            )
        } => concurrent,
    };
    // Release the fixture, finish the real ext4 resize, and stop even on regression.
    std::fs::write(gate.join("release"), b"").unwrap();
    let grown = resize.await;
    let stopped = bx.stop().await;
    let removed = runtime.remove(bx.id().as_str(), true).await;
    assert_eq!(grown.unwrap().disk_size_gb, 20);
    stopped.unwrap();
    removed.unwrap();
    assert_eq!(
        exec_wait
            .expect("exec exit was blocked while resize2fs was running")
            .unwrap()
            .exit_code,
        23
    );
    let status = ssh_disable
        .expect("SSH disable was blocked while resize2fs was running")
        .expect("disable SSH while resize2fs is running");
    assert!(!status.enabled);
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn resize_after_snapshot_restore_uses_the_restored_disk_size() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.disk_size_gb = Some(10);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    native_vmm::configure(&mut options);
    let bx = runtime.create(options, None).await.unwrap();
    let id = bx.id().to_string();
    bx.start().await.unwrap();
    bx.stop().await.unwrap();
    drop(bx);

    let bx = runtime.get(&id).await.unwrap().unwrap();
    let snapshot = bx
        .snapshots()
        .create(Default::default(), "before-growth")
        .await
        .unwrap();
    assert_eq!(snapshot.disk_info.container_disk_bytes, 10_u64 << 30);
    bx.start().await.unwrap();
    let grown = bx
        .resize(ResizeOptions {
            disk_size_gb: Some(20),
            ..ResizeOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.disk_size_gb, 20);
    let db = open_box_db(&home, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY);
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(20));
    assert_eq!(configured_disk_size_gb(&db, &bx).unwrap(), Some(10));
    bx.stop().await.unwrap();
    drop(bx);

    let bx = runtime.get(&id).await.unwrap().unwrap();
    bx.snapshots().restore(&snapshot.name).await.unwrap();
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(20));

    let archive = bx
        .export(Default::default(), &home.path.join("restored.boxlite"))
        .await
        .unwrap();
    let imported = runtime.import_box(archive, None).await.unwrap();
    let imported_configured_gib = configured_disk_size_gb(&db, &imported).unwrap();
    let imported_completed_gib = completed_disk_size_gb(&db, &imported).unwrap();
    imported.start().await.unwrap();
    let imported_disk = imported.resize(ResizeOptions::default()).await.unwrap();
    let imported_filesystem_kib = root_capacity_kib(&imported).await;
    imported.stop().await.unwrap();
    runtime.remove(imported.id().as_str(), true).await.unwrap();

    bx.start().await.unwrap();
    let restored = bx.resize(ResizeOptions::default()).await.unwrap();
    assert_eq!(restored.disk_size_gb, 10);
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(20));

    let grown = bx
        .resize(ResizeOptions {
            disk_size_gb: Some(15),
            ..ResizeOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.disk_size_gb, 15);
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(15));
    assert_eq!(configured_disk_size_gb(&db, &bx).unwrap(), Some(10));
    bx.stop().await.unwrap();
    runtime.remove(&id, true).await.unwrap();

    assert_eq!(imported_disk.disk_size_gb, 10);
    assert!(
        (9 * 1024 * 1024..=10 * 1024 * 1024).contains(&imported_filesystem_kib),
        "the imported root filesystem must use the restored 10 GiB disk: {imported_filesystem_kib} KiB"
    );
    assert_eq!(imported_configured_gib, Some(20));
    assert_eq!(imported_completed_gib, None);
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn online_disk_growth_keeps_workloads_and_recovers_an_interrupted_filesystem_step() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL");
    let temp_dir = std::env::temp_dir();
    let home = PerTestBoxHome::new_in(
        temp_dir
            .to_str()
            .expect("test temp directory must be UTF-8"),
    );
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.disk_size_gb = Some(10);
    options.detach = true;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    native_vmm::configure(&mut options);
    let bx = runtime.create(options, None).await.unwrap();
    bx.start().await.unwrap();
    assert_eq!(
        bx.resize(ResizeOptions::default())
            .await
            .unwrap()
            .disk_size_gb,
        10
    );
    assert!(matches!(
        bx.resize(ResizeOptions {
            disk_size_gb: Some(9),
            ..ResizeOptions::default()
        })
        .await,
        Err(BoxliteError::InvalidArgument(_))
    ));
    let workload = bx.exec(boxlite::BoxCommand::new("sh").args([
        "-c", "touch /tmp/resize-running; while [ ! -e /tmp/resize-finished ]; do sleep 0.01; done; exit 23",
    ])).await.unwrap();
    shell_output(
        &bx,
        "while [ ! -e /tmp/resize-running ]; do sleep 0.01; done",
    )
    .await;
    let layout = BoxFilesystemLayout::new(
        home.path.join("boxes").join(bx.id().as_str()),
        Default::default(),
        false,
    );
    let vmm_socket = layout.sockets().vmm_sock();
    let db = open_box_db(&home, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY);
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), None);
    let target = ResizeOptions {
        disk_size_gb: Some(20),
        ..ResizeOptions::default()
    };
    let initial_capacity = root_capacity_kib(&bx).await;
    if let Err(error) = resize_with_lost_shim_reply(&bx, target, &vmm_socket, &db).await {
        let stop = bx.stop().await;
        let remove = runtime.remove(bx.id().as_str(), true).await;
        panic!("resize with lost shim reply: {error:#}\nstop: {stop:?}\nremove: {remove:?}");
    }
    assert_eq!(
        root_capacity_kib(&bx).await,
        initial_capacity,
        "the filesystem step remains pending after losing the shim reply"
    );
    assert_eq!(
        bx.resize(ResizeOptions::default())
            .await
            .unwrap()
            .disk_size_gb,
        20
    );
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), None);
    assert_eq!(bx.resize(target).await.unwrap().disk_size_gb, 20);
    let capacity = root_capacity_kib(&bx).await;
    assert!(
        capacity > 19 * 1024 * 1024,
        "filesystem capacity: {capacity} KiB"
    );
    let completed_gib = completed_disk_size_gb(&db, &bx).unwrap();
    let configured_gib = configured_disk_size_gb(&db, &bx).unwrap();
    shell_output(&bx, "touch /tmp/resize-finished; dd if=/dev/zero of=/past-old-end bs=1M seek=11264 count=1 2>/dev/null; sync").await;
    assert_eq!(
        workload.wait().await.unwrap().exit_code,
        23,
        "the in-flight workload survived growth"
    );
    drop(workload);
    if completed_gib != Some(20) || configured_gib != Some(10) {
        bx.stop().await.unwrap();
        runtime.remove(bx.id().as_str(), true).await.unwrap();
    }
    assert_eq!(completed_gib, Some(20));
    assert_eq!(configured_gib, Some(10));
    bx.resize(target).await.unwrap();

    // Lose the host after sending device growth: no reply is read, no guest RPC runs.
    let mut control = UnixStream::connect(&vmm_socket).await.unwrap();
    let body = serde_json::json!({"block_id":"vda","bytes":24_u64 << 30}).to_string();
    let request = format!(
        "POST /v1/resize-disk HTTP/1.1\r\n\
         Host: vmm\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    control.write_all(request.as_bytes()).await.unwrap();
    drop(control);
    tokio::time::timeout(Duration::from_secs(15), async {
        while bx
            .resize(ResizeOptions::default())
            .await
            .unwrap()
            .disk_size_gb
            != 24
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("query recovers the device growth without its reply");
    assert_eq!(
        root_capacity_kib(&bx).await,
        capacity,
        "query must leave the filesystem step pending"
    );
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(20));

    // An unavailable shim leaves the completed disk target intact.
    let hidden_socket = vmm_socket.with_file_name("resize-shim.sock");
    std::fs::rename(&vmm_socket, &hidden_socket).unwrap();
    let undispatched = bx
        .resize(ResizeOptions {
            disk_size_gb: Some(30),
            ..ResizeOptions::default()
        })
        .await;
    std::fs::rename(&hidden_socket, &vmm_socket).unwrap();
    assert!(matches!(undispatched, Err(BoxliteError::Unsupported(_))));
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), Some(20));

    let id = bx.id().to_string();
    drop(bx);
    drop(runtime);
    let runtime = native_runtime(&home);
    let adopted = runtime.get(&id).await.unwrap().unwrap();
    assert_eq!(
        adopted
            .resize(ResizeOptions::default())
            .await
            .unwrap()
            .disk_size_gb,
        24
    );
    assert_eq!(completed_disk_size_gb(&db, &adopted).unwrap(), Some(20));

    adopted.stop().await.unwrap();
    let restarted = runtime.get(&id).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    assert_eq!(
        restarted
            .resize(ResizeOptions::default())
            .await
            .unwrap()
            .disk_size_gb,
        24
    );
    let restarted_capacity = root_capacity_kib(&restarted).await;
    let restarted_target = completed_disk_size_gb(&db, &restarted).unwrap();
    if restarted_capacity != capacity || restarted_target != Some(20) {
        restarted.stop().await.unwrap();
        runtime.remove(&id, true).await.unwrap();
    }
    assert_eq!(
        restarted_capacity, capacity,
        "starting with the existing disk leaves ext4 growth pending"
    );
    assert_eq!(restarted_target, Some(20));
    let grown = restarted
        .resize(ResizeOptions {
            disk_size_gb: Some(24),
            ..ResizeOptions::default()
        })
        .await
        .unwrap();
    assert_eq!(grown.disk_size_gb, 24);
    let capacity = root_capacity_kib(&restarted).await;
    assert!(
        capacity > 23 * 1024 * 1024,
        "retry completed ext4 growth: {capacity} KiB"
    );
    assert_eq!(completed_disk_size_gb(&db, &restarted).unwrap(), Some(24));
    // Write 21 GiB to verify the recovered filesystem can use the grown disk.
    let fill = tokio::time::timeout(Duration::from_secs(180), async {
        restarted
            .exec(boxlite::BoxCommand::new("sh").args([
                "-c",
                "dd if=/dev/zero of=/grow-fill bs=1M count=21504 2>/dev/null && sync && rm /grow-fill /past-old-end",
            ]))
            .await?
            .wait()
            .await
    })
    .await;
    restarted.stop().await.unwrap();
    runtime.remove(&id, true).await.unwrap();
    assert_eq!(
        fill.expect("write 21 GiB to the recovered filesystem")
            .unwrap()
            .exit_code,
        0
    );
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn first_native_boot_uses_creation_size_with_legacy_state() {
    assert_native_boot_disk(BootDisk::LegacyState).await;
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn first_native_boot_uses_latest_completed_disk_target() {
    assert_native_boot_disk(BootDisk::NewWithCompletedTarget).await;
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn failed_native_boot_recreates_missing_disk_at_latest_completed_target() {
    assert_native_boot_disk(BootDisk::MissingAfterFailure).await;
}

#[tokio::test]
#[ignore = "requires Linux x86_64 with /dev/kvm, VMM_KERNEL and a native runtime"]
async fn failed_native_boot_reuses_intact_disk_and_preserves_data() {
    assert_native_boot_disk(BootDisk::RestoredAfterFailure).await;
}

enum BootDisk {
    LegacyState,
    NewWithCompletedTarget,
    MissingAfterFailure,
    RestoredAfterFailure,
}

async fn assert_native_boot_disk(scenario: BootDisk) {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.disk_size_gb = Some(10);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    native_vmm::configure(&mut options);
    let mut bx = runtime.create(options, None).await.unwrap();
    let db = open_box_db(&home, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE);
    if matches!(
        scenario,
        BootDisk::MissingAfterFailure | BootDisk::RestoredAfterFailure
    ) {
        bx.start().await.unwrap();
        if matches!(scenario, BootDisk::RestoredAfterFailure) {
            shell_output(&bx, "printf preserved > /boot-retry-marker; sync").await;
        }
        bx.stop().await.unwrap();
        let id = bx.id().to_string();
        drop(bx);
        bx = runtime.get(&id).await.unwrap().unwrap();

        let layout =
            BoxFilesystemLayout::new(home.path.join("boxes").join(&id), Default::default(), false);
        let disk = layout.disk_path();
        let saved_disk = disk.with_file_name("before-failed-start.qcow2");
        std::fs::rename(&disk, &saved_disk).unwrap();
        let error = bx.start().await.unwrap_err();
        assert!(
            matches!(&error, BoxliteError::Storage(message)
                if message.contains("Cannot restart: container rootfs disk not found")),
            "{error}"
        );
        let status: String = db
            .query_row("SELECT status FROM box_state WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(status, "failed");
        if matches!(scenario, BootDisk::RestoredAfterFailure) {
            std::fs::rename(saved_disk, disk).unwrap();
        }
    }
    assert_eq!(configured_disk_size_gb(&db, &bx).unwrap(), Some(10));
    assert_eq!(completed_disk_size_gb(&db, &bx).unwrap(), None);
    let update_state = match scenario {
        BootDisk::LegacyState => {
            "UPDATE box_state SET json = json_remove(json, '$.disk_size_gb') WHERE id = ?1"
        }
        _ => "UPDATE box_state SET json = json_set(json, '$.disk_size_gb', 20) WHERE id = ?1",
    };
    assert_eq!(db.execute(update_state, [bx.id().as_str()]).unwrap(), 1);

    bx.start()
        .await
        .expect("native box starts with its root disk");
    let actual_gib = bx
        .resize(ResizeOptions::default())
        .await
        .unwrap()
        .disk_size_gb;
    let capacity = root_capacity_kib(&bx).await;
    let marker = if matches!(scenario, BootDisk::RestoredAfterFailure) {
        Some(shell_output(&bx, "cat /boot-retry-marker 2>/dev/null || true").await)
    } else {
        None
    };
    bx.stop().await.unwrap();
    runtime.remove(bx.id().as_str(), true).await.unwrap();

    let expected_gib = match scenario {
        BootDisk::LegacyState | BootDisk::RestoredAfterFailure => 10,
        BootDisk::NewWithCompletedTarget | BootDisk::MissingAfterFailure => 20,
    };
    assert_eq!(actual_gib, expected_gib);
    assert!(
        (((expected_gib - 1) << 20)..=(expected_gib << 20)).contains(&capacity),
        "filesystem must use the {expected_gib} GiB disk: {capacity} KiB"
    );
    if let Some(marker) = marker {
        assert_eq!(marker, "preserved");
    }
}

#[tokio::test]
#[ignore = "requires Linux x86_64 KVM, the qualified VMM_KERNEL and current boxlite-guest"]
async fn memory_resize_rejects_a_kernel_without_automatic_onlining() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.memory_mib = Some(512);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel)
            .with_format(KernelFormat::Elf)
            .with_command_line("console=hvc0 panic=-1 reboot=k memhp_default_state=offline"),
    );
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        bx.start().await.unwrap();
        let query = bx.resize(ResizeOptions::default()).await.unwrap();
        assert_eq!(query.memory_mib, None);
        let error = bx
            .resize(ResizeOptions {
                memory_mib: Some(768),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, BoxliteError::Unsupported(message) if message.contains("automatic onlining"))
        );
        bx.stop().await.unwrap();
    })
    .catch_unwind()
    .await;
    let cleanup = runtime.remove(bx.id().as_str(), true).await;
    if let Err(panic) = result {
        if let Err(error) = cleanup {
            eprintln!("box cleanup failed: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    cleanup.unwrap();
}

#[tokio::test]
#[ignore = "requires Linux x86_64 KVM, the qualified VMM_KERNEL and current boxlite-guest"]
async fn memory_resize_enforces_address_space_limit_during_growth() {
    const CHILD: &str = "BOXLITE_TEST_MEMORY_RESIZE_RLIMIT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "memory_resize_enforces_address_space_limit_during_growth",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "isolated RLIMIT_AS regression: {status}");
        return;
    }
    // Set the limit only in the isolated test process and its shim descendants.
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, stack-allocated `libc::rlimit` struct for `RLIMIT_AS`.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut limit) }, 0);
    limit.rlim_cur = (4 << 30).min(limit.rlim_max);
    // SAFETY: `limit` was populated by `getrlimit` and clamps `rlim_cur` to `rlim_max`.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);

    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.memory_mib = Some(1024);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.unwrap();
    let scenario = std::panic::AssertUnwindSafe(async {
        bx.start()
            .await
            .expect("boot RAM fits the inherited address-space limit");
        let request = |target| ResizeOptions {
            memory_mib: Some(target),
            ..Default::default()
        };
        let grown = bx.resize(request(1280)).await.unwrap();
        assert_eq!(grown.memory_mib, Some(1280));
        assert_eq!(grown.pending_memory_mib, None);

        let error = bx.resize(request(4608)).await.unwrap_err();
        assert!(
            matches!(&error, BoxliteError::Engine(message) if message.contains("is incomplete")),
            "unexpected resize error: {error}"
        );
        let progress = bx.resize(ResizeOptions::default()).await.unwrap();
        assert_eq!(progress.requested_memory_mib, Some(4608));
        assert_eq!(progress.memory_mib, Some(1280));
        assert_eq!(progress.pending_memory_mib, Some(4608));
        assert!(mapped_hotplug_mib(&home, &bx).await < 3584);

        bx.stop().await.unwrap();
    })
    .catch_unwind()
    .await;
    let cleanup = runtime.remove(bx.id().as_str(), true).await;
    if let Err(panic) = scenario {
        if let Err(error) = cleanup {
            eprintln!("box cleanup failed: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    cleanup.unwrap();
}

#[tokio::test]
#[ignore = "requires Linux x86_64 KVM, the qualified VMM_KERNEL and current boxlite-guest"]
async fn memory_resize_preserves_runtime_mounts_across_restart() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("probe"), "mounted").unwrap();

    let mut options = common::alpine_opts();
    options.memory_mib = Some(512);
    options.detach = true;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.unwrap();
    let id = bx.id().to_string();

    let result = std::panic::AssertUnwindSafe(async {
        bx.start().await.unwrap();
        let grown = bx
            .resize(ResizeOptions {
                memory_mib: Some(1024),
                ..Default::default()
            })
            .await
            .expect("resize must retain its baseline through the startup state write");
        assert_eq!(grown.memory_mib, Some(1024));

        let mount = bx
            .mount()
            .add(boxlite::MountOptions {
                source: source.path().to_owned(),
                target: "/resize-mount".into(),
                read_only: true,
                managed_volume: None,
                sub_path: None,
            })
            .await
            .unwrap();
        assert_eq!(mount.state, boxlite::MountState::Mounted);
        assert_eq!(
            shell_output(&bx, "cat /resize-mount/probe").await,
            "mounted"
        );

        bx.stop().await.unwrap();
        let restarted = runtime.get(&id).await.unwrap().unwrap();
        restarted.start().await.unwrap();
        let restored = restarted.resize(ResizeOptions::default()).await.unwrap();
        assert_eq!(restored.memory_mib, Some(1024));
        assert_eq!(restored.plugged_hotplug_memory_mib, Some(512));
        assert_eq!(
            shell_output(&restarted, "cat /resize-mount/probe").await,
            "mounted"
        );
    })
    .catch_unwind()
    .await;
    let cleanup = runtime.remove(&id, true).await;
    if let Err(panic) = result {
        if let Err(error) = cleanup {
            eprintln!("box cleanup failed: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    cleanup.unwrap();
}

#[tokio::test]
#[ignore = "requires Linux x86_64 KVM, the qualified VMM_KERNEL and current boxlite-guest"]
async fn online_memory_resize_updates_workload_limit_and_restores_completed_target() {
    let kernel = std::env::var_os("VMM_KERNEL").expect("set VMM_KERNEL or run make vmm:boot");
    let home = PerTestBoxHome::new();
    let runtime = native_runtime(&home);
    let mut options = common::alpine_opts();
    options.rootfs = boxlite::runtime::options::RootfsSpec::Image("python:3.12-alpine".into());
    options.memory_mib = Some(512);
    options.detach = true;
    // Reading physical page numbers requires CAP_SYS_ADMIN in the guest.
    options.advanced.privileged = true;
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(kernel).with_format(KernelFormat::Elf),
    );
    options.advanced.engine = Some(VmmKind::Native);
    let bx = runtime.create(options, None).await.unwrap();
    let box_id = bx.id().to_string();
    let scenario = std::panic::AssertUnwindSafe(exercise_native_memory_resize(&home, runtime, bx))
        .catch_unwind()
        .await;
    if let Err(panic) = scenario {
        if let Err(error) = native_runtime(&home).remove(&box_id, true).await {
            eprintln!("cleanup failed after scenario failure: {error}");
        }
        std::panic::resume_unwind(panic);
    }
}

async fn exercise_native_memory_resize(
    home: &PerTestBoxHome,
    runtime: BoxliteRuntime,
    bx: LiteBox,
) {
    bx.start().await.unwrap();
    let query = ResizeOptions::default();
    let request = |target| ResizeOptions {
        memory_mib: Some(target),
        ..Default::default()
    };
    let read_workload_limit =
        r#"group=$(sed -n 's/^0:://p' /proc/self/cgroup); cat "/sys/fs/cgroup$group/memory.max""#;
    assert_eq!(
        shell_output(&bx, read_workload_limit).await.trim(),
        "536870912"
    );
    let over_ceiling = bx.resize(request(4224)).await.unwrap_err();
    assert!(
        matches!(&over_ceiling, BoxliteError::InvalidState(msg) if msg.contains("4096")),
        "unexpected over-ceiling error: {over_ceiling}"
    );
    let initial_guest_bytes = guest_managed_bytes(&bx).await;
    let grown = bx.resize(request(1024)).await.unwrap();
    assert_eq!(
        guest_managed_bytes(&bx).await - initial_guest_bytes,
        512 << 20
    );
    assert_eq!(grown.memory_mib, Some(1024));
    assert_eq!(
        shell_output(&bx, read_workload_limit).await.trim(),
        "1073741824"
    );

    let pin_hotplug_page = r#"
import ctypes, mmap, os, struct, time

page = mmap.PAGESIZE
length = 640 << 20
ram = mmap.mmap(-1, length, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
ram[::page] = b'x' * (length // page)
address = ctypes.addressof(ctypes.c_char.from_buffer(ram))
with open('/proc/self/pagemap', 'rb', buffering=0) as pages:
    pages.seek(address // page * 8)
    entries = pages.read(length // page * 8)
pfn_mask = (1 << 55) - 1
for i, (entry,) in enumerate(struct.iter_unpack('Q', entries)):
    physical = (entry & pfn_mask) * page
    if entry >> 63 and (4 << 30) <= physical < (4 << 30) + (512 << 20):
        break
else:
    raise RuntimeError('workload has no present page in the new RAM')

class IOVec(ctypes.Structure):
    _fields_ = [('address', ctypes.c_void_p), ('length', ctypes.c_size_t)]

# vmsplice holds a page reference until the pipe is read. Drop all other pages
# so the test exercises guest migration of this page without inducing an OOM.
reader, writer = os.pipe()
libc = ctypes.CDLL(None, use_errno=True)
vec = IOVec(address + i * page, page)
if libc.vmsplice(writer, ctypes.byref(vec), ctypes.c_ulong(1), 0) != page:
    raise OSError(ctypes.get_errno(), 'vmsplice')
ram.close()
open('/tmp/mem-ready', 'w').close()
while not os.path.exists('/tmp/mem-release'):
    time.sleep(.05)
assert os.read(reader, page)[0] == ord('x')
"#;
    let workload = bx
        .exec(boxlite::BoxCommand::new("python3").args(["-c", pin_hotplug_page]))
        .await
        .unwrap();
    shell_output(
        &bx,
        "for i in $(seq 1 100); do test -f /tmp/mem-ready && exit 0; sleep .1; done; exit 1",
    )
    .await;

    let result = bx.resize(request(512)).await;
    if let Ok(resources) = result {
        shell_output(&bx, "touch /tmp/mem-release").await;
        let exit = tokio::time::timeout(std::time::Duration::from_secs(3), workload.wait()).await;
        panic!("busy shrink completed: {resources:?}; workload result: {exit:?}");
    }
    let incomplete = result.unwrap_err();
    assert!(incomplete.to_string().contains("incomplete"));
    let busy = bx.resize(query).await.unwrap();
    assert_eq!(busy.requested_memory_mib, Some(512));
    assert_eq!(busy.memory_mib, Some(1024));
    assert!(busy.plugged_hotplug_memory_mib.unwrap_or(0) > 0);
    assert_eq!(
        shell_output(&bx, read_workload_limit).await.trim(),
        "1073741824"
    );

    let box_id = bx.id().to_string();
    let workload_id = workload.id().to_string();
    let pid_file = home.path.join("boxes").join(&box_id).join("shim.pid");
    let shim = std::fs::read(&pid_file).unwrap();
    drop(workload);
    drop(bx);
    drop(runtime);

    let runtime = native_runtime(home);
    let bx = runtime.get(&box_id).await.unwrap().unwrap();
    let progress = bx.resize(query).await.unwrap();
    assert_eq!(std::fs::read(&pid_file).unwrap(), shim);
    assert_eq!(progress.pending_memory_mib, Some(512));
    assert_eq!(progress.memory_mib, Some(1024));
    assert!(matches!(
        bx.resize(request(768)).await,
        Err(BoxliteError::InvalidState(_))
    ));
    let workload = bx.executions().get(&workload_id).await.unwrap();
    shell_output(&bx, "touch /tmp/mem-release").await;
    assert_eq!(workload.wait().await.unwrap().exit_code, 0);

    // Keep a writer active across the shrink and verify all data written.
    let writer = bx.exec(boxlite::BoxCommand::new("sh").args([
        "-c",
        "set -e; tr '\\0' 'B' < /dev/zero | head -c 1048576 > /tmp/io-block; tr '\\0' 'A' < /dev/zero | head -c 8388608 > /resize-io; while ! test -f /tmp/io-finish; do dd if=/tmp/io-block of=/resize-io bs=1M count=1 conv=notrunc; touch /tmp/io-ready; sleep 0.1; done; sync",
    ])).await.unwrap();
    shell_output(
        &bx,
        "for i in $(seq 1 100); do test -f /tmp/io-ready && exit 0; sleep .1; done; exit 1",
    )
    .await;
    // Linux starts retrying busy unplug operations at 50 seconds and doubles
    // that interval. Each SDK call still observes its own 60-second deadline.
    let shrunk = tokio::time::timeout(Duration::from_secs(240), async {
        loop {
            match bx.resize(request(512)).await {
                Ok(resources) => break resources,
                Err(BoxliteError::Engine(message)) if message.contains("is incomplete") => {}
                Err(error) => panic!("retrying the memory shrink failed: {error}"),
            }
        }
    })
    .await;
    let shrunk = match shrunk {
        Ok(shrunk) => shrunk,
        Err(error) => panic!(
            "released memory never converged: {error}; state: {:?}",
            bx.resize(query).await
        ),
    };
    assert_eq!(shrunk.memory_mib, Some(512));
    assert_eq!(guest_managed_bytes(&bx).await, initial_guest_bytes);
    assert_eq!(mapped_hotplug_mib(home, &bx).await, 0);
    shell_output(&bx, "touch /tmp/io-finish").await;
    assert_eq!(writer.wait().await.unwrap().exit_code, 0);
    shell_output(&bx, "size=$(wc -c </resize-io); test \"$size\" -eq 8388608 && test \"$(sha256sum /resize-io | cut -d' ' -f1)\" = \"$({ tr '\\0' 'B' < /dev/zero | head -c 1048576; tr '\\0' 'A' < /dev/zero | head -c 7340032; } | sha256sum | cut -d' ' -f1)\"").await;
    assert_eq!(
        shell_output(&bx, read_workload_limit).await.trim(),
        "536870912"
    );

    bx.resize(request(768)).await.unwrap();
    bx.stop().await.unwrap();
    let restarted = runtime.get(&box_id).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    let restored = restarted.resize(query).await.unwrap();
    assert_eq!(restored.memory_mib, Some(768));
    assert_eq!(restored.plugged_hotplug_memory_mib, Some(256));
    assert_eq!(
        shell_output(&restarted, read_workload_limit).await.trim(),
        "805306368"
    );
    restarted.stop().await.unwrap();
    runtime.remove(&box_id, true).await.unwrap();
}
