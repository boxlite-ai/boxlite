//! A missing CPU controller must not prevent delivery of the shim configuration.

use super::ShimSpawner;
use crate::BoxOptions;
use crate::jailer::cgroup::{CpuQuotaError, verify_cpu_quota};
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use nix::mount::{MsFlags, mount};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn fractional_cpus_detects_wrong_membership_and_unreadable_pid() {
    let id = BoxIDMint::mint();
    assert!(matches!(
        verify_cpu_quota(id.as_str(), std::process::id(), "50000 100000"),
        Err(CpuQuotaError::Membership)
    ));
    assert!(matches!(
        verify_cpu_quota(id.as_str(), 0, "50000 100000"),
        Err(CpuQuotaError::Read(..))
    ));
}

#[test]
#[ignore = "requires Linux root and mount namespaces"]
fn fractional_cpus_cgroup_without_quota_allows_spawn() {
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
    // On NixOS the sandbox's /bin/sh symlink and its loader live in the store.
    let shell = fs::canonicalize("/bin/sh").unwrap();
    for cpus in [None, Some(2.0), Some(0.5)] {
        let options = BoxOptions {
            cpus,
            ..Default::default()
        };
        let config = "guest config";
        let mut spawner = ShimSpawner::new(&binary, &layout, id.as_str(), &options);
        if shell.starts_with("/nix/store") {
            spawner = spawner.with_extra_ro_paths(vec!["/nix/store".into()]);
        }
        let mut spawned = spawner
            .spawn(config, true)
            .expect("missing cpu.max must not block startup");
        assert!(spawned.child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(&marker).unwrap(), config);
        fs::remove_file(&marker).unwrap();
    }
    layout.cleanup().unwrap();
}
