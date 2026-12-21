use std::{
    fs, io,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const NAME: &str = "boxlite-telemetry-upload";

fn trusted(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    // SAFETY: geteuid takes no arguments.
    let user = unsafe { libc::geteuid() };
    dir.is_absolute()
        && !meta.is_symlink()
        && (meta.uid() == 0 || meta.uid() == user)
        && meta.mode() & 0o022 == 0
}

fn client_image() -> Option<PathBuf> {
    let image = crate::util::LibraryLoadPath::get(None)?;
    if image.is_absolute() {
        return Some(image);
    }
    // dladdr can return a relative argv[0] for a statically linked client.
    // Only the OS-reported executable can supply a directory in that case.
    let exe = std::env::current_exe().ok()?;
    (image.canonicalize().ok()? == exe).then_some(exe)
}

fn executable() -> Option<PathBuf> {
    // A separately packaged helper avoids unpacking a full VM runtime
    // just to upload usage from a remote client.
    if let Some(lib) = client_image()
        && let Some(dir) = lib.parent()
        && trusted(dir)
    {
        for dir in [dir.to_owned(), dir.join("runtime")] {
            let path = dir.join(NAME);
            if trusted(&dir) && trusted(&path) && path.is_file() {
                return Some(path);
            }
        }
    }
    #[cfg(feature = "embedded-runtime")]
    if let Some(runtime) = crate::runtime::embedded::EmbeddedRuntime::get() {
        let dir = runtime.dir();
        let path = dir.join(NAME);
        if trusted(dir) && trusted(&path) && path.is_file() {
            return Some(path);
        }
    }
    None
}

pub(super) fn start(
    home: &Path,
    listener: Option<std::os::unix::net::UnixListener>,
) -> io::Result<()> {
    let program = executable().ok_or_else(|| io::Error::other("no trusted telemetry uploader"))?;
    let mut command = Command::new(program);
    command.arg(home);
    if listener.is_some() {
        command.arg("--collect");
    }
    command
        .stdin(if let Some(listener) = listener {
            Stdio::from(std::os::fd::OwnedFd::from(listener))
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .process_group(0);
    for key in [
        "HOME",
        "XDG_STATE_HOME",
        "BOXLITE_TELEMETRY_URL",
        "BOXLITE_TELEMETRY",
        "DO_NOT_TRACK",
        "BOXLITE_TELEMETRY_INTERVAL",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "https_proxy",
        "http_proxy",
        "no_proxy",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command.spawn()?;
    std::thread::Builder::new()
        .name("boxlite-upload-reaper".into())
        .spawn(move || {
            if child.wait().is_err() {
                tracing::debug!("uploader wait failed");
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_relative_and_symlinked_helpers() {
        assert!(!trusted(Path::new(".")));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(NAME);
        std::os::unix::fs::symlink("/bin/true", &file).unwrap();
        assert!(!trusted(&file));
    }
}
