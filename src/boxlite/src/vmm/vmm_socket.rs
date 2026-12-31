//! The host's control channel to a running shim.
//!
//! The shim serves one Unix socket, `vmm.sock` in the box's socket
//! directory, for runtime operations on the VMM it hosts. The socket is
//! host-only (mode 0600, never bridged into guest vsock) and at a fixed path,
//! so a runtime that restarts can still reach a running box with a matching
//! shim. Each connection carries one HTTP/1.1 JSON request and response.
//! Directory registration attaches one open directory via `SCM_RIGHTS`.

#![cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code, unused_imports)
)]

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;

use boxlite_shared::errors::BoxliteError;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::header::{CONNECTION, CONTENT_TYPE, HOST};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use tokio::time::timeout;

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
use {
    http_body_util::LengthLimitError,
    hyper::{
        Method, Response,
        body::Incoming,
        header::{ALLOW, HeaderValue},
    },
    hyper_util::rt::TokioTimer,
    std::{
        cell::{Cell, RefCell},
        convert::Infallible,
        os::fd::AsRawFd,
        os::unix::net::{UnixListener, UnixStream},
    },
    tokio::{
        runtime::Runtime,
        sync::Notify,
        time::{Instant, sleep, timeout_at},
    },
};

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
use super::controller::mount_control::{ControlMount, MountRequestId};
#[cfg(target_os = "macos")]
use crate::util::suppress_sigpipe;
mod transport;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const MEMORY_PATH: &str = "/v1/memory";
const CPU_PATH: &str = "/v1/vcpus";
const RESIZE_PATH: &str = "/v1/resize-disk";
const CHECKPOINT_PATH: &str = "/v1/vm-control";
const MAX_CHECKPOINT_BODY: usize = 64 * 1024;
const MAX_BODY: usize = 4096;
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
const MOUNT_PATH: &str = "/v1/mount-control";
#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
pub(super) const MAX_MOUNT_BODY: usize = 64 * 1024;
const HTTP_BUFFER: usize = 8192;
pub(super) const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const READ_TIMEOUT: Duration = Duration::from_secs(2);
// Allow the request read, ten-second device reply wait, and reply write.
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const SERVER_TIMEOUT: Duration = Duration::from_secs(14);
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const CHECKPOINT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const ACCEPT_RETRY_INITIAL: Duration = Duration::from_millis(5);
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const ACCEPT_RETRY_MAX: Duration = Duration::from_millis(50);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CpuRequest {
    target: Option<u32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeDiskRequest {
    block_id: String,
    bytes: u64,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryRequest {
    target_mib: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MemoryObservation {
    pub requested_mib: u32,
    pub plugged_mib: u32,
    pub mapped_mib: u32,
    pub retained_empty_mib: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "VmCommandWire", into = "VmCommandWire")]
pub(crate) enum VmCommand {
    Pause,
    Save,
    Resume,
    Stop,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VmCommandOp {
    Pause,
    Save,
    Resume,
    Stop,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmCommandWire {
    op: VmCommandOp,
}

impl From<VmCommandWire> for VmCommand {
    fn from(wire: VmCommandWire) -> Self {
        match wire.op {
            VmCommandOp::Pause => Self::Pause,
            VmCommandOp::Save => Self::Save,
            VmCommandOp::Resume => Self::Resume,
            VmCommandOp::Stop => Self::Stop,
        }
    }
}

impl From<VmCommand> for VmCommandWire {
    fn from(command: VmCommand) -> Self {
        let op = match command {
            VmCommand::Pause => VmCommandOp::Pause,
            VmCommand::Save => VmCommandOp::Save,
            VmCommand::Resume => VmCommandOp::Resume,
            VmCommand::Stop => VmCommandOp::Stop,
        };
        Self { op }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "VmReplyWire", into = "VmReplyWire")]
pub(crate) enum VmReply {
    Paused,
    Saved,
    Resumed,
    StopRequested,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VmReplyStatus {
    Paused,
    Saved,
    Resumed,
    StopRequested,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmReplyWire {
    status: VmReplyStatus,
}

impl From<VmReplyWire> for VmReply {
    fn from(wire: VmReplyWire) -> Self {
        match wire.status {
            VmReplyStatus::Paused => Self::Paused,
            VmReplyStatus::Saved => Self::Saved,
            VmReplyStatus::Resumed => Self::Resumed,
            VmReplyStatus::StopRequested => Self::StopRequested,
        }
    }
}

impl From<VmReply> for VmReplyWire {
    fn from(reply: VmReply) -> Self {
        let status = match reply {
            VmReply::Paused => VmReplyStatus::Paused,
            VmReply::Saved => VmReplyStatus::Saved,
            VmReply::Resumed => VmReplyStatus::Resumed,
            VmReply::StopRequested => VmReplyStatus::StopRequested,
        };
        Self { status }
    }
}

/// The operations a shim may serve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum ControlOp {
    Vcpus {
        target: Option<u32>,
    },
    /// Grows the disk with the configured `block_id` to `bytes`.
    ResizeDisk {
        block_id: String,
        bytes: u64,
    },
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Memory {
        target_mib: Option<u32>,
    },
    Vm {
        command: VmCommand,
    },
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    RegisterMount {
        source: String,
        target: String,
        read_only: bool,
        request_id: MountRequestId,
    },
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    ListMounts,
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    FindRegisteredMount {
        request_id: MountRequestId,
    },
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    RemoveMount {
        export: String,
    },
}

impl ControlOp {
    pub(super) fn supported_by(&self, caps: &super::EngineCapabilities) -> bool {
        match self {
            Self::Vm {
                command: VmCommand::Save,
            } => caps.checkpoint_export,
            Self::Vm { .. } => true,
            Self::Vcpus { .. } => caps.dynamic_vcpus,
            Self::ResizeDisk { .. } => caps.disk_resize,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            Self::Memory { .. } => caps.dynamic_memory,
            #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
            Self::RegisterMount { .. }
            | Self::ListMounts
            | Self::FindRegisteredMount { .. }
            | Self::RemoveMount { .. } => caps.hot_mounts,
        }
    }
}

/// The shim's answer.
pub(crate) type ControlResponse = Result<ControlReply, ControlError>;

/// What a successful operation reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlReply {
    /// The disk's size in bytes after the operation.
    DiskSize(u64),
    MemoryTargetPublished,
    Memory(MemoryObservation),
    Vcpus(super::VcpuStatus),
    VcpusUpdated,
    Vm(VmReply),
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    MountRegistered(ControlMount),
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    Mounts(Vec<ControlMount>),
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    RegisteredMount(Option<ControlMount>),
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    MountUpdated,
}

/// Why an operation failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlError {
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("invalid request: {0}")]
    InvalidInput(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("timed out: {0}")]
    TimedOut(String),
    #[error("{0}")]
    PauseCancelled(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    ShimShutdown(String),
    #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
    #[error("mount control errno {0}")]
    Mount(i32),
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
pub(super) mod dispatch;

#[cfg(test)]
pub(crate) fn serve(
    path: &Path,
    mut handle: impl FnMut(ControlOp, Option<File>) -> ControlResponse + Send + 'static,
) -> io::Result<()> {
    serve_until(path, std::future::pending::<()>(), move |op, file, _| {
        handle(op, file)
    })
}

#[cfg(test)]
pub(super) fn peer_closed(stream: &UnixStream) -> bool {
    transport::peer_closed_fd(stream.as_raw_fd())
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn serve_until(
    path: &Path,
    mut closed: impl Future + Unpin + Send + 'static,
    handle: impl FnMut(ControlOp, Option<File>, &dyn Fn() -> bool) -> ControlResponse + Send + 'static,
) -> io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    // Configure the listener before accept.
    #[cfg(target_os = "macos")]
    suppress_sigpipe(&listener)?;
    restrict_to_owner(path)?;
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let listener = {
        let _guard = runtime.enter();
        tokio::net::UnixListener::from_std(listener)?
    };
    // SAFETY: `geteuid` has no preconditions.
    let owner = unsafe { libc::geteuid() };
    std::thread::Builder::new()
        .name("vmm-control".into())
        .spawn(move || {
            let incoming = std::iter::from_fn(|| {
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = &mut closed => None,
                        result = listener.accept() => {
                            Some(result.and_then(|(stream, _)| stream.into_std()))
                        }
                    }
                })
            });
            serve_connections(&runtime, incoming, owner, handle, std::thread::sleep);
        })?;
    Ok(())
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn serve_connections(
    runtime: &Runtime,
    incoming: impl Iterator<Item = io::Result<UnixStream>>,
    owner: libc::uid_t,
    mut handle: impl FnMut(ControlOp, Option<File>, &dyn Fn() -> bool) -> ControlResponse,
    mut sleep: impl FnMut(Duration),
) {
    use io::ErrorKind::{ConnectionAborted, Interrupted};

    let mut retry_delay = ACCEPT_RETRY_INITIAL;
    for connection in incoming {
        let stream = match connection {
            Ok(stream) => {
                retry_delay = ACCEPT_RETRY_INITIAL;
                stream
            }
            Err(error) if matches!(error.kind(), Interrupted | ConnectionAborted) => continue,
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EBADF | libc::ENOTSOCK | libc::EINVAL)
                ) =>
            {
                tracing::error!(%error, "VMM control listener stopped");
                break;
            }
            Err(error) => {
                if retry_delay == ACCEPT_RETRY_INITIAL {
                    tracing::warn!(%error, "VMM control accept failed, retrying");
                }
                sleep(retry_delay);
                retry_delay = (retry_delay * 2).min(ACCEPT_RETRY_MAX);
                continue;
            }
        };
        if let Err(error) = answer_with_shutdown(runtime, stream, owner, &mut handle, || {
            std::process::exit(1)
        }) {
            tracing::debug!(%error, "control connection ended");
        }
    }
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn answer_with_shutdown(
    runtime: &Runtime,
    stream: UnixStream,
    owner: libc::uid_t,
    handle: &mut impl FnMut(ControlOp, Option<File>, &dyn Fn() -> bool) -> ControlResponse,
    shutdown: impl FnOnce(),
) -> io::Result<()> {
    let same_user = transport::same_user(&stream, owner);
    transport::prepare_stream(&stream)?;
    let terminate = Cell::new(false);
    let result = runtime.block_on(async {
        let fd = stream.as_raw_fd();
        let stream = tokio::net::UnixStream::from_std(stream)?;
        let (stream, received) = transport::AncillaryIo::new(stream, None);
        // `connection` owns `stream` for the entire synchronous dispatch call.
        let is_peer_closed = || transport::peer_closed_fd(fd);

        // One request per connection. The listener owns the mutable handler
        // and lends it to Hyper only for synchronous dispatch.
        let handle = RefCell::new(handle);
        let checkpoint_finished = Notify::new();
        let read_deadline = Instant::now() + READ_TIMEOUT;
        let connection = hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .half_close(true)
            .max_buf_size(HTTP_BUFFER)
            .timer(TokioTimer::new())
            .header_read_timeout(READ_TIMEOUT)
            .serve_connection(
                TokioIo::new(stream),
                hyper::service::service_fn(|request| async {
                    let reply = handle_http(request, read_deadline, |op| {
                        let file = received.take();
                        check_request(&op, file.is_some(), same_user.as_ref().copied())?;
                        let checkpoint = matches!(op, ControlOp::Vm { .. });
                        if checkpoint && is_peer_closed() {
                            tracing::debug!(
                                ?op,
                                "dropping stale VM control request for disconnected peer"
                            );
                            checkpoint_finished.notify_one();
                            return Err(ControlError::TimedOut(
                                "control client disconnected".into(),
                            ));
                        }
                        let response = handle.borrow_mut()(op, file, &is_peer_closed);
                        if checkpoint {
                            checkpoint_finished.notify_one();
                        }
                        if let Err(ControlError::ShimShutdown(message)) = response {
                            terminate.set(true);
                            return Err(ControlError::Failed(message));
                        }
                        response
                    })
                    .await;
                    Ok::<_, Infallible>(reply)
                }),
            );
        tokio::pin!(connection);
        tokio::select! {
            biased;
            result = &mut connection => result.map_err(io::Error::other),
            // A backend operation can outlast the native connection deadline.
            // Bound the reply write separately from VM execution.
            _ = checkpoint_finished.notified() => {
                tokio::time::timeout(CHECKPOINT_WRITE_TIMEOUT, connection)
                    .await
                    .map_err(|_| server_timeout())?
                    .map_err(io::Error::other)
            }
            _ = sleep(SERVER_TIMEOUT) => Err(server_timeout()),
        }
    });
    if terminate.get() {
        shutdown();
    }
    result
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn server_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "control connection timed out")
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn check_request(
    op: &ControlOp,
    has_fd: bool,
    same_user: Result<bool, &io::Error>,
) -> Result<(), ControlError> {
    match op {
        ControlOp::ResizeDisk { .. } if has_fd => {
            #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
            let error = ControlError::Mount(libc::EINVAL);
            #[cfg(not(all(feature = "native", target_os = "linux", target_arch = "x86_64")))]
            let error =
                ControlError::InvalidInput("unexpected file descriptor in resize request".into());
            Err(error)
        }
        ControlOp::ResizeDisk { .. } => {
            let _ = same_user;
            Ok(())
        }
        #[cfg(all(not(feature = "native"), target_os = "linux", target_arch = "x86_64"))]
        ControlOp::Memory { .. } if has_fd => Err(ControlError::InvalidInput(
            "unexpected file descriptor in memory request".into(),
        )),
        #[cfg(all(not(feature = "native"), target_os = "linux", target_arch = "x86_64"))]
        ControlOp::Memory { .. } => {
            let _ = same_user;
            Ok(())
        }
        ControlOp::Vm { .. } | ControlOp::Vcpus { .. } => {
            if has_fd {
                return Err(ControlError::InvalidInput(
                    "unexpected file descriptor in VM control request".into(),
                ));
            }
            let same_user = same_user.map_err(|error| {
                ControlError::Failed(format!(
                    "failed to verify control peer credentials: {error}"
                ))
            })?;
            if !same_user {
                return Err(ControlError::Failed(
                    "control request rejected: peer uid does not match shim owner".into(),
                ));
            }
            Ok(())
        }
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        _ => {
            if has_fd != matches!(op, ControlOp::RegisterMount { .. }) {
                return Err(ControlError::Mount(libc::EINVAL));
            }
            if !same_user
                .map_err(|error| ControlError::Mount(error.raw_os_error().unwrap_or(libc::EIO)))?
            {
                return Err(ControlError::Mount(libc::EPERM));
            }
            Ok(())
        }
    }
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
async fn handle_http(
    request: Request<Incoming>,
    read_deadline: Instant,
    handle: impl FnOnce(ControlOp) -> ControlResponse,
) -> Response<Full<Bytes>> {
    type ParseControlOp = fn(&[u8]) -> Result<ControlOp, ControlError>;
    let (parse, max_body): (ParseControlOp, _) = match request.uri().path() {
        CPU_PATH => (
            |body| {
                serde_json::from_slice::<CpuRequest>(body)
                    .map(|request| ControlOp::Vcpus {
                        target: request.target,
                    })
                    .map_err(|err| ControlError::InvalidInput(err.to_string()))
            },
            MAX_BODY,
        ),
        RESIZE_PATH => (parse_resize, MAX_BODY),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        MEMORY_PATH => (parse_memory, MAX_BODY),
        CHECKPOINT_PATH => (parse_checkpoint, MAX_CHECKPOINT_BODY),
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        MOUNT_PATH => (parse_mount, MAX_MOUNT_BODY),
        _ => return invalid_request(StatusCode::NOT_FOUND, "unknown control path"),
    };
    if request.method() != Method::POST {
        let mut response = invalid_request(StatusCode::METHOD_NOT_ALLOWED, "control requires POST");
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("POST"));
        return response;
    }

    let body = Limited::new(request.into_body(), max_body);
    let body = match timeout_at(read_deadline, body.collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(error)) if error.is::<LengthLimitError>() => {
            return invalid_request(StatusCode::PAYLOAD_TOO_LARGE, "control request too large");
        }
        Ok(Err(_)) => {
            return invalid_request(StatusCode::BAD_REQUEST, "incomplete control request");
        }
        Err(_) => return invalid_request(StatusCode::REQUEST_TIMEOUT, "control request timed out"),
    };
    let reply = parse(&body).and_then(handle);
    json_reply(reply_status(&reply), &reply, max_body)
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn parse_resize(body: &[u8]) -> Result<ControlOp, ControlError> {
    let request: ResizeDiskRequest = serde_json::from_slice(body)
        .map_err(|error| ControlError::InvalidInput(error.to_string()))?;
    Ok(ControlOp::ResizeDisk {
        block_id: request.block_id,
        bytes: request.bytes,
    })
}

#[cfg(all(
    any(test, feature = "krun", feature = "native"),
    target_os = "linux",
    target_arch = "x86_64"
))]
fn parse_memory(body: &[u8]) -> Result<ControlOp, ControlError> {
    serde_json::from_slice::<MemoryRequest>(body)
        .map(|request| ControlOp::Memory {
            target_mib: request.target_mib,
        })
        .map_err(|error| ControlError::InvalidInput(error.to_string()))
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn parse_checkpoint(body: &[u8]) -> Result<ControlOp, ControlError> {
    serde_json::from_slice(body)
        .map(|command| ControlOp::Vm { command })
        .map_err(|error| ControlError::InvalidInput(error.to_string()))
}

#[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
fn parse_mount(body: &[u8]) -> Result<ControlOp, ControlError> {
    let op = serde_json::from_slice(body)
        .map_err(|error| ControlError::InvalidInput(error.to_string()))?;
    if matches!(
        op,
        ControlOp::ResizeDisk { .. }
            | ControlOp::Memory { .. }
            | ControlOp::Vm { .. }
            | ControlOp::Vcpus { .. }
    ) {
        return Err(ControlError::InvalidInput(
            "expected a mount operation".into(),
        ));
    }
    Ok(op)
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn invalid_request(status: StatusCode, message: impl Into<String>) -> Response<Full<Bytes>> {
    json_reply(
        status,
        &Err(ControlError::InvalidInput(message.into())),
        MAX_BODY,
    )
}

#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn json_reply(
    status: StatusCode,
    reply: &ControlResponse,
    max_body: usize,
) -> Response<Full<Bytes>> {
    let (status, body) = match serde_json::to_vec(reply) {
        Ok(body) if body.len() <= max_body => (status, Bytes::from(body)),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Bytes::from_static(br#"{"Err":{"failed":"control reply exceeds the size limit"}}"#),
        ),
    };
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// `fchmodat`, which the shim's seccomp profile allows, rather than `chmod`.
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn restrict_to_owner(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `path` is a valid NUL-terminated string for the call.
    if unsafe { libc::fchmodat(libc::AT_FDCWD, path.as_ptr(), 0o600, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn reply_status(reply: &ControlResponse) -> StatusCode {
    match reply {
        Ok(_) => StatusCode::OK,
        Err(ControlError::InvalidInput(_)) => StatusCode::BAD_REQUEST,
        Err(ControlError::Unsupported(_)) => StatusCode::NOT_IMPLEMENTED,
        Err(ControlError::InvalidState(_)) => StatusCode::CONFLICT,
        Err(ControlError::TimedOut(_)) | Err(ControlError::PauseCancelled(_)) => {
            StatusCode::GATEWAY_TIMEOUT
        }
        Err(ControlError::Failed(_)) | Err(ControlError::ShimShutdown(_)) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        Err(ControlError::Mount(errno)) => match *errno {
            libc::EINVAL | libc::ENOTDIR => StatusCode::BAD_REQUEST,
            libc::EPERM | libc::EACCES => StatusCode::FORBIDDEN,
            libc::ENOENT => StatusCode::NOT_FOUND,
            libc::EBUSY => StatusCode::CONFLICT,
            libc::ENOSPC => StatusCode::INSUFFICIENT_STORAGE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        },
    }
}

#[cfg(test)]
async fn request_resize(path: &Path, block_id: &str, bytes: u64) -> io::Result<ControlResponse> {
    let body = serde_json::to_vec(&ResizeDiskRequest {
        block_id: block_id.into(),
        bytes,
    })?;
    // The shim closes the socket once it has replied; a write that races that
    // close must fail instead of raising `SIGPIPE`.
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .and_then(crate::util::NoSigpipeUnixStream::new)?;
    exchange_http(TokioIo::new(stream), RESIZE_PATH, body, MAX_BODY).await
}

async fn exchange_http(
    stream: impl hyper::rt::Read + hyper::rt::Write + Unpin,
    route: &'static str,
    body: Vec<u8>,
    max_body: usize,
) -> io::Result<ControlResponse> {
    if body.len() > max_body {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control request too large",
        ));
    }
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(HTTP_BUFFER)
        .handshake(stream)
        .await
        .map_err(io::Error::other)?;
    let request = Request::post(route)
        .header(HOST, "vmm")
        .header(CONTENT_TYPE, "application/json")
        .header(CONNECTION, "close")
        .body(Full::new(Bytes::from(body)))
        .map_err(io::Error::other)?;
    let exchange = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(io::Error::other)?;
        let status = response.status();
        let body = Limited::new(response.into_body(), max_body)
            .collect()
            .await
            .map_err(io::Error::other)?;
        let reply: ControlResponse = serde_json::from_slice(&body.to_bytes())?;
        if status != reply_status(&reply) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected HTTP control status {status}"),
            ));
        }
        Ok(reply)
    };
    tokio::pin!(exchange);
    // Drive the connection within this exchange so canceling it closes the socket.
    // Drop the socket at completion because the peer may already have closed.
    tokio::select! {
        biased;
        reply = &mut exchange => reply,
        result = connection.without_shutdown() => {
            result.map_err(io::Error::other)?;
            exchange.await
        }
    }
}

