use super::*;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;

#[test]
fn mode_is_inherited_and_cannot_change_while_occupied() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let mode =
        |value: Option<&str>, active| select_mode(home, value.map(OsStr::new), || Ok(active));
    assert!(!mode(None, false).unwrap());
    assert!(mode(Some("unexpected"), false).is_err());
    assert!(mode(Some("shared"), true).is_err());
    assert!(mode(Some("shared"), false).unwrap());
    assert!(mode(None, true).unwrap());
    assert!(mode(Some("embedded"), true).is_err());
    let manager = home.join("gvproxy/manager.sock");
    let listener = UnixListener::bind(&manager).unwrap();
    assert!(mode(Some("embedded"), false).is_err());
    drop(listener);
    assert!(mode(Some("embedded"), false).is_err());
    fs::remove_file(manager).unwrap();
    assert!(!mode(Some("embedded"), false).unwrap());
    symlink(home, home.join("gvproxy")).unwrap();
    assert!(mode(None, false).is_err());
}

#[test]
fn reboot_cleanup_only_touches_prior_private_socket_names() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    select_mode(home, Some(OsStr::new("shared")), || Ok(false)).unwrap();
    let root = home.join("gvproxy");
    let dir = root.join("A");
    let data = dir.join("data");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)
        .unwrap();
    let socket = data.join("net.sock");
    drop(UnixListener::bind(&socket).unwrap());
    let manager = root.join("manager.sock");
    drop(UnixListener::bind(&manager).unwrap());
    fs::write(dir.join("control.sock"), b"keep").unwrap();
    symlink(home, root.join("B")).unwrap();
    drop(UnixListener::bind(home.join("control.sock")).unwrap());
    reclaim_before(&root, 0).unwrap();
    assert!(socket.exists() && manager.exists());
    reclaim_before(&root, i64::MAX).unwrap();
    assert!(!socket.exists() && !manager.exists());
    assert_eq!(fs::read(dir.join("control.sock")).unwrap(), b"keep");
    assert!(home.join("control.sock").exists());
}

#[tokio::test]
async fn refused_manager_preserves_ambiguous_socket() {
    let tmp = tempfile::tempdir().unwrap();
    select_mode(tmp.path(), Some(OsStr::new("shared")), || Ok(false)).unwrap();
    let root = tmp.path().join("gvproxy");
    let path = root.join("manager.sock");
    drop(UnixListener::bind(&path).unwrap());
    let old = fs::symlink_metadata(&path).unwrap();
    assert!(manager::reserve(&root, "a").await.is_err());
    assert_eq!(fs::symlink_metadata(path).unwrap().ino(), old.ino());
}

#[tokio::test]
async fn mismatched_home_cannot_obtain_network_credentials() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let tmp = tempfile::tempdir().unwrap();
    select_mode(tmp.path(), Some(OsStr::new("shared")), || Ok(false)).unwrap();
    let root = tmp.path().join("gvproxy");
    let listener = tokio::net::UnixListener::bind(root.join("manager.sock")).unwrap();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut payload = String::new();
        reader.read_line(&mut payload).await.unwrap();
        let request: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(request["op"], "reserve");
        assert!(request.get("config").is_none());
        reader
            .get_mut()
            .write_all(b"{\"version\":1,\"device\":0,\"inode\":0,\"state\":\"pending\"}\n")
            .await
            .unwrap();
    });
    let result = manager::call(&root, "a", "reserve", None, None).await;
    assert!(
        matches!(result, Err(BoxliteError::Network(message)) if message.contains("home mismatch"))
    );
    peer.await.unwrap();
}
