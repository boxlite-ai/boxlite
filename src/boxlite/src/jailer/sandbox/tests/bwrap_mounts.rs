use super::*;
use crate::runtime::advanced_options::ResourceLimits;

fn tempdir_with(dirs: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for d in dirs {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    (dir, root)
}

fn mount_plan(root: &Path, paths: &[(&str, bool)]) -> Vec<(std::path::PathBuf, bool)> {
    let limits = ResourceLimits::default();
    bind_mounts(&SandboxContext {
        id: "test-mounts",
        paths: paths
            .iter()
            .map(|&(p, writable)| PathAccess {
                path: root.join(p),
                writable,
            })
            .collect(),
        unix_sockets: Default::default(),
        resource_limits: &limits,
        network_enabled: false,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: false,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    })
    .into_iter()
    .map(|pa| (pa.path.strip_prefix(root).unwrap().to_owned(), pa.writable))
    .collect()
}

#[test]
fn bind_mounts_readonly_parent_suppresses_writable_descendants() {
    let (_dir, root) = tempdir_with(&[
        "bases/writable/protected/redundant",
        "bases/writable/redundant",
        "bases-sibling",
    ]);
    std::fs::write(root.join("bases/image.ext4"), []).unwrap();
    let mounts = mount_plan(
        &root,
        &[
            ("bases/writable/protected", false),
            ("bases/writable/protected", true),
            ("bases/writable/redundant", true),
            ("bases/writable", true),
            ("bases/image.ext4", false),
            ("bases", false),
            ("bases/writable/protected/redundant", false),
            ("bases-sibling", false),
        ],
    );
    assert_eq!(
        mounts,
        [("bases".into(), false), ("bases-sibling".into(), false)]
    );
}

#[test]
fn bind_mounts_writable_parent_preserves_readonly_override_after_rw() {
    let (_dir, root) = tempdir_with(&["work/sub", "work/locked/rw-child", "other"]);
    let mounts = mount_plan(
        &root,
        &[
            ("work/sub", true),
            ("work/locked/rw-child", true),
            ("work/locked", false),
            ("work", true),
            ("other", false),
        ],
    );
    assert_eq!(
        mounts,
        [
            ("work".into(), true),
            ("other".into(), false),
            ("work/locked".into(), false),
        ]
    );
}

// The same path mounted both read-write and read-only resolves to the
// writable grant: per-mount read-only enforcement belongs to the VMM, so a
// read-only twin must not strip the writable mount's host access.
#[test]
fn bind_mounts_exact_path_conflict_resolves_writable() {
    let (_dir, root) = tempdir_with(&["shared"]);
    let mounts = mount_plan(&root, &[("shared", true), ("shared", false)]);
    assert_eq!(mounts, [("shared".into(), true)]);
}

#[test]
fn bind_mounts_preserve_mounts_overlapping_symlink_names_and_targets() {
    let (_dir, root) = tempdir_with(&["aliases", "real/target/nested", "unrelated/nested"]);
    std::os::unix::fs::symlink("../real/target", root.join("aliases/link")).unwrap();
    let mounts = mount_plan(
        &root,
        &[
            ("aliases/link", false),
            ("real/target/nested", true),
            ("unrelated/nested", false),
            ("aliases", false),
            ("real", true),
            ("unrelated", false),
        ],
    );
    assert_eq!(
        mounts,
        [
            ("real/target/nested".into(), true),
            ("real".into(), true),
            ("aliases/link".into(), false),
            ("aliases".into(), false),
            ("unrelated".into(), false),
        ]
    );
    let (_dir2, root2) = tempdir_with(&["z/deep/path", "a/b", "a/c"]);
    std::os::unix::fs::symlink("a/b", root2.join("link")).unwrap();
    let mounts = mount_plan(
        &root2,
        &[
            ("z/deep/path", true),
            ("a", true),
            ("a/c", false),
            ("link", false),
        ],
    );
    let pos = |p: &str| mounts.iter().position(|(m, _)| m == Path::new(p)).unwrap();
    assert!(
        pos("a") < pos("a/c")
            && pos("a/c") < pos("link")
            && mounts.contains(&("z/deep/path".into(), true))
    );
}

#[test]
fn bind_mounts_nonexistent_path_preserves_rw_before_ro_order() {
    let (_dir, root) = tempdir_with(&["existing", "plain"]);
    let mounts = mount_plan(
        &root,
        &[
            ("existing/missing", true),
            ("existing", false),
            ("plain", false),
        ],
    );
    assert_eq!(
        mounts,
        [
            ("existing/missing".into(), true),
            ("existing".into(), false),
            ("plain".into(), false),
        ]
    );
}

#[test]
fn apply_readonly_parent_suppresses_writable_child_in_bwrap() {
    if !bwrap::is_available() || bwrap::can_create_user_namespace().is_err() {
        eprintln!(
            "skipping apply_readonly_parent_suppresses_writable_child_in_bwrap: bwrap or userns not available"
        );
        return;
    }

    let (_dir, root) = tempdir_with(&["ro_parent/rw_child", "rw_control"]);
    let ro_child = root.join("ro_parent/rw_child");
    let rw_control = root.join("rw_control");

    let limits = Box::leak(Box::new(ResourceLimits::default()));
    let ctx = SandboxContext {
        id: "test-ro-suppresses-rw",
        paths: vec![
            PathAccess {
                path: root.join("ro_parent"),
                writable: false,
            },
            PathAccess {
                path: ro_child.clone(),
                writable: true,
            },
            PathAccess {
                path: rw_control.clone(),
                writable: true,
            },
        ],
        unix_sockets: Default::default(),
        resource_limits: limits,
        network_enabled: false,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: true,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    };

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("test -d \"$1\" || exit 11; if touch \"$1/probe.txt\" 2>/dev/null; then exit 10; fi; touch \"$2/probe.txt\"")
        .arg("sh")
        .arg(&ro_child)
        .arg(&rw_control);
    BwrapSandbox::new().apply(&ctx, &mut cmd);

    let output = cmd.output().expect("execute bwrap ro-parent test");
    assert!(
        output.status.success(),
        "bwrap execution failed (status={:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !ro_child.join("probe.txt").exists(),
        "writable child under readonly parent must remain read-only"
    );
    assert!(
        rw_control.join("probe.txt").exists(),
        "independent writable control directory must be writable"
    );
}

#[test]
fn apply_skips_network_binds_when_network_disabled() {
    let limits = ResourceLimits::default();
    let ctx = SandboxContext {
        id: "test-net-disabled",
        paths: Vec::new(),
        unix_sockets: Default::default(),
        resource_limits: &limits,
        network_enabled: false,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: true,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    };

    let cmd = Command::new("/bin/true");
    let bwrap_cmd = BwrapSandbox::new().build_bwrap_command(&ctx, &cmd);
    let args = bwrap_cmd.get_args();

    for network_path in [
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/dev/net/tun",
    ] {
        assert!(
            !args.iter().any(|arg| arg == network_path),
            "unexpected network bind {network_path} when network_enabled=false: {args:?}"
        );
    }
}

#[test]
fn apply_binds_existing_network_paths_when_network_enabled() {
    let limits = ResourceLimits::default();
    let ctx = SandboxContext {
        id: "test-net-enabled",
        paths: Vec::new(),
        unix_sockets: Default::default(),
        resource_limits: &limits,
        network_enabled: true,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: true,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    };

    let cmd = Command::new("/bin/true");
    let bwrap_cmd = BwrapSandbox::new().build_bwrap_command(&ctx, &cmd);
    let args = bwrap_cmd.get_args();

    for network_path in [
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/dev/net/tun",
    ] {
        if Path::new(network_path).exists() {
            assert!(
                args.iter().any(|arg| arg == network_path),
                "expected network bind {network_path} when network_enabled=true: {args:?}"
            );
        }
    }
}

#[test]
fn bind_mounts_resolved_matches_expected_mounts() {
    let (_dir, root) = tempdir_with(&["plain/sub", "plain/locked", "target", "aliases"]);
    std::os::unix::fs::symlink("../target", root.join("aliases/link")).unwrap();

    let limits = ResourceLimits::default();
    let ctx = SandboxContext {
        id: "test-resolved-equiv",
        paths: vec![
            PathAccess {
                path: root.join("plain/sub"),
                writable: true,
            },
            PathAccess {
                path: root.join("plain/locked"),
                writable: false,
            },
            PathAccess {
                path: root.join("plain"),
                writable: true,
            },
            PathAccess {
                path: root.join("aliases/link"),
                writable: false,
            },
        ],
        unix_sockets: Default::default(),
        resource_limits: &limits,
        network_enabled: false,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: false,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    };

    let paths: Vec<_> = ctx.writable_paths().chain(ctx.readonly_paths()).collect();
    let resolved: Vec<_> = paths.iter().map(|pa| pa.path.canonicalize().ok()).collect();

    let from_resolved: Vec<_> = bind_mounts_resolved(&paths, &resolved)
        .into_iter()
        .map(|pa| (pa.path.clone(), pa.writable))
        .collect();
    let expected = vec![
        (root.join("plain"), true),
        (root.join("aliases/link"), false),
        (root.join("plain/locked"), false),
    ];

    assert_eq!(from_resolved, expected);
}

#[test]
fn build_bwrap_command_binds_valid_symlink_and_nonexistent_paths() {
    let (_dir, root) = tempdir_with(&["target", "aliases"]);
    let symlink_path = root.join("aliases/link");
    std::os::unix::fs::symlink("../target", &symlink_path).unwrap();
    let missing_rw = root.join("missing/rw");
    let missing_ro = root.join("missing/ro");

    let limits = ResourceLimits::default();
    let ctx = SandboxContext {
        id: "test-shared-resolved-paths",
        paths: vec![
            PathAccess {
                path: missing_rw.clone(),
                writable: true,
            },
            PathAccess {
                path: symlink_path.clone(),
                writable: false,
            },
            PathAccess {
                path: missing_ro.clone(),
                writable: false,
            },
        ],
        unix_sockets: Default::default(),
        resource_limits: &limits,
        network_enabled: false,
        sandbox_profile: None,
        shim_cache_dir: None,
        detached: false,
        runtime_policy: crate::jailer::ShimRuntimePolicy::default(),
    };

    let cmd = Command::new("/bin/true");
    let bwrap_cmd = BwrapSandbox::new().build_bwrap_command(&ctx, &cmd);
    let args = bwrap_cmd.get_args();

    let missing_rw_str = missing_rw.to_string_lossy();
    let symlink_str = symlink_path.to_string_lossy();
    let missing_ro_str = missing_ro.to_string_lossy();

    let rw_pos = args
        .windows(3)
        .position(|w| w == ["--bind", missing_rw_str.as_ref(), missing_rw_str.as_ref()])
        .unwrap_or_else(|| panic!("expected --bind for {missing_rw_str}: {args:?}"));
    let symlink_pos = args
        .windows(3)
        .position(|w| w == ["--ro-bind", symlink_str.as_ref(), symlink_str.as_ref()])
        .unwrap_or_else(|| panic!("expected --ro-bind for {symlink_str}: {args:?}"));
    let ro_pos = args
        .windows(3)
        .position(|w| {
            w == [
                "--ro-bind",
                missing_ro_str.as_ref(),
                missing_ro_str.as_ref(),
            ]
        })
        .unwrap_or_else(|| panic!("expected --ro-bind for {missing_ro_str}: {args:?}"));

    assert!(
        rw_pos < symlink_pos && rw_pos < ro_pos,
        "expected rw --bind before ro --ro-bind mounts: {args:?}"
    );
}