/// A blocking exchange for checkpoint capture and the native mount client.
pub(crate) fn exchange(
    path: &Path,
    op: ControlOp,
    directory: Option<&File>,
    timeout: Duration,
) -> io::Result<ControlResponse> {
    exchange_checked(path, op, directory, timeout, None)
}

pub(super) fn exchange_for_run(
    identity: &super::VmIdentity,
    op: ControlOp,
    directory: Option<&File>,
    timeout: Duration,
) -> io::Result<ControlResponse> {
    let path = identity.layout.sockets().vmm_sock();
    exchange_checked(&path, op, directory, timeout, Some(identity))
}

fn encode_control_op(op: ControlOp) -> io::Result<(&'static str, Vec<u8>, usize)> {
    Ok(match op {
        ControlOp::Vcpus { target } => (
            CPU_PATH,
            serde_json::to_vec(&CpuRequest { target })?,
            MAX_BODY,
        ),
        ControlOp::ResizeDisk { block_id, bytes } => (
            RESIZE_PATH,
            serde_json::to_vec(&ResizeDiskRequest { block_id, bytes })?,
            MAX_BODY,
        ),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        ControlOp::Memory { target_mib } => (
            MEMORY_PATH,
            serde_json::to_vec(&MemoryRequest { target_mib })?,
            MAX_BODY,
        ),
        ControlOp::Vm { command } => (
            CHECKPOINT_PATH,
            serde_json::to_vec(&command)?,
            MAX_CHECKPOINT_BODY,
        ),
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        op => (MOUNT_PATH, serde_json::to_vec(&op)?, MAX_MOUNT_BODY),
    })
}

