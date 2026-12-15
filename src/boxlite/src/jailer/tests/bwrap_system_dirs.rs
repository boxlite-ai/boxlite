use super::*;

#[test]
fn inspect_system_dirs_distinguishes_usrmerge_aliases_from_binds() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["usr/lib", "usr/bin", "opt/tools"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    symlink("usr/lib", root.join("lib")).unwrap();
    symlink("/usr/bin", root.join("bin")).unwrap();
    symlink("opt/tools", root.join("sbin")).unwrap();
    symlink("usr/lib64", root.join("lib64")).unwrap();

    let dirs = inspect_system_dirs(&root);
    assert!(
        matches!(
            dirs.as_slice(),
            [SystemDir::Bind(usr), SystemDir::UsrAlias { path: lib, target: lib_target },
             SystemDir::UsrAlias { path: bin, target: bin_target }, SystemDir::Bind(sbin)]
            if usr == Path::new("/usr")
                && lib == Path::new("/lib") && lib_target == Path::new("usr/lib")
                && bin == Path::new("/bin") && bin_target == Path::new("/usr/bin")
                && sbin == Path::new("/sbin")
        ),
        "unexpected system directories: {dirs:?}"
    );
}

#[test]
fn add_system_dirs_uses_binds_when_mount_destinations_overlap_aliases() {
    let dirs = [
        SystemDir::Bind("/usr".into()),
        SystemDir::UsrAlias {
            path: "/lib".into(),
            target: "usr/lib".into(),
        },
    ];

    let mut bwrap = BwrapCommand::new();
    bwrap.add_system_dirs(
        &dirs,
        &[
            (Path::new("/opt/nonexistent-boxlite-test"), None),
            (Path::new("/lib-other"), None),
        ],
    );
    assert_eq!(
        bwrap.get_args(),
        ["--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib"]
    );

    for destination in [
        "/lib/extra",
        "/usr/lib/extra",
        "/usr",
        "relative",
        "/tmp/../lib",
    ] {
        let mut bwrap = BwrapCommand::new();
        bwrap.add_system_dirs(&dirs, &[(Path::new(destination), None)]);
        assert_eq!(
            bwrap.get_args(),
            ["--ro-bind", "/usr", "/usr", "--ro-bind", "/lib", "/lib"],
            "destination: {destination}"
        );
    }
}

#[test]
fn add_system_dirs_resolves_symlinked_mount_destinations() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let usr = root.join("usr");
    let usr_lib = usr.join("lib");
    let lib = root.join("lib");
    let other = root.join("other");
    fs::create_dir_all(&usr_lib).unwrap();
    fs::create_dir_all(&other).unwrap();

    let dirs = [
        SystemDir::Bind(usr.clone()),
        SystemDir::UsrAlias {
            path: lib.clone(),
            target: usr_lib.clone(),
        },
    ];

    let to_usr_lib = root.join("to_usr_lib");
    let broken = root.join("broken");
    let to_other = root.join("to_other");
    symlink(&usr_lib, &to_usr_lib).unwrap();
    symlink(root.join("nonexistent-target"), &broken).unwrap();
    symlink(&other, &to_other).unwrap();

    let usr_str = usr.to_string_lossy().into_owned();
    let usr_lib_str = usr_lib.to_string_lossy().into_owned();
    let lib_str = lib.to_string_lossy().into_owned();

    let broken_trailing = PathBuf::from(format!("{}/", broken.display()));
    for destination in [
        to_usr_lib.as_path(),
        &to_usr_lib.join("missing"),
        &broken,
        &broken_trailing,
    ] {
        let mut bwrap = BwrapCommand::new();
        bwrap.add_system_dirs(&dirs, &[(destination, None)]);
        assert_eq!(
            bwrap.get_args(),
            [
                "--ro-bind",
                &usr_str,
                &usr_str,
                "--ro-bind",
                &lib_str,
                &lib_str
            ],
            "destination: {}",
            destination.display()
        );
    }

    for destination in [to_other.as_path(), &to_other.join("missing")] {
        let mut bwrap = BwrapCommand::new();
        bwrap.add_system_dirs(&dirs, &[(destination, None)]);
        assert_eq!(
            bwrap.get_args(),
            [
                "--ro-bind",
                &usr_str,
                &usr_str,
                "--symlink",
                &usr_lib_str,
                &lib_str
            ],
            "destination: {}",
            destination.display()
        );
    }
}

#[test]
fn add_system_dirs_uses_pre_resolved_and_deduplicates_paths() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let broken = root.join("broken");
    symlink(root.join("nonexistent-target"), &broken).unwrap();

    let dirs = [
        SystemDir::Bind("/usr".into()),
        SystemDir::UsrAlias {
            path: "/lib".into(),
            target: "usr/lib".into(),
        },
    ];

    let mut bwrap = BwrapCommand::new();
    // Without deduplicating on the first pre_resolved entry, the second entry
    // (`broken`, None) would resolve to `None` (dangling symlink) and force
    // `--ro-bind /lib /lib` instead of `--symlink usr/lib /lib`.
    bwrap.add_system_dirs(
        &dirs,
        &[
            (broken.as_path(), Some(Path::new("/opt/safe"))),
            (broken.as_path(), None),
        ],
    );
    assert_eq!(
        bwrap.get_args(),
        ["--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib"]
    );
}

#[test]
fn add_system_dirs_without_usr_alias_binds_directly() {
    let dirs = [
        SystemDir::Bind("/usr".into()),
        SystemDir::Bind("/lib".into()),
    ];

    let mut bwrap = BwrapCommand::new();
    bwrap.add_system_dirs(&dirs, &[(Path::new("relative-invalid"), None)]);
    assert_eq!(
        bwrap.get_args(),
        ["--ro-bind", "/usr", "/usr", "--ro-bind", "/lib", "/lib"]
    );
}

#[test]
fn add_system_dirs_rejects_invalid_destination_even_with_pre_resolved() {
    let dirs = [
        SystemDir::Bind("/usr".into()),
        SystemDir::UsrAlias {
            path: "/lib".into(),
            target: "usr/lib".into(),
        },
    ];

    for invalid_dest in [Path::new("relative/path"), Path::new("/tmp/../lib")] {
        let mut bwrap = BwrapCommand::new();
        bwrap.add_system_dirs(&dirs, &[(invalid_dest, Some(Path::new("/opt/safe")))]);
        assert_eq!(
            bwrap.get_args(),
            ["--ro-bind", "/usr", "/usr", "--ro-bind", "/lib", "/lib"],
            "invalid destination should fall back to ro-bind: {}",
            invalid_dest.display()
        );
    }
}
