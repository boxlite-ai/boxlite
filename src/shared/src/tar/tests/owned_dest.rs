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

#[tokio::test]
async fn failed_single_upload_never_publishes_the_first_entry() {
    let bytes = archive_of(&[("payload", Regular, "")])
        .next()
        .await
        .unwrap()
        .unwrap();
    for exists in [true, false] {
        for source in [
            archive_of(&[("a", Regular, ""), ("b", Regular, "")]),
            Box::pin(futures::stream::iter([Ok(bytes[..514].to_vec())])),
            Box::pin(futures::stream::iter([
                Ok(bytes.clone()),
                Err(io::Error::other("reset")),
            ])),
        ] {
            let tmp = TempDir::new().unwrap();
            let dest = tmp.path().join("out");
            if exists {
                std::fs::write(&dest, b"original").unwrap();
            }
            let result = unpack_stream_owned(
                source,
                dest.clone(),
                default_unpack(true),
                tmp.path().to_owned(),
                (Uid::current().as_raw(), Gid::current().as_raw()),
                |_| Ok(()),
            )
            .await;
            assert!(result.is_err());
            if exists {
                assert_eq!(std::fs::read(&dest).unwrap(), b"original");
            }
            assert_eq!(
                std::fs::read_dir(tmp.path()).unwrap().count(),
                usize::from(exists)
            );
        }
    }
}

#[tokio::test]
async fn truncated_directory_upload_preserves_complete_files_only() {
    let tmp = TempDir::new().unwrap();
    let bytes = archive_of(&[("one", Regular, ""), ("two", Regular, "")])
        .next()
        .await
        .unwrap()
        .unwrap();
    let stream = Box::pin(futures::stream::iter([Ok(bytes[..1537].to_vec())]));
    let result = unpack_stream_owned(
        stream,
        tmp.path().to_owned(),
        default_unpack(true),
        tmp.path().to_owned(),
        (Uid::current().as_raw(), Gid::current().as_raw()),
        |_| Ok(()),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(tmp.path().join("one")).unwrap(), b"one");
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn malformed_header_never_echoes_payload() {
    let tmp = TempDir::new().unwrap();
    let stream = Box::pin(futures::stream::iter([Ok(b"private-marker".repeat(64))]));
    let err = unpack_stream_owned(
        stream,
        tmp.path().join("out"),
        default_unpack(true),
        tmp.path().to_owned(),
        (Uid::current().as_raw(), Gid::current().as_raw()),
        |_| Ok(()),
    )
    .await
    .unwrap_err();
    assert!(!err.to_string().contains("private-marker"));
    assert!(matches!(err, BoxliteError::InvalidArgument(_)));
}

#[tokio::test]
async fn fifo_is_refused_before_streaming_with_or_without_writer() {
    use nix::sys::stat::Mode;
    let tmp = TempDir::new().unwrap();
    let fifo = tmp.path().join("pipe");
    nix::unistd::mkfifo(&fifo, Mode::S_IRWXU).unwrap();
    for writer in [false, true] {
        let _open = writer.then(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo)
                .unwrap()
        });
        assert!(matches!(
            pack_stream(fifo.clone(), default_pack()).await,
            Err(BoxliteError::InvalidArgument(_))
        ));
    }
}

#[test]
fn failed_pack_does_not_emit_a_success_trailer() {
    let tmp = TempDir::new().unwrap();
    let mut output = Vec::new();
    assert!(pack_blocking(&tmp.path().join("missing"), &mut output, &default_pack()).is_err());
    assert!(output.is_empty());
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