fn exchange_checked(
    path: &Path,
    op: ControlOp,
    directory: Option<&File>,
    timeout: Duration,
    identity: Option<&super::VmIdentity>,
) -> io::Result<ControlResponse> {
    let deadline = std::time::Instant::now() + timeout;
    let (route, body, max_body) = encode_control_op(op)?;
    exchange_blocking_http(path, route, body, max_body, directory, deadline, identity)
}

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const CONNECT_RETRY_INITIAL: Duration = Duration::from_millis(5);
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
const CONNECT_RETRY_MAX: Duration = Duration::from_millis(50);

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn exchange_retry_with<F>(timeout: Duration, mut attempt: F) -> io::Result<ControlResponse>
where
    F: FnMut(std::time::Instant) -> io::Result<ControlResponse>,
{
    let deadline = std::time::Instant::now() + timeout;
    let mut backoff = CONNECT_RETRY_INITIAL;
    loop {
        match attempt(deadline) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    return Err(error);
                };
                if remaining <= backoff {
                    if !remaining.is_zero() {
                        std::thread::sleep(remaining);
                    }
                    return Err(error);
                }
                std::thread::sleep(backoff);
                if std::time::Instant::now() >= deadline {
                    return Err(error);
                }
                backoff = (backoff * 2).min(CONNECT_RETRY_MAX);
            }
            other => return other,
        }
    }
}

