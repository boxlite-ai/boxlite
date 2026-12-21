// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! A deferred 0-byte placeholder block backend that transitions once from
//! `Unbound` to `Bound` when a real synchronous backend is attached at runtime.

use std::io;

use super::{
    VIRTIO_BLK_S_IOERR,
    backend::{CompletedRequest, DiskBackend, DiskInfo, Request, SubmitOutcome},
};
use crate::virtio::EventSource;

/// Strict one-way state machine for a deferred block device: `Unbound -> Bound`.
enum State {
    Unbound(DiskInfo),
    Bound(Box<dyn DiskBackend>),
}

/// A placeholder block backend that starts at 0 bytes and rejects guest I/O
/// until a real synchronous backend is attached via [`DiskBackend::attach`].
pub(crate) struct DeferredBackend {
    state: State,
}

impl DeferredBackend {
    /// Creates an unbound 0-byte placeholder with the given read-only policy.
    pub(crate) fn new(read_only: bool) -> Self {
        Self {
            state: State::Unbound(DiskInfo {
                capacity_sectors: 0,
                read_only,
                discard_sector_alignment: 1,
            }),
        }
    }
}

impl DiskBackend for DeferredBackend {
    fn disk_info(&self) -> DiskInfo {
        match &self.state {
            State::Unbound(info) => *info,
            State::Bound(backend) => backend.disk_info(),
        }
    }

    fn is_unbound(&self) -> bool {
        matches!(self.state, State::Unbound(_))
    }

    fn attach(&mut self, mut backend: Box<dyn DiskBackend>) -> io::Result<DiskInfo> {
        let info = match &self.state {
            State::Unbound(info) => *info,
            State::Bound(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the disk backend is already bound",
                ));
            }
        };
        if backend.event_source().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot attach an asynchronous disk backend",
            ));
        }
        let new_info = backend.disk_info();
        if new_info.capacity_sectors == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attached disk capacity must be non-zero",
            ));
        }
        if new_info.read_only != info.read_only {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attached disk read-only mode does not match",
            ));
        }
        if new_info.discard_sector_alignment != info.discard_sector_alignment {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attached disk discard alignment does not match",
            ));
        }
        self.state = State::Bound(backend);
        Ok(new_info)
    }

    fn resize_grow(&mut self, bytes: u64) -> io::Result<DiskInfo> {
        match &mut self.state {
            State::Unbound(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot resize an unbound deferred disk",
            )),
            State::Bound(backend) => backend.resize_grow(bytes),
        }
    }

    fn submit(&mut self, token: u32, request: Request) -> SubmitOutcome {
        match &mut self.state {
            State::Unbound(_) => SubmitOutcome::Done(CompletedRequest {
                token,
                status: VIRTIO_BLK_S_IOERR,
                request,
            }),
            State::Bound(backend) => backend.submit(token, request),
        }
    }

    fn completions(&mut self, out: &mut Vec<CompletedRequest>) {
        if let State::Bound(backend) = &mut self.state {
            backend.completions(out);
        }
    }

    fn event_source(&mut self) -> Option<Box<dyn EventSource>> {
        match &mut self.state {
            State::Unbound(_) => None,
            State::Bound(backend) => backend.event_source(),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.state {
            State::Unbound(_) => Ok(()),
            State::Bound(backend) => backend.flush(),
        }
    }
}
