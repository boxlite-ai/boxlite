//! A Linux Box boots only inside a cgroup that holds its CPU quota.
//! The rejection test replaces the cgroup filesystem in a private mount
//! namespace; quota enforcement has separate KVM acceptance.

use super::ShimSpawner;
use crate::BoxOptions;
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use nix::mount::{MsFlags, mount};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn fractional_cpus_membership_rejects_a_shim_outside_the_box_cgroup() {
    let mut outside = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let error =
        crate::jailer::cgroup::verify_cpu_quota("membership-test", outside.id(), (50_000, 100_000))
            .expect_err("a shim outside the Box cgroup must fail verification");
    let _ = outside.kill();
    let _ = outside.wait();
    assert!(
        error.to_string().contains("belongs to"),
        "unexpected error: {error}"
    );
}

#[test]
#[ignore = "requires Linux root and mount namespaces"]
fn fractional_cpus_cgroup_without_quota_rejects_spawn() {
    assert_eq!(unsafe { libc::geteuid() }, 0, "test requires root");

    // Isolate this test thread's mounts before replacing the cgroup filesystem.
    // Recursive private propagation prevents any bind from reaching the host.
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNS) }, 0);
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .unwrap();
    let cgroups = tempfile::tempdir().unwrap();
    fs::create_dir_all(cgroups.path().join("boxlite")).unwrap();
    for parent in [cgroups.path().to_path_buf(), cgroups.path().join("boxlite")] {
        fs::write(parent.join("cgroup.controllers"), "cpu memory pids").unwrap();
        fs::write(parent.join("cgroup.subtree_control"), "cpu memory pids").unwrap();
    }
    // Directories created below carry no control files, so no quota can be written.
    mount(
        Some(cgroups.path()),
        "/sys/fs/cgroup",
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();

    let id = BoxIDMint::mint();
    let home = tempfile::tempdir().unwrap();
    let layout = BoxFilesystemLayout::new(
        home.path().join("boxes").join(id.as_str()),
        FsLayoutConfig::without_bind_mount(),
        false,
    );
    layout.prepare().unwrap();
    let helpers = tempfile::tempdir().unwrap();
    let binary = helpers.path().join("membership-helper");
    let marker = layout.logs_dir().join("executed");
    let quoted_marker = marker.to_str().unwrap().replace('\'', "'\\''");
    fs::write(
        &binary,
        format!("#!/bin/sh\nIFS= read -r config || :\n[ -z \"$config\" ] || printf %s \"$config\" > '{quoted_marker}'\n"),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let mut options = BoxOptions {
        cpus: Some(0.5),
        ..Default::default()
    };
    // The quota is required with or without the jailer.
    options.advanced.security.jailer_enabled = false;

    let error = ShimSpawner::new(&binary, &layout, id.as_str(), &options)
        .spawn("guest config must stay in the parent", true)
        .err()
        .expect("a cgroup that cannot hold the quota must reject startup");

    assert!(
        error.to_string().contains("cpu.max"),
        "unexpected error: {error}"
    );
    assert!(!marker.exists(), "shim received start configuration");
    assert!(
        !crate::jailer::cgroup::cgroup_path(id.as_str()).exists(),
        "failed launch left a cgroup behind"
    );
    layout.cleanup().unwrap();
}