/// Same as [`exchange`], retrying transient `NotFound`/`ConnectionRefused`
/// errors while a freshly spawned shim is still binding `vmm.sock`.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) fn exchange_retry(
    path: &Path,
    op: ControlOp,
    directory: Option<&File>,
    timeout: Duration,
) -> io::Result<ControlResponse> {
    let (route, body, max_body) = encode_control_op(op)?;
    exchange_retry_with(timeout, |deadline| {
        exchange_blocking_http(
            path,
            route,
            body.clone(),
            max_body,
            directory,
            deadline,
            None,
        )
    })
}

fn exchange_blocking_http(
    path: &Path,
    route: &'static str,
    body: Vec<u8>,
    max_body: usize,
    directory: Option<&File>,
    deadline: std::time::Instant,
    identity: Option<&super::VmIdentity>,
) -> io::Result<ControlResponse> {
    // Linux nonblocking connect fails immediately on a full listener backlog.
    #[cfg(target_os = "linux")]
    let stream = transport::connect(path, deadline)?;
    let directory = directory.map(File::try_clone).transpose()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            #[cfg(not(target_os = "linux"))]
            let stream = tokio::net::UnixStream::connect(path).await?.into_std()?;
            // A replacement shim may bind the same path after the first check.
            // Once connected, rebinding cannot redirect this stream.
            if let Some(identity) = identity {
                identity.verify().map_err(io::Error::other)?;
            }
            #[cfg(target_os = "macos")]
            suppress_sigpipe(&stream)?;
            transport::prepare_stream(&stream)?;
            let stream = tokio::net::UnixStream::from_std(stream)?;
            let (stream, received) = transport::AncillaryIo::new(stream, directory);
            let reply = exchange_http(TokioIo::new(stream), route, body, max_body).await?;
            if received.take().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "descriptor in control reply",
                ));
            }
            Ok(reply)
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "VMM control deadline"))?
    })
}

