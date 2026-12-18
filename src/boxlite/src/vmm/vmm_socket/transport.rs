use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};

#[cfg(target_os = "linux")]
fn remaining(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "VMM control deadline"))
}

/// A kernel socket timeout is the deadline, whichever loop the kernel interrupted.
#[cfg(target_os = "linux")]
fn timed_out(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::WouldBlock => {
            io::Error::new(io::ErrorKind::TimedOut, "VMM control deadline")
        }
        _ => error,
    }
}

#[cfg(target_os = "linux")]
pub(super) fn connect(path: &Path, end: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: a zeroed address has a NUL-terminated pathname buffer.
    let mut address: libc::sockaddr_un = unsafe { zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "VMM control socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (destination, source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = *source as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: socket has scalar arguments and returns a fresh fd on success.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this stream takes ownership of the fresh socket.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // Linux applies SO_SNDTIMEO to a blocking connect waiting on the listener backlog.
    stream.set_write_timeout(Some(remaining(end)?))?;
    // SAFETY: the initialized address covers `length` bytes, including the trailing NUL.
    if unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) } < 0 {
        return Err(timed_out(io::Error::last_os_error()));
    }
    Ok(stream)
}

// Set O_NONBLOCK as well as MSG_DONTWAIT: macOS does not reliably honor
// MSG_DONTWAIT alone. Tokio then owns the socket's readiness and deadlines.
pub(super) fn prepare_stream(stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(true)
}

