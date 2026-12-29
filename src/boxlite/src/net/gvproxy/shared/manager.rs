//! Authenticate the shared Unix peer before sending lifecycle or service requests.

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use boxlite_shared::errors::BoxliteResult;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Request;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

use super::super::services::{HttpSender, http_sender};
use super::{error, private_directory};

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

pub(in crate::net::gvproxy) struct Peer {
    pub pid: i32,
    home: fs::Metadata,
    socket: fs::Metadata,
}

impl Peer {
    // A live connection can outlast a socket name being replaced.
    pub fn verify_path(&self, root: &Path) -> BoxliteResult<()> {
        let current = fs::symlink_metadata(root.join("manager.sock"))?;
        if current.dev() != self.socket.dev() || current.ino() != self.socket.ino() {
            return Err(error("management socket owner changed"));
        }
        Ok(())
    }

    pub(super) async fn request(
        &self,
        sender: &mut HttpSender,
        id: &str,
        op: &str,
        handle: Option<&str>,
        config: Option<Value>,
    ) -> BoxliteResult<Reply> {
        let mut request = json!({"version":1, "op":op, "id":id});
        if let Some(handle) = handle {
            request["handle"] = json!(handle);
        }
        if let Some(config) = config {
            request["config"] = config;
        }
        let bytes = serde_json::to_vec(&request)?;
        if bytes.len() > 1 << 20 {
            return Err(error("request exceeds 1 MiB"));
        }
        let req = Request::post("/manage")
            .header("host", "gvproxy")
            .header("content-type", "application/json")
            .body(Full::new(bytes.into()))
            .map_err(|_| error("invalid management request"))?;
        sender
            .ready()
            .await
            .map_err(|_| error("management connection closed"))?;
        let response = sender
            .send_request(req)
            .await
            .map_err(|_| error("management request failed"))?;
        if response.status() != 200 {
            return Err(error("management request rejected"));
        }
        let data = Limited::new(response.into_body(), 4096)
            .collect()
            .await
            .map_err(|_| error("incomplete or oversized reply"))?
            .to_bytes();
        let mut reply: Reply = serde_json::from_slice(&data)?;
        if reply.version != 1 || reply.device != self.home.dev() || reply.inode != self.home.ino() {
            return Err(error("manager protocol or home mismatch"));
        }
        if !reply.error.is_empty() {
            return Err(error(&reply.error));
        }
        if !matches!(reply.state.as_str(), "busy" | "free")
            && (reply.handle.len() != 32
                || !reply.handle.bytes().all(|b| b.is_ascii_hexdigit())
                || handle.is_some_and(|expected| expected != reply.handle))
        {
            return Err(error("network handle changed"));
        }
        reply.pid = self.pid;
        Ok(reply)
    }
}

pub(super) async fn connect(
    root: &Path,
    expected: Option<i32>,
) -> BoxliteResult<(UnixStream, Peer)> {
    let home = private_directory(root)?;
    let path = root.join("manager.sock");
    let socket = fs::symlink_metadata(&path)?;
    if !socket.file_type().is_socket() || socket.uid() != home.uid() {
        return Err(error("invalid management socket"));
    }
    let stream = UnixStream::connect(&path).await?;
    let cred = stream.peer_cred()?;
    let pid = cred
        .pid()
        .filter(|p| *p > 0)
        .ok_or_else(|| error("missing peer pid"))?;
    if cred.uid() != home.uid() || expected.is_some_and(|owner| owner != pid) {
        return Err(error("management socket owner changed"));
    }
    let peer = Peer { pid, home, socket };
    peer.verify_path(root)?;
    Ok((stream, peer))
}

pub(super) async fn call(
    root: &Path,
    id: &str,
    op: &str,
    owner: Option<(&str, i32)>,
    config: Option<Value>,
) -> BoxliteResult<Reply> {
    timeout(Duration::from_secs(5), async {
        let (stream, peer) = connect(root, owner.map(|(_, pid)| pid)).await?;
        let mut sender = http_sender(stream).await?;
        peer.request(&mut sender, id, op, owner.map(|(handle, _)| handle), config)
            .await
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
