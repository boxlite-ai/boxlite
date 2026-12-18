// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Typed control requests for one disk while the VM runs.
//!
//! A [`DiskSender`] queues the request and rings a doorbell socket. The block
//! device registers the doorbell's other end with the workers at each
//! activation and applies queued requests on the worker thread, between
//! guest requests, so the handle never touches the device. A request sent
//! before the driver activates the device waits for that activation.

use std::{
    fmt,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError},
    },
    time::Duration,
};

use super::backend::DiskBackend;
use crate::virtio::EventSource;

const ATTACH_UNBOUND: u8 = 0;
const ATTACH_ATTACHING: u8 = 1;
const ATTACH_BOUND: u8 = 2;

/// Exclusive one-way attach state shared between cloned [`DiskSender`] handles
/// and any in-flight [`AttachLease`].
struct AttachSlot {
    state: AtomicU8,
    read_only: bool,
}

/// Exclusive reservation for an in-flight attach operation on a deferred disk.
///
/// Dropping the lease without calling [`Self::commit_bound`] returns the slot
/// to `UNBOUND` so a later attach can retry.
pub(crate) struct AttachLease {
    slot: Arc<AttachSlot>,
    committed: bool,
}

impl AttachLease {
    /// Marks the slot permanently bound after the worker attaches the backend.
    pub(crate) fn commit_bound(mut self) {
        self.committed = true;
        let prev = self.slot.state.swap(ATTACH_BOUND, Ordering::AcqRel);
        debug_assert_eq!(prev, ATTACH_ATTACHING);
    }
}

impl Drop for AttachLease {
    fn drop(&mut self) {
        if !self.committed {
            let prev = self.slot.state.swap(ATTACH_UNBOUND, Ordering::AcqRel);
            debug_assert_eq!(prev, ATTACH_ATTACHING);
        }
    }
}

/// Sends control requests to one disk of a running VM from any thread.
#[derive(Clone)]
pub(crate) struct DiskSender {
    requests: Sender<BlockControlRequest>,
    bell: Arc<UnixStream>,
    attach_slot: Arc<AttachSlot>,
}

impl fmt::Debug for DiskSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskSender").finish_non_exhaustive()
    }
}

/// Cancellable payload for [`BlockControlRequest::Attach`].
pub(crate) type AttachPayload = Arc<Mutex<Option<(Box<dyn DiskBackend>, AttachLease)>>>;

impl DiskSender {
    /// Grows the disk to `bytes` and notifies the guest when capacity increases.
    /// `bytes` must be a multiple of 512 and no smaller than the current size;
    /// the current size succeeds without changing capacity or notifying, so
    /// a retry after a timeout is safe. A timeout leaves the request queued:
    /// the device still applies it when the guest activates it.
    pub(crate) fn grow(&self, bytes: u64, timeout: Duration) -> io::Result<u64> {
        self.request(timeout, |reply| BlockControlRequest::Resize {
            bytes,
            reply,
        })
    }

