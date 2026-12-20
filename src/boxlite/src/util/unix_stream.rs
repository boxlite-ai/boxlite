//! Unix stream writes that fail with `EPIPE` instead of raising `SIGPIPE`.
//!
//! Writing to a Unix socket whose peer closed raises `SIGPIPE` unless the write
//! says otherwise. `std` passes `MSG_NOSIGNAL` to `send` but not to `writev`,
//! which the vectored writes of HTTP/1 and HTTP/2 connection drivers reach.
//! A process that embeds `libboxlite`, such as a Go or CGO host, keeps `SIGPIPE`
//! lethal on threads it does not own, so such a write ends the process with
//! neither a panic nor an error.

use std::io::{self, IoSlice};
#[cfg(target_os = "macos")]
use std::mem::size_of;
#[cfg(target_os = "linux")]
use std::mem::zeroed;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
use std::pin::Pin;
#[cfg(target_os = "linux")]
use std::task::ready;
use std::task::{Context, Poll};
#[cfg(target_os = "linux")]
use tokio::io::Interest;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;

/// Keep a socket's writes from raising `SIGPIPE`: a closed peer fails with `EPIPE`.
///
/// Darwin has no per-write flag. It inherits the option through `accept`, and
/// can reject the call on an accepted stream whose peer has already disconnected,
/// so a server sets it on its listener.
#[cfg(target_os = "macos")]
pub(crate) fn suppress_sigpipe(socket: &impl AsRawFd) -> io::Result<()> {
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

/// A connected Unix stream whose writes report a closed peer as `EPIPE`.
///
/// Reads, shutdowns, and the readiness registration stay with the wrapped stream.
pub(crate) struct NoSigpipeUnixStream {
    stream: UnixStream,
}

impl NoSigpipeUnixStream {
    /// Wrap a connected stream.
    ///
    /// Darwin carries the protection on the socket itself, so a rejected
    /// `setsockopt` must surface instead of leaving the stream unprotected.
    pub(crate) fn new(stream: UnixStream) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        suppress_sigpipe(&stream)?;
        Ok(Self { stream })
    }
}

/// One `sendmsg` with `MSG_NOSIGNAL` per readiness of `stream`.
///
/// [`NoSigpipeUnixStream`] writes through here, and so does a stream whose owner
/// must keep the `UnixStream` itself, such as a tunnel that later hands its fd
/// to an SDK.
#[cfg(target_os = "linux")]
pub(crate) fn poll_send_nosignal(
    stream: &mut UnixStream,
    cx: &mut Context<'_>,
    slices: &[IoSlice<'_>],
) -> Poll<io::Result<usize>> {
    if slices.is_empty() {
        return Poll::Ready(Ok(0));
    }
    loop {
        ready!(stream.poll_write_ready(cx))?;
        // `try_io` clears the readiness and reports `WouldBlock` when the
        // kernel refuses the write, so the next poll waits for the peer.
        match stream.try_io(Interest::WRITABLE, || send_msg(stream.as_raw_fd(), slices)) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            result => return Poll::Ready(result),
        }
    }
}

impl AsyncRead for NoSigpipeUnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for NoSigpipeUnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        #[cfg(target_os = "linux")]
        {
            poll_send_nosignal(&mut self.get_mut().stream, cx, &[IoSlice::new(bytes)])
        }
        #[cfg(not(target_os = "linux"))]
        {
            Pin::new(&mut self.get_mut().stream).poll_write(cx, bytes)
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        slices: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if slices.is_empty() {
            return Poll::Ready(Ok(0));
        }

        #[cfg(target_os = "linux")]
        {
            poll_send_nosignal(&mut self.get_mut().stream, cx, slices)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, slices)
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// `MSG_NOSIGNAL` turns a closed peer into `EPIPE` instead of a signal.
#[cfg(target_os = "linux")]
fn send_msg(socket: RawFd, slices: &[IoSlice<'_>]) -> io::Result<usize> {
    // The kernel rejects more segments than `UIO_MAXIOV`; a later write sends the rest.
    let slices = &slices[..slices.len().min(libc::UIO_MAXIOV as usize)];
    // SAFETY: a zeroed `msghdr` names no address, control data, or flags.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = slices.as_ptr().cast_mut().cast();
    message.msg_iovlen = slices.len() as _;
    loop {
        // SAFETY: the segments and their buffers are live and unchanged across the call.
        let sent = unsafe { libc::sendmsg(socket, &message, libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::slice;

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn pair() -> (NoSigpipeUnixStream, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        (NoSigpipeUnixStream::new(stream).unwrap(), peer)
    }

    /// Write every chunk, which takes several calls once the socket buffer is full.
    async fn write_all(stream: &mut NoSigpipeUnixStream, chunks: &[&[u8]]) {
        // Position of the next unsent byte: `offset` into `chunks[index]`.
        let (mut index, mut offset) = (0, 0);
        while index < chunks.len() {
            let slices: Vec<IoSlice<'_>> = std::iter::once(&chunks[index][offset..])
                .chain(chunks[index + 1..].iter().copied())
                .map(IoSlice::new)
                .collect();
            let sent = stream.write_vectored(&slices).await.unwrap();
            assert!(sent > 0, "non-empty chunks must make progress");
            // Skip the chunks this call consumed and split the first one it left.
            offset += sent;
            while index < chunks.len() && offset >= chunks[index].len() {
                offset -= chunks[index].len();
                index += 1;
            }
        }
    }

    #[tokio::test]
    async fn writes_to_a_closed_peer_fail_with_epipe() {
        let (mut stream, peer) = pair();
        drop(peer);
        let error = stream.write(b"GET /").await.unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPIPE));
        let error = stream
            .write_vectored(&[IoSlice::new(b"PO"), IoSlice::new(b"ST /")])
            .await
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPIPE));
    }

    #[tokio::test]
    async fn vectored_write_larger_than_the_socket_buffer_completes_in_order() {
        let (mut stream, mut peer) = pair();
        // Far more than the socket buffer holds, so the kernel refuses part of it
        // until the peer reads.
        let payload: Vec<u8> = (0..4 << 20).map(|byte| byte as u8).collect();
        let half = payload.len() / 2;
        let ((), received) = tokio::join!(
            async {
                write_all(&mut stream, &[&payload[..half], &payload[half..]]).await;
            },
            async {
                let mut received = vec![0u8; payload.len()];
                peer.read_exact(&mut received).await.unwrap();
                received
            },
        );
        assert_eq!(received, payload);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn vectored_write_with_more_segments_than_the_kernel_accepts_completes() {
        let (mut stream, mut peer) = pair();
        let payload: Vec<u8> = (0..libc::UIO_MAXIOV as usize + 5)
            .map(|byte| byte as u8)
            .collect();
        let chunks: Vec<&[u8]> = payload.iter().map(slice::from_ref).collect();
        write_all(&mut stream, &chunks).await;
        let mut received = vec![0u8; payload.len()];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(received, payload);
    }

    #[tokio::test]
    async fn empty_writes_send_nothing() {
        let (mut stream, _peer) = pair();
        assert_eq!(stream.write(&[]).await.unwrap(), 0);
        assert_eq!(stream.write_vectored(&[]).await.unwrap(), 0);
    }
}
