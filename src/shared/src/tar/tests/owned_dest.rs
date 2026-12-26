use super::*;
use nix::unistd::{Gid, Uid};
use std::os::unix::fs::symlink;
use tar::EntryType::Regular;

async fn upload(
    root: &Path,
    dest: &str,
    entries: &[(&str, tar::EntryType, &str)],
    opts: UnpackContext,
) -> BoxliteResult<()> {
    unpack_stream_owned(
        archive_of(entries),
        root.join(dest),
        opts,
        root.to_owned(),
        (Uid::current().as_raw(), Gid::current().as_raw()),
        |_| Ok(()),
    )
    .await
}

async fn check_destination(absolute: bool, tree: bool) {
    let tmp = copy_policy_tempdir();
    let root = tmp.path().join("root");
    let outside = tmp.path().join("data");
    let target = if absolute {
        outside.as_path()
    } else {
        Path::new("../data")
    };
    // Give both interpretations a real directory. Even a failed ownership
    // handoff must not leave a write in the sibling directory.
    let inside = root.join(if absolute {
        outside.strip_prefix("/").unwrap()
    } else {
        Path::new("data")
    });
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir(&outside).unwrap();
    symlink(target, root.join("alias")).unwrap();
    let (dest, leaf) = if tree {
        ("alias", "item")
    } else {
        ("alias/renamed", "renamed")
    };
    std::fs::write(outside.join(leaf), b"original").unwrap();
    let result = upload(&root, dest, &[("item", Regular, "")], default_unpack(true)).await;
    assert_eq!(std::fs::read(outside.join(leaf)).unwrap(), b"original");
    result.unwrap();
    assert_eq!(std::fs::read(inside.join(leaf)).unwrap(), b"item");
}

#[tokio::test]
async fn absolute_parent_file() {
    check_destination(true, false).await;
}

#[tokio::test]
async fn absolute_directory_tree() {
    check_destination(true, true).await;
}

#[tokio::test]
async fn relative_parent_file() {
    check_destination(false, false).await;
}

#[tokio::test]
async fn relative_directory_tree() {
    check_destination(false, true).await;
}

#[tokio::test]
async fn new_parents_stay_in_root_for_both_overwrite_modes() {
    for overwrite in [true, false] {
        let tmp = copy_policy_tempdir();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir(tmp.path().join("data")).unwrap();
        symlink("../data", root.join("alias")).unwrap();
        let result = upload(
            &root,
            "alias/new/",
            &[("sub/file", Regular, "")],
            uc(overwrite, true, true),
        )
        .await;
        assert!(!tmp.path().join("data/new").exists());
        result.unwrap();
        assert_eq!(
            std::fs::read(root.join("data/new/sub/file")).unwrap(),
            b"sub/file"
        );
    }
}

#[tokio::test]
async fn archive_parents_stay_below_the_selected_directory() {
    let tmp = copy_policy_tempdir();
    let root = tmp.path();
    std::fs::create_dir(root.join("dest")).unwrap();
    std::fs::create_dir(root.join("other")).unwrap();
    symlink("../other", root.join("dest/link")).unwrap();
    let result = upload(
        root,
        "dest",
        &[("link/new/file", Regular, "")],
        default_unpack(false),
    )
    .await;
    assert!(!root.join("other/new").exists());
    assert!(result.is_err());
}

#[tokio::test]
async fn in_root_links_keep_directory_and_file_semantics() {
    use std::os::unix::fs::MetadataExt;
    use tar::EntryType::{Link, Symlink};
    let tmp = copy_policy_tempdir();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("usr/lib")).unwrap();
    symlink("usr/lib", root.join("lib")).unwrap();
    let entries = [
        ("bin/tool", Regular, ""),
        ("alias", Link, "bin/tool"),
        ("pointer", Symlink, "bin/tool"),
    ];
    upload(root, "lib", &entries, default_unpack(true))
        .await
        .unwrap();
    let dir = root.join("usr/lib");
    assert_eq!(
        std::fs::metadata(dir.join("alias")).unwrap().ino(),
        std::fs::metadata(dir.join("bin/tool")).unwrap().ino()
    );
    assert_eq!(
        std::fs::read_link(dir.join("pointer")).unwrap(),
        Path::new("bin/tool")
    );
    let result = upload(
        root,
        "lib/missing/file",
        &[("data", Regular, "")],
        uc(true, false, false),
    )
    .await;
    assert!(result.is_err());
    assert!(!dir.join("missing").exists());
    let result = upload(
        root,
        "lib/pointer",
        &[("data", Regular, "")],
        default_unpack(false),
    )
    .await;
    assert!(matches!(result, Err(BoxliteError::AlreadyExists(_))));
    assert_eq!(std::fs::read(dir.join("pointer")).unwrap(), b"bin/tool");
}

#[tokio::test]
async fn archive_hard_links_must_resolve_inside_the_tree() {
    use std::os::unix::fs::MetadataExt;
    let tmp = copy_policy_tempdir();
    let root = tmp.path();
    std::fs::create_dir(root.join("dest")).unwrap();
    std::fs::write(root.join("other"), b"existing").unwrap();
    let result = upload(
        root,
        "dest",
        &[("link", tar::EntryType::Link, "../other")],
        default_unpack(true),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::metadata(root.join("other")).unwrap().nlink(), 1);
}