// Configure the listener before accept. Darwin inherits the flag and can
// reject setsockopt on an accepted stream whose peer has already disconnected.
#[cfg(target_os = "macos")]
pub(super) fn suppress_sigpipe(socket: &impl AsRawFd) -> io::Result<()> {
    let one: libc::c_int = 1;
    // SAFETY: the caller owns a live socket and `one` stays live across the call.
    if unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFD)` / `F_SETFD` operate on the open descriptor `fd`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Maximum number of file descriptors transferable in a single `SCM_RIGHTS` message.
pub(crate) const MAX_ANCILLARY_FDS: usize = 8;

const SEND_CONTROL_BYTES: usize = 128;

#[cfg(target_os = "macos")]
const RECV_CONTROL_BYTES: usize = 2048;
#[cfg(not(target_os = "macos"))]
const RECV_CONTROL_BYTES: usize = 64;

// cmsghdr alignment is required even when the byte capacity is sufficient.
#[repr(C)]
struct Ancillary<const N: usize = SEND_CONTROL_BYTES> {
    alignment: [libc::cmsghdr; 0],
    bytes: [u8; N],
}

/// A connection can deliver up to [`MAX_ANCILLARY_FDS`] descriptors with its HTTP request.
#[derive(Clone, Default)]
pub(super) struct ReceivedFiles(Arc<Mutex<Vec<File>>>);

impl ReceivedFiles {
    pub(super) fn take(&self) -> Vec<File> {
        std::mem::take(&mut *self.0.lock().expect("received files lock poisoned"))
    }

    fn store(&self, files: Vec<File>) {
        *self.0.lock().expect("received files lock poisoned") = files;
    }
}

/// Preserves Unix ancillary data while Hyper reads and writes HTTP bytes.
pub(super) struct AncillaryIo {
    stream: tokio::net::UnixStream,
    outgoing: Vec<File>,
    received: ReceivedFiles,
    first_read: bool,
}

impl AncillaryIo {
    pub(super) fn new(
        stream: tokio::net::UnixStream,
        outgoing: Vec<File>,
    ) -> (Self, ReceivedFiles) {
        let received = ReceivedFiles::default();
        (
            Self {
                stream,
                outgoing,
                received: received.clone(),
                first_read: true,
            },
            received,
        )
    }
}

impl AsyncRead for AncillaryIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // recvmsg can return preceding bytes together with later descriptors.
        // Isolating the first byte binds the descriptors to this HTTP exchange.
        let limit = if this.first_read {
            1
        } else {
            buffer.remaining()
        };
        loop {
            ready!(this.stream.poll_read_ready(cx))?;
            let result = this.stream.try_io(Interest::READABLE, || {
                receive_with_files(
                    this.stream.as_raw_fd(),
                    buffer.initialize_unfilled_to(limit),
                )
            });
            match result {
                Ok((count, files)) => {
                    if !files.is_empty() {
                        if !this.first_read {
                            return Poll::Ready(Err(invalid_ancillary()));
                        }
                        this.received.store(files);
                    }
                    this.first_read = false;
                    buffer.advance(count);
                    return Poll::Ready(Ok(()));
                }
                Err(error) if retry_io(&error) => continue,
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

impl AsyncWrite for AncillaryIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.outgoing.is_empty() {
            return Pin::new(&mut this.stream).poll_write(cx, bytes);
        }
        if this.outgoing.len() > MAX_ANCILLARY_FDS {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many control descriptors",
            )));
        }
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let fds: Vec<RawFd> = this.outgoing.iter().map(AsRawFd::as_raw_fd).collect();
        loop {
            ready!(this.stream.poll_write_ready(cx))?;
            let result = this.stream.try_io(Interest::WRITABLE, || {
                send_with_files(this.stream.as_raw_fd(), bytes, &fds)
            });
            match result {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Ok(count) => {
                    // The kernel transfers the descriptors on the first positive write.
                    this.outgoing.clear();
                    return Poll::Ready(Ok(count));
                }
                Err(error) if retry_io(&error) => continue,
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

fn retry_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

pub(super) fn send_with_files(socket: RawFd, bytes: &[u8], files: &[RawFd]) -> io::Result<usize> {
    if files.is_empty() || files.len() > MAX_ANCILLARY_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid control descriptor count",
        ));
    }
    let payload_len = std::mem::size_of_val(files);
    // SAFETY: `CMSG_SPACE` is a pure size calculation for `payload_len`.
    let space = unsafe { libc::CMSG_SPACE(payload_len as _) } as usize;
    assert!(
        space <= SEND_CONTROL_BYTES,
        "SCM_RIGHTS control buffer too small: need {space}, have {SEND_CONTROL_BYTES}"
    );
    let mut control = Ancillary::<SEND_CONTROL_BYTES> {
        alignment: [],
        bytes: [0; SEND_CONTROL_BYTES],
    };
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: a zeroed msghdr has no optional address pointers.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.bytes.as_mut_ptr().cast();
    // SAFETY: the aligned control buffer fits a header and `files.len()` descriptors.
    let sent = unsafe {
        msg.msg_controllen = space as _;
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(payload_len as _) as _;
        let data = libc::CMSG_DATA(header).cast::<RawFd>();
        for (index, &fd) in files.iter().enumerate() {
            std::ptr::write_unaligned(data.add(index), fd);
        }
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MSG_DONTWAIT;
        libc::sendmsg(socket, &msg, flags)
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sent as usize)
}

fn receive_with_files(socket: RawFd, bytes: &mut [u8]) -> io::Result<(usize, Vec<File>)> {
    let mut control = Ancillary::<RECV_CONTROL_BYTES> {
        alignment: [],
        bytes: [0; RECV_CONTROL_BYTES],
    };
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: a zeroed msghdr has no optional address pointers.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.bytes.as_mut_ptr().cast();
    msg.msg_controllen = control.bytes.len() as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    // SAFETY: the iovec and control buffer are live and writable for their declared lengths.
    let received = unsafe { libc::recvmsg(socket, &mut msg, flags) };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut files = Vec::new();
    let mut saw_rights = false;
    let mut invalid = msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0;
    let control_len = msg.msg_controllen;
    #[cfg(any(not(target_os = "linux"), target_env = "musl"))]
    let control_len = control_len as usize;
    let control_end = control.bytes.as_ptr() as usize + control_len.min(control.bytes.len());
    // SAFETY: recvmsg populated msg and its aligned control buffer.
    let (mut header, base) = unsafe { (libc::CMSG_FIRSTHDR(&msg), libc::CMSG_LEN(0) as usize) };
    while !header.is_null() {
        // SAFETY: this header was returned by the walk over the live buffer.
        let cmsg = unsafe { &*header };
        let length = cmsg.cmsg_len;
        #[cfg(any(not(target_os = "linux"), target_env = "musl"))]
        let length = length as usize;
        if length < base {
            invalid = true;
            break;
        }
        if cmsg.cmsg_level == libc::SOL_SOCKET && cmsg.cmsg_type == libc::SCM_RIGHTS {
            if saw_rights {
                invalid = true;
            }
            saw_rights = true;
            // SAFETY: the kernel initialized this header and its payload.
            let data = unsafe { libc::CMSG_DATA(header) }.cast::<RawFd>();
            let available = control_end.saturating_sub(data as usize);
            let declared = length - base;
            let count = declared.min(available) / size_of::<RawFd>();
            for index in 0..count {
                // SAFETY: each full FD fits within `available` bytes of `control`.
                // Take ownership immediately so even descriptors from invalid messages are closed.
                let descriptor = unsafe { File::from_raw_fd(data.add(index).read_unaligned()) };
                #[cfg(not(target_os = "linux"))]
                if set_cloexec(descriptor.as_raw_fd()).is_err() {
                    invalid = true;
                    continue;
                }
                if files.len() >= MAX_ANCILLARY_FDS {
                    invalid = true;
                } else {
                    files.push(descriptor);
                }
            }
            invalid |= !declared.is_multiple_of(size_of::<RawFd>()) || declared > available;
        } else {
            invalid = true;
        }
        // SAFETY: header belongs to msg's live, kernel-populated buffer.
        header = unsafe { libc::CMSG_NXTHDR(&msg, header) };
    }
    if invalid {
        return Err(invalid_ancillary());
    }
    Ok((received as usize, files))
}

fn invalid_ancillary() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "VMM control ancillary data")
}

/// Whether the peer connected as `owner`, the uid this shim serves.
#[cfg(any(
    test,
    feature = "krun",
    all(feature = "native", target_os = "linux", target_arch = "x86_64")
))]
pub(super) fn same_user(stream: &UnixStream, owner: libc::uid_t) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: ucred is initialized before getsockopt writes to it.
        let mut credentials: libc::ucred = unsafe { zeroed() };
        let mut length = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: credentials and length are writable for the supplied size.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(length as usize == size_of::<libc::ucred>() && credentials.uid == owner)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `getpeereid` writes valid uid/gid for a connected Unix stream.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid == owner)
    }
}
