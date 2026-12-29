//! Linux host side of the gvproxy management socket. Only the startup guard
//! owns cancellation. Dropping an attached SDK client leaves the guest running.

mod manager;
#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, Metadata};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use tokio::time::{sleep, timeout};

use super::GvproxyConfig;
use crate::net::{ConnectionType, NetworkBackend, NetworkBackendEndpoint, constants::GUEST_MAC};
use crate::runtime::id::BoxID;
use crate::vmm::InstanceSpec;

fn error(message: &str) -> BoxliteError {
    BoxliteError::Network(format!("shared gvproxy: {message}"))
}

fn private_directory(path: &Path) -> BoxliteResult<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
        return Err(error(
            "expected a private directory owned by the current user",
        ));
    }
    Ok(meta)
}

/// Called with RuntimeLock held. The management directory itself records
/// shared mode across CLI invocations, including while no manager is running.
pub(crate) fn select_mode(
    home: &Path,
    requested: Option<&OsStr>,
    occupied: impl FnOnce() -> BoxliteResult<bool>,
) -> BoxliteResult<bool> {
    let root = home.join("gvproxy");
    let existing = match fs::symlink_metadata(&root) {
        Ok(_) => {
            private_directory(&root)?;
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let shared = match requested {
        None => existing,
        Some(mode) if mode == "shared" => true,
        Some(mode) if mode == "embedded" => false,
        _ => return Err(error("BOXLITE_GVPROXY_MODE must be embedded or shared")),
    };
    if shared != existing {
        if occupied()? {
            return Err(error("stop all Boxes before switching networking mode"));
        }
        if shared {
            DirBuilder::new().mode(0o700).create(&root)?;
        } else {
            // Only an empty directory can be removed. A pending, active or
            // retiring network still owns the manager name.
            fs::remove_dir(&root).map_err(|_| error("network directory is still in use"))?;
        }
    }
    Ok(shared)
}

/// The boot record can fall back to a random identifier on a restricted
/// host. Also require each stale name to predate the kernel's boot time.
pub(crate) fn after_reboot(home: &Path) -> BoxliteResult<()> {
    let Some(boot) = fs::read_to_string("/proc/stat").ok().and_then(|stat| {
        stat.lines()
            .find_map(|s| s.strip_prefix("btime ")?.parse::<i64>().ok())
    }) else {
        return Ok(());
    };
    reclaim_before(&home.join("gvproxy"), boot)
}

fn reclaim_before(root: &Path, boot: i64) -> BoxliteResult<()> {
    let reclaim = |path: PathBuf| {
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.ctime() < boot
            && let Err(e) = super::sockets::remove_stale(&path, &meta)
        {
            tracing::warn!(%e, "Preserving unverified network path");
        }
    };
    private_directory(root)?;
    reclaim(root.join("manager.sock"));
    for entry in fs::read_dir(root)? {
        let dir = entry?.path();
        if location(&dir).is_none() || private_directory(&dir).is_err() {
            continue;
        }
        let data = dir.join("data");
        if private_directory(&data).is_ok() {
            reclaim(data.join("net.sock"));
            let _ = fs::remove_dir(data);
        }
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

fn location(dir: &Path) -> Option<(&Path, &str)> {
    let root = dir.parent()?;
    let id = dir.file_name()?.to_str()?;
    (root.is_absolute() && root.ends_with("gvproxy") && BoxID::parse(id).is_some())
        .then_some((root, id))
}

/// The data path identifies the Box. All Boxes in the home use the same
/// control socket, so a socket path alone cannot route a service request.
pub(super) struct Network {
    root: PathBuf,
    pub id: String,
    owner: std::sync::OnceLock<Option<(String, i32)>>,
}

impl Network {
    pub fn from_data(data: &Path) -> Option<Self> {
        let (root, id) = location(data.parent()?.parent()?)?;
        data.ends_with("data/net.sock").then(|| Self {
            root: root.to_owned(),
            id: id.to_owned(),
            owner: Default::default(),
        })
    }

    pub fn pin(&self, handle: String, pid: i32) -> BoxliteResult<&str> {
        if pid <= 0 || handle.len() != 32 || !handle.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(error("invalid gvproxy identity"));
        }
        match self.owner.get_or_init(|| Some((handle.clone(), pid))) {
            Some((expected, owner)) if *expected == handle && *owner == pid => Ok(expected),
            _ => Err(error("gvproxy network changed")),
        }
    }

    fn active(&self, reply: manager::Reply) -> BoxliteResult<&str> {
        if reply.state != "active" {
            return Err(error("no active network for this Box"));
        }
        self.pin(reply.handle, reply.pid)
    }

    pub async fn connect(&self) -> BoxliteResult<(tokio::net::UnixStream, manager::Peer)> {
        private_directory(&self.root.join(&self.id))?;
        let expected = match self.owner.get() {
            Some(Some((_, pid))) => Some(*pid),
            Some(None) => return Err(error("gvproxy network changed")),
            None => None,
        };
        manager::connect(&self.root, expected).await
    }

    pub async fn verify(
        &self,
        peer: &manager::Peer,
        sender: &mut super::services::HttpSender,
    ) -> BoxliteResult<&str> {
        let reply = peer.request(sender, &self.id, "query", None, None).await?;
        peer.verify_path(&self.root)?;
        self.active(reply)
    }

    pub async fn query(&self) -> BoxliteResult<&str> {
        let (stream, peer) = self.connect().await?;
        let mut sender = super::services::http_sender(stream).await?;
        self.verify(&peer, &mut sender).await
    }

    pub async fn attach(&self) -> BoxliteResult<()> {
        let result = timeout(Duration::from_secs(5), self.query())
            .await
            .unwrap_or_else(|_| Err(error("network lookup timed out")));
        if result.is_err() {
            // A failed attach must not adopt a future run on first use.
            let _ = self.owner.set(None);
        }
        result.map(|_| ())
    }

    pub async fn release(&self) {
        if let Some(Some((handle, pid))) = self.owner.get() {
            release(&self.root, &self.id, handle, *pid).await;
        }
    }
}

async fn release(root: &Path, id: &str, handle: &str, pid: i32) {
    // EOF often wins the race and the last manager may already be gone.
    let result = timeout(
        Duration::from_millis(250),
        manager::call(root, id, "release", Some((handle, pid)), None),
    )
    .await;
    if !matches!(result, Ok(Ok(_))) {
        tracing::debug!(%id, "Shared network release was not acknowledged");
    }
}

pub(crate) struct Reservation {
    root: PathBuf,
    id: String,
    handle: String,
    pid: i32,
    armed: bool,
}

impl Reservation {
    async fn query(&self) -> BoxliteResult<String> {
        let reply = manager::call(
            &self.root,
            &self.id,
            "query",
            Some((&self.handle, self.pid)),
            None,
        )
        .await?;
        Ok(reply.state)
    }

    pub(crate) async fn wait_for_guest(mut self) -> BoxliteResult<()> {
        timeout(Duration::from_secs(60), async {
            loop {
                match self.query().await?.as_str() {
                    "active" => {
                        self.armed = false;
                        return Ok(());
                    }
                    "ready" => sleep(Duration::from_millis(20)).await,
                    _ => return Err(error("network closed before guest activation")),
                }
            }
        })
        .await
        .map_err(|_| error("timed out waiting for guest activation"))?
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.armed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let root = self.root.clone();
            let id = self.id.clone();
            let handle = self.handle.clone();
            let pid = self.pid;
            runtime.spawn(async move { release(&root, &id, &handle, pid).await });
        }
    }
}

pub(crate) async fn provision(
    spec: &mut InstanceSpec,
    backend: &dyn NetworkBackend,
) -> BoxliteResult<Reservation> {
    let link = super::link::launch(spec).await?;
    let params = spec
        .network_backend_spec
        .take()
        .ok_or_else(|| error("missing network config"))?;
    let endpoint = NetworkBackendEndpoint::UnixSocket {
        path: params.socket_path.clone(),
        connection_type: ConnectionType::UnixStream,
        mac_address: GUEST_MAC,
    };
    if spec.network_backend_endpoint.is_some()
        || !super::is_shared_endpoint(&endpoint, &spec.home_dir, &spec.box_id)
    {
        return Err(error("unexpected guest endpoint"));
    }
    spec.network_backend_endpoint = Some(endpoint);
    spec.validate_shim_network(true)?;
    let root = spec.home_dir.join("gvproxy");
    let id = &spec.box_id;
    let mut config = GvproxyConfig::from_spec(&params);
    if config.capture_file.is_some() {
        return Err(error("packet capture requires embedded mode"));
    }
    // Only the manager chooses bind paths inside its mount namespace.
    config.socket_path.clear();
    config.control_socket_path.clear();
    let wire = config.wire(link.as_deref())?;
    crate::util::find_binary("boxlite-shim-shared")?;
    let slot = manager::reserve(&root, id).await?;
    let guard = Reservation {
        root: root.clone(),
        id: id.clone(),
        handle: slot.handle,
        pid: slot.pid,
        armed: true,
    };
    backend.pin_shared_network(guard.handle.clone(), guard.pid)?;
    let result = manager::call(
        &root,
        id,
        "provision",
        Some((&guard.handle, guard.pid)),
        Some(wire),
    )
    .await;
    let state = match result {
        Ok(reply) => reply.state,
        // Never replay credentials after losing the provisioning response.
        Err(original) => match guard.query().await {
            Ok(state) if state == "ready" => state,
            _ => return Err(original),
        },
    };
    if state != "ready" {
        return Err(error("network did not become ready"));
    }
    Ok(guard)
}