#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
fn map_control_error(error: ControlError) -> BoxliteError {
    match error {
        ControlError::Unsupported(message) => BoxliteError::Unsupported(message),
        ControlError::InvalidInput(message) => BoxliteError::InvalidArgument(message),
        ControlError::InvalidState(message) => BoxliteError::InvalidState(message),
        ControlError::TimedOut(message) => BoxliteError::Engine(format!("timed out: {message}")),
        ControlError::PauseCancelled(message) => BoxliteError::Engine(message),
        ControlError::Failed(message) | ControlError::ShimShutdown(message) => {
            BoxliteError::Engine(message)
        }
        #[cfg(all(feature = "native", target_os = "linux", target_arch = "x86_64"))]
        ControlError::Mount(errno) => BoxliteError::Engine(format!("mount control errno {errno}")),
    }
}

/// Sends a [`VmCommand`] over `vmm.sock`, retrying transient socket bind races.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) async fn vm_command(
    path: &Path,
    command: VmCommand,
    exchange_timeout: Duration,
) -> boxlite_shared::BoxliteResult<VmReply> {
    if exchange_timeout.is_zero() {
        return Err(BoxliteError::InvalidArgument(
            "invalid control timeout".into(),
        ));
    }
    let sock_path = path.to_path_buf();
    let response = tokio::task::spawn_blocking(move || {
        exchange_retry(
            &sock_path,
            ControlOp::Vm { command },
            None,
            exchange_timeout,
        )
    })
    .await
    .map_err(|error| BoxliteError::Engine(format!("vm_command task failed: {error}")))?
    .map_err(BoxliteError::from)?;
    match response.map_err(map_control_error)? {
        ControlReply::Vm(reply) => Ok(reply),
        _ => Err(BoxliteError::Engine(format!(
            "unexpected shim reply for {command:?}"
        ))),
    }
}

