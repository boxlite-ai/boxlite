//! One bounded request per connection to the manager for this home.

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use boxlite_shared::errors::BoxliteResult;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

use super::{error, private_directory};
use crate::util::NoSigpipeUnixStream;

#[derive(Deserialize)]
pub(super) struct Reply {
    version: u32,
    device: u64,
    inode: u64,
    pub state: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    error: String,
    #[serde(skip)]
    pub pid: i32,
}

pub(super) async fn call(
    root: &Path,
    id: &str,
    op: &str,
    owner: Option<(&str, i32)>,
    config: Option<Value>,
) -> BoxliteResult<Reply> {
    timeout(Duration::from_secs(5), async {
        let home = private_directory(root)?;
        let path = root.join("manager.sock");
        let socket = fs::symlink_metadata(&path)?;
        if !socket.file_type().is_socket() || socket.uid() != home.uid() {
            return Err(error("invalid management socket"));
        }
        let stream = UnixStream::connect(&path).await?;
        let peer = stream.peer_cred()?;
        let pid = peer
            .pid()
            .filter(|p| *p > 0)
            .ok_or_else(|| error("missing peer pid"))?;
        let current = fs::symlink_metadata(path)?;
        if peer.uid() != home.uid()
            || owner.is_some_and(|(_, expected)| expected != pid)
            || current.dev() != socket.dev()
            || current.ino() != socket.ino()
        {
            return Err(error("management socket owner changed"));
        }
        let mut stream = NoSigpipeUnixStream::new(stream)?;
        let mut request = json!({"version":1, "op":op, "id":id});
        if let Some((handle, _)) = owner {
            request["handle"] = json!(handle);
        }
        if let Some(config) = config {
            request["config"] = config;
        }
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        if bytes.len() > 1 << 20 {
            return Err(error("request exceeds 1 MiB"));
        }
        stream.write_all(&bytes).await?;
        let mut data = Vec::new();
        stream.take(4097).read_to_end(&mut data).await?;
        if data.len() > 4096 || !data.ends_with(b"\n") {
            return Err(error("incomplete or oversized reply"));
        }
        let mut reply: Reply = serde_json::from_slice(&data)?;
        if reply.version != 1 || reply.device != home.dev() || reply.inode != home.ino() {
            return Err(error("manager protocol or home mismatch"));
        }
        if !reply.error.is_empty() {
            return Err(error(&reply.error));
        }
        if !matches!(reply.state.as_str(), "busy" | "free")
            && (reply.handle.len() != 32
                || !reply.handle.bytes().all(|b| b.is_ascii_hexdigit())
                || owner.is_some_and(|(expected, _)| expected != reply.handle))
        {
            return Err(error("network handle changed"));
        }
        reply.pid = pid;
        Ok(reply)
    })
    .await
    .map_err(|_| error("management request timed out"))?
}

pub(super) async fn reserve(root: &Path, id: &str) -> BoxliteResult<Reply> {
    private_directory(root)?;
    let path = root.join("manager.sock");
    timeout(Duration::from_secs(5), async {
        let mut launched = false;
        let mut last_error = None;
        loop {
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !launched {
                        launch(root)?;
                        launched = true;
                    }
                }
                Err(e) => return Err(e.into()),
                Ok(_) => match call(root, id, "reserve", None, None).await {
                    Ok(reply) if reply.state == "pending" => return Ok(reply),
                    Ok(reply) if reply.state == "busy" => {
                        // The prior network may still be joining workers.
                        last_error = Some(error("network is still in use"));
                    }
                    Ok(_) => return Err(error("invalid reservation reply")),
                    Err(e) => {
                        // The last guest may have disconnected between lookup and
                        // connect. Only the retiring manager can unlink its name.
                        last_error = Some(e);
                    }
                },
            }
            if let Some(e) = last_error.take() {
                sleep(Duration::from_millis(40)).await;
                if path.try_exists()? {
                    match call(root, id, "query", None, None).await {
                        Ok(reply) if matches!(reply.state.as_str(), "free" | "closing") => {}
                        _ => return Err(e),
                    }
                }
            } else {
                sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .map_err(|_| error("timed out starting confined manager or waiting for network release"))?
}

fn launch(root: &Path) -> BoxliteResult<()> {
    let bwrap =
        crate::jailer::bwrap::get_bwrap_path().ok_or_else(|| error("bubblewrap is required"))?;
    let executable = crate::util::find_binary("boxlite-gvproxy")?.canonicalize()?;
    let mut command = Command::new(bwrap);
    command
        .args([
            "--unshare-user",
            "--unshare-ipc",
            "--unshare-pid",
            "--unshare-uts",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--ro-bind",
        ])
        .arg(executable)
        .args(["/boxlite-gvproxy", "--bind"])
        .arg(root)
        .arg("/network");
    for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/ssl/certs"] {
        command.args(["--ro-bind-try", path, path]);
    }
    command
        .args(["--chdir", "/", "--", "/boxlite-gvproxy", "/network"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: the child performs only an async-signal-safe system call before
    // exec. CLOEXEC keeps Rust's own exec error pipe functional.
    unsafe {
        command.pre_exec(|| {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // A detached Box may outlive the caller's Tokio runtime.
    std::thread::Builder::new()
        .name("gvproxy-wait".into())
        .spawn(move || match command.status() {
            Ok(status) if status.success() => {}
            Ok(status) => tracing::debug!(%status, "Confined gvproxy exited"),
            Err(e) => tracing::warn!(%e, "Could not launch confined gvproxy"),
        })?;
    Ok(())
}
