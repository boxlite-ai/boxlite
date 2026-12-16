//! Quota and membership failures must not prevent delivery of the shim configuration.

use super::ShimSpawner;
use crate::BoxOptions;
use crate::jailer::Jail;
use crate::runtime::id::BoxIDMint;
use crate::runtime::layout::{BoxFilesystemLayout, FsLayoutConfig};
use nix::mount::{MsFlags, mount};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
#[ignore = "requires Linux root, mount namespaces, and bubblewrap"]
fn fractional_cpus_cgroup_failures_allow_spawn() {
    assert_eq!(unsafe { libc::geteuid() }, 0, "test requires root");
    assert!(crate::jailer::bwrap::is_available(), "test requires bwrap");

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
    let quota = cgroups
        .path()
        .join("boxlite")
        .join(id.as_str())
        .join("cpu.max");
    for (cpus, expected) in [
        (None, None),
        (Some(2.0), None),
        (Some(0.5), None),
        (Some(0.5), Some("50000 100000")),
    ] {
        let options = BoxOptions {
            cpus,
            ..Default::default()
        };
        let config = "guest config";
        let mut spawner = ShimSpawner::new(&binary, &layout, id.as_str(), &options);
        if shell.starts_with("/nix/store") {
            spawner = spawner.with_extra_ro_paths(vec!["/nix/store".into()]);
        }
        let (jail, keepalive, child_setup) = spawner.build_jail_and_watchdog(true).unwrap();
        jail.prepare().unwrap();
        // A regular directory cannot accept CLONE_INTO_CGROUP. Provide only
        // cpu.max in the last case to isolate a failed join after a good write.
        if expected.is_some() {
            fs::File::create(&quota).unwrap();
        }
        let mut spawned = spawner
            .finish_spawn(&jail, keepalive, child_setup, config)
            .expect("a cgroup failure must not block startup");
        if let Some(expected) = expected {
            assert_eq!(fs::read_to_string(&quota).unwrap(), expected);
        }
        assert!(spawned.child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(&marker).unwrap(), config);
        fs::remove_file(&marker).unwrap();
    }
    layout.cleanup().unwrap();
}