/// Pause the native VM via `vmm.sock`.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) async fn pause(
    path: &Path,
    exchange_timeout: Duration,
) -> boxlite_shared::BoxliteResult<()> {
    match vm_command(path, VmCommand::Pause, exchange_timeout).await? {
        VmReply::Paused => Ok(()),
        other => Err(BoxliteError::Engine(format!(
            "unexpected shim reply for pause: {other:?}"
        ))),
    }
}

/// Timeout budget for synchronous checkpoint capture scaled by guest RAM size.
///
/// Assumes a conservative ~8 MiB/s floor plus 20s overhead, with a 30s minimum,
/// so 512 MiB gets 84s and 8 GiB gets 1044s.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) fn snapshot_save_timeout(memory_mib: u32) -> Duration {
    Duration::from_secs(30.max(u64::from(memory_mib) / 8 + 20))
}

/// Capture the paused native VM checkpoint via `vmm.sock`.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) async fn save(
    path: &Path,
    exchange_timeout: Duration,
) -> boxlite_shared::BoxliteResult<()> {
    match vm_command(path, VmCommand::Save, exchange_timeout).await? {
        VmReply::Saved => Ok(()),
        other => Err(BoxliteError::Engine(format!(
            "unexpected shim reply for save: {other:?}"
        ))),
    }
}

/// Resume the paused native VM via `vmm.sock`.
#[cfg(any(
    test,
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
#[allow(dead_code)]
pub(crate) async fn resume(
    path: &Path,
    exchange_timeout: Duration,
) -> boxlite_shared::BoxliteResult<()> {
    match vm_command(path, VmCommand::Resume, exchange_timeout).await? {
        VmReply::Resumed => Ok(()),
        other => Err(BoxliteError::Engine(format!(
            "unexpected shim reply for resume: {other:?}"
        ))),
    }
}

/// Sends a control operation to the shim with a deadline covering the whole exchange.
#[cfg(test)]
pub(crate) fn request(
    path: &Path,
    op: ControlOp,
    timeout: Duration,
) -> boxlite_shared::BoxliteResult<ControlReply> {
    let response = exchange(path, op, None, timeout).map_err(|error| {
        BoxliteError::Engine(format!(
            "VMM control request to {} failed: {error}",
            path.display()
        ))
    })?;
    response.map_err(map_control_error)
}

#[cfg(test)]
#[path = "tests/vmm_socket.rs"]
mod tests;