    /// Atomically reserves the disk slot for attaching a backend with
    /// `read_only`, before opening any image for writing.
    pub(crate) fn acquire_attach_lease(&self, read_only: bool) -> io::Result<AttachLease> {
        loop {
            match self.attach_slot.state.load(Ordering::Acquire) {
                ATTACH_BOUND => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "the disk backend is already bound",
                    ));
                }
                ATTACH_ATTACHING => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another attach request is already in progress for this disk",
                    ));
                }
                ATTACH_UNBOUND => {
                    if read_only != self.attach_slot.read_only {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "attached disk read-only mode does not match",
                        ));
                    }
                    if self
                        .attach_slot
                        .state
                        .compare_exchange(
                            ATTACH_UNBOUND,
                            ATTACH_ATTACHING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return Ok(AttachLease {
                            slot: Arc::clone(&self.attach_slot),
                            committed: false,
                        });
                    }
                }
                _ => unreachable!("invalid attach slot state"),
            }
        }
    }

    /// Attaches a real backend to a deferred 0-byte disk and notifies the
    /// guest with its new capacity. A timeout leaves the request queued.
    #[cfg(test)]
    pub(crate) fn attach(
        &self,
        backend: Box<dyn DiskBackend>,
        timeout: Duration,
    ) -> io::Result<u64> {
        let lease = self.acquire_attach_lease(backend.disk_info().read_only)?;
        self.attach_with_lease(backend, lease, timeout)
    }

    /// Enqueues an attach request holding its exclusive [`AttachLease`].
    /// A timeout leaves the request (and lease) queued until the worker runs.
    /// If waking the worker fails after enqueueing and the payload has not yet
    /// been claimed, the payload is taken and dropped immediately so the lease
    /// returns the slot to `UNBOUND`. If the worker already claimed the
    /// payload, the caller waits for the worker's actual reply instead of
    /// returning the wake error.
    pub(crate) fn attach_with_lease(
        &self,
        backend: Box<dyn DiskBackend>,
        lease: AttachLease,
        timeout: Duration,
    ) -> io::Result<u64> {
        self.attach_with_lease_inner(backend, lease, timeout, || {})
    }

    fn attach_with_lease_inner(
        &self,
        backend: Box<dyn DiskBackend>,
        lease: AttachLease,
        timeout: Duration,
        after_enqueue: impl FnOnce(),
    ) -> io::Result<u64> {
        let payload = Arc::new(Mutex::new(Some((backend, lease))));
        let cancel = Arc::clone(&payload);
        let (reply, done) = mpsc::sync_channel(1);
        self.requests
            .send(BlockControlRequest::Attach { payload, reply })
            .map_err(|_| gone())?;
        after_enqueue();
        if let Err(error) = self.ring_bell() {
            // Only abort when we actually reclaim the unclaimed payload. If
            // the worker already took it, wait for the real bind result.
            if let Some(unclaimed) = cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
                drop(unclaimed);
                return Err(error);
            }
        }
        Self::wait_reply(done, timeout)
    }

    #[cfg(test)]
    pub(crate) fn attach_with_lease_after_enqueue(
        &self,
        backend: Box<dyn DiskBackend>,
        lease: AttachLease,
        timeout: Duration,
        after_enqueue: impl FnOnce(),
    ) -> io::Result<u64> {
        self.attach_with_lease_inner(backend, lease, timeout, after_enqueue)
    }

    /// The constructor pairs each operation with its own reply type; only the
    /// request travels to the worker. A timeout leaves that request queued.
    fn request<T>(
        &self,
        timeout: Duration,
        build: impl FnOnce(SyncSender<io::Result<T>>) -> BlockControlRequest,
    ) -> io::Result<T> {
        let (reply, done) = mpsc::sync_channel(1);
        self.requests.send(build(reply)).map_err(|_| gone())?;
        self.ring_bell()?;
        Self::wait_reply(done, timeout)
    }

    fn ring_bell(&self) -> io::Result<()> {
        loop {
            match (&*self.bell).write(&[1]) {
                Ok(_) => return Ok(()),
                // A full doorbell is already ringing.
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn wait_reply<T>(done: Receiver<io::Result<T>>, timeout: Duration) -> io::Result<T> {
        done.recv_timeout(timeout).map_err(|error| match error {
            RecvTimeoutError::Timeout => io::Error::new(
                io::ErrorKind::TimedOut,
                "the disk has not applied the control request yet",
            ),
            RecvTimeoutError::Disconnected => gone(),
        })?
    }

    #[cfg(test)]
    pub(crate) fn close_bell(&self) -> io::Result<()> {
        self.bell.shutdown(std::net::Shutdown::Write)
    }
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the disk is gone")
}

/// Each operation carries the reply type its caller expects.
pub(crate) enum BlockControlRequest {
    Resize {
        bytes: u64,
        reply: SyncSender<io::Result<u64>>,
    },
    Attach {
        payload: AttachPayload,
        reply: SyncSender<io::Result<u64>>,
    },
}

/// The device's end: the queue and the doorbell it registers.
pub(crate) struct Controls {
    requests: Receiver<BlockControlRequest>,
    bell: UnixStream,
}

impl Controls {
    /// A source the workers poll for this activation; it reads ready once a
    /// handle rings, including a ring from before the registration.
    pub(crate) fn event_source(&self) -> io::Result<Box<dyn EventSource>> {
        let bell = self.bell.try_clone()?;
        Ok(Box::new(Bell(mio::net::UnixStream::from_std(bell))))
    }

    /// Silences the doorbell, then returns every queued request. Reading the
    /// doorbell first keeps a request queued after this call ringing again.
    pub(crate) fn take(&mut self) -> Vec<BlockControlRequest> {
        let mut buf = [0u8; 64];
        while matches!((&self.bell).read(&mut buf), Ok(read) if read > 0) {}
        let mut taken = Vec::new();
        loop {
            match self.requests.try_recv() {
                Ok(request) => taken.push(request),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return taken,
            }
        }
    }
}

/// Creates one disk's handle and the device's end.
pub(crate) fn channel(deferred: bool, read_only: bool) -> io::Result<(DiskSender, Controls)> {
    let (ring, bell) = UnixStream::pair()?;
    ring.set_nonblocking(true)?;
    bell.set_nonblocking(true)?;
    let (requests, queue) = mpsc::channel();
    let initial = if deferred {
        ATTACH_UNBOUND
    } else {
        ATTACH_BOUND
    };
    Ok((
        DiskSender {
            requests,
            bell: Arc::new(ring),
            attach_slot: Arc::new(AttachSlot {
                state: AtomicU8::new(initial),
                read_only,
            }),
        },
        Controls {
            requests: queue,
            bell,
        },
    ))
}

struct Bell(mio::net::UnixStream);

impl EventSource for Bell {
    fn as_source(&mut self) -> &mut dyn mio::event::Source {
        &mut self.0
    }
}
