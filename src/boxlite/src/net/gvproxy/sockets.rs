//! Reclaim names left behind when the process hosting a network exited.

use std::fs;
use std::io::ErrorKind;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;

use boxlite_shared::{BoxliteError, BoxliteResult};

/// Only for an admitted start under the Box lifecycle lock. A previous shim
/// can exit without running destructors. Never connect a probe stream to the
/// data listener, since a guest gets exactly one connection.
pub(crate) async fn prepare_embedded(data: &Path) -> BoxliteResult<()> {
    for path in [data, &super::control_socket_path(data)] {
        #[cfg(target_os = "linux")]
        let pin = match fs::File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
            .open(path)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            result => result?,
        };
        #[cfg(target_os = "linux")]
        let original = pin.metadata()?;
        #[cfg(not(target_os = "linux"))]
        let original = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            result => result?,
        };
        // Linux may finish closing a listener shortly after waitpid returns.
        // Pin its name across the wait so a replacement is never reclaimed.
        for attempt in 0..=10 {
            if remove_stale(path, &original)? {
                break;
            }
            if attempt == 10 {
                return Err(BoxliteError::Network(format!(
                    "socket path in use: {}",
                    path.display()
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    Ok(())
}

pub(super) fn remove_stale(path: &Path, original: &fs::Metadata) -> BoxliteResult<bool> {
    let conflict = || BoxliteError::Network(format!("socket path in use: {}", path.display()));
    if !original.file_type().is_socket() || original.uid() != unsafe { libc::geteuid() } {
        return Err(conflict());
    }
    // A bound datagram peer accepts the probe without receiving a packet.
    // A bound stream rejects it with EPROTOTYPE. Only an unbound name can
    // be reclaimed, and only while the original inode is still there.
    match UnixDatagram::unbound()?.connect(path) {
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EPROTOTYPE) => return Ok(false),
        _ => return Err(conflict()),
    }
    let current = fs::symlink_metadata(path)?;
    if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
        return Err(conflict());
    }
    fs::remove_file(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[tokio::test]
    async fn embedded_restart_only_reclaims_unbound_sockets() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join("net.sock");
        let control = super::super::control_socket_path(&data);
        let listener = UnixListener::bind(&data).unwrap();
        assert!(prepare_embedded(&data).await.is_err());
        assert!(data.exists());
        drop(listener);
        let api = UnixListener::bind(&control).unwrap();
        assert!(prepare_embedded(&data).await.is_err());
        assert!(control.exists());
        drop(api);
        let peer = UnixDatagram::bind(&data).unwrap();
        assert!(prepare_embedded(&data).await.is_err());
        drop(peer);
        prepare_embedded(&data).await.unwrap();
        assert!(!data.exists() && !control.exists());
        fs::write(&control, b"other").unwrap();
        assert!(prepare_embedded(&data).await.is_err());
        assert_eq!(fs::read(&control).unwrap(), b"other");
    }

    #[tokio::test]
    async fn embedded_restart_waits_for_the_listener_to_finish_closing() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join("net.sock");
        let api = UnixListener::bind(super::super::control_socket_path(&data)).unwrap();
        let close = async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            drop(api);
        };
        let (result, ()) = tokio::join!(prepare_embedded(&data), close);
        result.unwrap();
    }
}
