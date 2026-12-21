// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for `DeferredBackend`, `VirtioBlk::attach`, and
//! `ImagoBackend::from_fd_chain`.

use std::fs::OpenOptions;

use imago::{FormatCreateBuilder, StorageCreateOptions, file::File as ImagoFile, qcow2::Qcow2};

use super::*;

/// A synchronous fake backend with configurable `DiskInfo`, flush tracking,
/// and injectable flush error.
struct StubSyncBackend {
    info: DiskInfo,
    flushes: Arc<AtomicUsize>,
    flush_error: Option<io::ErrorKind>,
}

impl StubSyncBackend {
    fn new(info: DiskInfo) -> Self {
        Self {
            info,
            flushes: Arc::new(AtomicUsize::new(0)),
            flush_error: None,
        }
    }
}

impl DiskBackend for StubSyncBackend {
    fn disk_info(&self) -> DiskInfo {
        self.info
    }

    fn resize_grow(&mut self, _bytes: u64) -> io::Result<DiskInfo> {
        Err(io::Error::other("unsupported"))
    }

    fn submit(&mut self, token: u32, request: Request) -> SubmitOutcome {
        SubmitOutcome::Done(CompletedRequest {
            token,
            status: VIRTIO_BLK_S_OK,
            request,
        })
    }

    fn completions(&mut self, _out: &mut Vec<CompletedRequest>) {}

    fn event_source(&mut self) -> Option<Box<dyn EventSource>> {
        None
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        self.flush_error.map_or(Ok(()), |kind| Err(kind.into()))
    }
}

/// An unbound backend that defers submissions so `VirtioBlk::attach` can be
/// tested with a non-empty `inflight` table.
struct UnboundPendingBackend {
    info: DiskInfo,
    state: Arc<Mutex<FakeState>>,
}

impl DiskBackend for UnboundPendingBackend {
    fn disk_info(&self) -> DiskInfo {
        self.info
    }

    fn is_unbound(&self) -> bool {
        true
    }

    fn resize_grow(&mut self, _bytes: u64) -> io::Result<DiskInfo> {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot resize an unbound deferred disk",
        ))
    }

    fn submit(&mut self, token: u32, request: Request) -> SubmitOutcome {
        self.state.lock().unwrap().pending.push((token, request));
        SubmitOutcome::Pending
    }

    fn completions(&mut self, out: &mut Vec<CompletedRequest>) {
        out.append(&mut self.state.lock().unwrap().done);
    }

    fn event_source(&mut self) -> Option<Box<dyn EventSource>> {
        Some(Box::new(TestSource))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn standalone_qcow2(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let file = ImagoFile::create_open(StorageCreateOptions::new().filename(&path).size(0)).unwrap();
    Qcow2::<ImagoFile>::create_builder(file)
        .size(IMAGE_BYTES)
        .create()
        .unwrap();
    path
}

fn qcow2_with_backing(dir: &Path, name: &str, backing_str: String, backing_fmt: &str) -> PathBuf {
    let path = dir.join(name);
    let file = ImagoFile::create_open(StorageCreateOptions::new().filename(&path).size(0)).unwrap();
    Qcow2::<ImagoFile>::create_builder(file)
        .size(IMAGE_BYTES)
        .backing(backing_str, backing_fmt.to_owned())
        .create()
        .unwrap();
    path
}

fn open_rw(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

fn open_ro(path: &Path) -> File {
    OpenOptions::new().read(true).open(path).unwrap()
}

fn submit_read(backend: &mut dyn DiskBackend, offset: u64, len: usize) -> (u8, Vec<u8>) {
    let SubmitOutcome::Done(done) = backend.submit(
        0,
        Request {
            kind: RequestKind::In {
                offset,
                buf: vec![0u8; len],
            },
        },
    ) else {
        panic!("expected inline completion");
    };
    let RequestKind::In { buf, .. } = done.request.kind else {
        panic!("expected In request");
    };
    (done.status, buf)
}

fn submit_write(backend: &mut dyn DiskBackend, offset: u64, data: Vec<u8>) -> u8 {
    let SubmitOutcome::Done(done) = backend.submit(
        0,
        Request {
            kind: RequestKind::Out {
                offset,
                buf: data,
                sync: false,
            },
        },
    ) else {
        panic!("expected inline completion");
    };
    done.status
}

fn assert_unbound_ioerr(fixture: &mut Fixture, expected_used: u16, run: impl FnOnce(&mut Fixture)) {
    fixture
        .memory
        .write_obj(0xFEu8, GuestAddress(STATUS))
        .unwrap();
    run(fixture);
    assert_eq!(fixture.status(), VIRTIO_BLK_S_IOERR);
    let (used_idx, entries) = fixture.used();
    assert_eq!(used_idx, expected_used);
    assert_eq!(entries.last().unwrap().1, 1);
}

#[test]
fn unbound_deferred_disk_rejects_all_guest_io_and_grows_while_allowing_flush() {
    let mut fixture = Fixture::deferred(false);
    assert_eq!(fixture.capacity(), 0);
    assert_eq!(fixture.config_raised(), 0);

    // 0-length IN at sector 0 reaches the backend and returns IOERR.
    assert_unbound_ioerr(&mut fixture, 1, |f| {
        f.header(VIRTIO_BLK_T_IN, 0);
        f.chain(&[(HEADER, 16, 0), (STATUS, 1, WRITE)]);
        f.kick().unwrap();
    });

    // 0-length OUT at sector 0 reaches the backend and returns IOERR.
    assert_unbound_ioerr(&mut fixture, 2, |f| {
        f.header(VIRTIO_BLK_T_OUT, 0);
        f.chain(&[(HEADER, 16, 0), (STATUS, 1, WRITE)]);
        f.kick().unwrap();
    });

    // Out-of-bounds IN and OUT return IOERR.
    assert_unbound_ioerr(&mut fixture, 3, |f| f.read(0, 512).unwrap());
    assert_unbound_ioerr(&mut fixture, 4, |f| f.write(0, &[0x55; 512]).unwrap());

    // Negotiated FLUSH and DISCARD return IOERR while unbound.
    assert_unbound_ioerr(&mut fixture, 5, |f| f.bare(VIRTIO_BLK_T_FLUSH).unwrap());
    assert_unbound_ioerr(&mut fixture, 6, |f| f.discard(0, 1, 0).unwrap());

    // Without FLUSH/DISCARD negotiated, those requests still return IOERR while unbound.
    fixture.reactivate(VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX);
    assert_unbound_ioerr(&mut fixture, 1, |f| f.bare(VIRTIO_BLK_T_FLUSH).unwrap());
    assert_unbound_ioerr(&mut fixture, 2, |f| f.discard(0, 1, 0).unwrap());

    // Missing status byte still produces NeedsReset even while unbound.
    fixture.header(VIRTIO_BLK_T_IN, 0);
    fixture.chain(&[(HEADER, 16, 0)]);
    assert!(matches!(fixture.kick(), Err(DeviceError::NeedsReset(_))));

    // Read-only deferred placeholder also returns IOERR for FLUSH/DISCARD/OUT/IN.
    let mut ro = Fixture::deferred(true);
    assert_unbound_ioerr(&mut ro, 1, |f| f.bare(VIRTIO_BLK_T_FLUSH).unwrap());
    assert_unbound_ioerr(&mut ro, 2, |f| f.discard(0, 1, 0).unwrap());
    assert_unbound_ioerr(&mut ro, 3, |f| f.write(0, &[0x11; 512]).unwrap());
    assert_unbound_ioerr(&mut ro, 4, |f| f.read(0, 512).unwrap());

    // Direct backend submit of Discard also returns IOERR.
    let mut direct = DeferredBackend::new(false);
    assert!(direct.is_unbound());
    let SubmitOutcome::Done(done) = direct.submit(
        7,
        Request {
            kind: RequestKind::Discard {
                offset: 0,
                len: 512,
            },
        },
    ) else {
        panic!("expected inline completion");
    };
    assert_eq!(done.token, 7);
    assert_eq!(done.status, VIRTIO_BLK_S_IOERR);
    assert!(direct.flush().is_ok());

    // Device quiesce succeeds while unbound (flush() is a no-op).
    ro.blk.quiesce().unwrap();

    // Both grow(0) and grow(512) are rejected with InvalidInput.
    for target in [0, SECTOR_SIZE] {
        let err = ro.grow(target).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "target={target}");
    }
    assert_eq!(ro.capacity(), 0);
    assert_eq!(ro.config_raised(), 0);
}

#[test]
fn attach_transitions_once_updates_config_raises_interrupt_and_survives_reset() {
    let mut fixture = Fixture::deferred(false);
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let backend = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();

    let bytes = fixture.attach(Box::new(backend)).unwrap();
    assert_eq!(bytes, IMAGE_BYTES);
    assert_eq!(fixture.capacity(), IMAGE_BYTES / SECTOR_SIZE);
    assert_eq!(fixture.config_raised(), 1);

    // Guest read and write now succeed against the attached image.
    fixture.read(0, 512).unwrap();
    assert_eq!(fixture.status(), VIRTIO_BLK_S_OK);
    assert_eq!(fixture.data(512), vec![0xAA; 512]);

    fixture.write(1, &[0x77; 512]).unwrap();
    assert_eq!(fixture.status(), VIRTIO_BLK_S_OK);
    fixture.bare(VIRTIO_BLK_T_FLUSH).unwrap();
    assert_eq!(fixture.status(), VIRTIO_BLK_S_OK);
    assert_eq!(file_at(&path, 512, 512), vec![0x77; 512]);

    // Second attach fails with AlreadyExists without raising another config IRQ.
    let second = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();
    let err = fixture.attach(Box::new(second)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fixture.config_raised(), 1);

    // Resetting and reactivating the device keeps the backend Bound.
    let features = fixture.blk.spec().features;
    fixture.reactivate(features);
    assert_eq!(fixture.capacity(), IMAGE_BYTES / SECTOR_SIZE);
    fixture
        .memory
        .write_slice(&[0xEE; 512], GuestAddress(DATA))
        .unwrap();
    fixture
        .memory
        .write_obj(0xFEu8, GuestAddress(STATUS))
        .unwrap();
    fixture.read(1, 512).unwrap();
    assert_eq!(fixture.status(), VIRTIO_BLK_S_OK);
    assert_eq!(fixture.data(512), vec![0x77; 512]);
    let (used_idx, entries) = fixture.used();
    assert_eq!(used_idx, 1);
    assert_eq!(entries, vec![(0, 513)]);

    let third = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();
    assert_eq!(
        fixture.attach(Box::new(third)).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );

    // Online grow works after attach.
    assert_eq!(fixture.grow(2 * IMAGE_BYTES).unwrap(), 2 * IMAGE_BYTES);
    assert_eq!(fixture.capacity(), 2 * IMAGE_BYTES / SECTOR_SIZE);
    assert_eq!(fixture.config_raised(), 2);
}

#[test]
fn attach_on_regular_non_deferred_disk_returns_already_exists() {
    let mut fixture = Fixture::raw(false);
    let dir = tempdir().unwrap();
    let path = raw_image(dir.path());
    let backend = ImagoBackend::open(&path, DiskFormat::Raw, false).unwrap();

    let err = fixture.attach(Box::new(backend)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fixture.config_raised(), 0);
}

#[test]
fn attach_rejects_async_zero_capacity_mismatched_ro_and_mismatched_alignment() {
    let mut fixture = Fixture::deferred(false);

    // Async backend (event_source().is_some()).
    let async_backend = FakeBackend {
        disk_info: DiskInfo {
            capacity_sectors: IMAGE_BYTES / SECTOR_SIZE,
            read_only: false,
            discard_sector_alignment: 1,
        },
        state: Arc::new(Mutex::new(FakeState::default())),
    };
    assert_eq!(
        fixture.attach(Box::new(async_backend)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Zero capacity.
    let zero_cap = StubSyncBackend::new(DiskInfo {
        capacity_sectors: 0,
        read_only: false,
        discard_sector_alignment: 1,
    });
    assert_eq!(
        fixture.attach(Box::new(zero_cap)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Mismatched read_only.
    let wrong_ro = StubSyncBackend::new(DiskInfo {
        capacity_sectors: 16,
        read_only: true,
        discard_sector_alignment: 1,
    });
    assert_eq!(
        fixture.attach(Box::new(wrong_ro)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Mismatched discard_sector_alignment.
    let wrong_align = StubSyncBackend::new(DiskInfo {
        capacity_sectors: 16,
        read_only: false,
        discard_sector_alignment: 8,
    });
    assert_eq!(
        fixture.attach(Box::new(wrong_align)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Device remains unbound with no config interrupt raised.
    assert_eq!(fixture.capacity(), 0);
    assert_eq!(fixture.config_raised(), 0);
}

#[test]
fn attach_rejects_non_empty_inflight_with_would_block() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending-unbound");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let backend = UnboundPendingBackend {
        info: DiskInfo {
            capacity_sectors: 0,
            read_only: false,
            discard_sector_alignment: 1,
        },
        state: Arc::clone(&state),
    };
    let mut fixture = Fixture::new(dir, path, Box::new(backend), Some(state));

    // Submit a 0-length IN at sector 0 so it enters the inflight table.
    fixture.header(VIRTIO_BLK_T_IN, 0);
    fixture.chain(&[(HEADER, 16, 0), (STATUS, 1, WRITE)]);
    fixture.kick().unwrap();
    assert_eq!(fixture.fake().pending.len(), 1);

    let replacement = StubSyncBackend::new(DiskInfo {
        capacity_sectors: 16,
        read_only: false,
        discard_sector_alignment: 1,
    });
    let err = fixture.attach(Box::new(replacement)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(fixture.config_raised(), 0);
}

#[test]
fn bound_deferred_disk_propagates_flush_errors_on_quiesce_and_reset() {
    let mut fixture = Fixture::deferred(false);
    let flushes = Arc::new(AtomicUsize::new(0));
    let backend = StubSyncBackend {
        info: DiskInfo {
            capacity_sectors: 16,
            read_only: false,
            discard_sector_alignment: 1,
        },
        flushes: Arc::clone(&flushes),
        flush_error: Some(io::ErrorKind::Other),
    };
    fixture.attach(Box::new(backend)).unwrap();

    assert_eq!(
        fixture.blk.quiesce(),
        Err(DeviceError::Fatal("block flush"))
    );
    assert_eq!(flushes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.blk.reset(), Err(DeviceError::Fatal("block flush")));
    assert_eq!(flushes.load(Ordering::SeqCst), 2);
}

#[test]
fn from_fd_chain_opens_raw_standalone_qcow2_and_multi_layer_chains() {
    let dir = tempdir().unwrap();
    let raw_path = raw_image(dir.path());

    // 1. Pure raw.
    let mut raw_backend =
        ImagoBackend::from_fd_chain(vec![(open_rw(&raw_path), DiskFormat::Raw)], false).unwrap();
    let (status, buf) = submit_read(&mut raw_backend, 0, 512);
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(buf, vec![0xAA; 512]);
    drop(raw_backend);

    // 2. Standalone qcow2.
    let standalone_path = standalone_qcow2(dir.path(), "standalone.qcow2");
    let mut standalone =
        ImagoBackend::from_fd_chain(vec![(open_rw(&standalone_path), DiskFormat::Qcow2)], false)
            .unwrap();
    assert_eq!(
        submit_write(&mut standalone, 0, vec![0x42; 512]),
        VIRTIO_BLK_S_OK
    );
    let (status, buf) = submit_read(&mut standalone, 0, 512);
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(buf, vec![0x42; 512]);
    drop(standalone);

    // 3. Qcow2 -> Raw (2-layer chain). Write to cluster 1 (sector 128, 64 KiB)
    //    so cluster 0 (sector 0) still comes from the raw base.
    const CLUSTER_BYTES: u64 = 64 * 1024;
    let mid_path = qcow2_with_backing(
        dir.path(),
        "mid.qcow2",
        raw_path.file_name().unwrap().to_str().unwrap().to_owned(),
        "raw",
    );
    let raw_before = std::fs::read(&raw_path).unwrap();
    let mut two_layer = ImagoBackend::from_fd_chain(
        vec![
            (open_rw(&mid_path), DiskFormat::Qcow2),
            (open_ro(&raw_path), DiskFormat::Raw),
        ],
        false,
    )
    .unwrap();
    let (status, buf) = submit_read(&mut two_layer, 0, 512);
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(buf, vec![0xAA; 512]);
    assert_eq!(
        submit_write(&mut two_layer, CLUSTER_BYTES, vec![0x5A; 512]),
        VIRTIO_BLK_S_OK
    );
    two_layer.flush().unwrap();
    drop(two_layer);
    assert_eq!(std::fs::read(&raw_path).unwrap(), raw_before);

    // 4. Qcow2 -> Qcow2 -> Raw (3-layer chain) across distinct 64 KiB clusters
    //    (sectors 0, 128, 256).
    let mid_before = std::fs::read(&mid_path).unwrap();
    let top_path = qcow2_with_backing(
        dir.path(),
        "top.qcow2",
        mid_path.file_name().unwrap().to_str().unwrap().to_owned(),
        "qcow2",
    );
    let mut three_layer = ImagoBackend::from_fd_chain(
        vec![
            (open_rw(&top_path), DiskFormat::Qcow2),
            (open_ro(&mid_path), DiskFormat::Qcow2),
            (open_ro(&raw_path), DiskFormat::Raw),
        ],
        false,
    )
    .unwrap();
    // Cluster 0 (sector 0) comes from raw base; cluster 1 (sector 128) comes from mid qcow2.
    let (s0, b0) = submit_read(&mut three_layer, 0, 512);
    assert_eq!(s0, VIRTIO_BLK_S_OK);
    assert_eq!(b0, vec![0xAA; 512]);
    let (s1, b1) = submit_read(&mut three_layer, CLUSTER_BYTES, 512);
    assert_eq!(s1, VIRTIO_BLK_S_OK);
    assert_eq!(b1, vec![0x5A; 512]);
    // Write to cluster 2 (sector 256) lands in top layer only and persists after reopen.
    assert_eq!(
        submit_write(&mut three_layer, 2 * CLUSTER_BYTES, vec![0x99; 512]),
        VIRTIO_BLK_S_OK
    );
    three_layer.flush().unwrap();
    drop(three_layer);
    assert_eq!(std::fs::read(&mid_path).unwrap(), mid_before);
    assert_eq!(std::fs::read(&raw_path).unwrap(), raw_before);

    let mut reopened = ImagoBackend::from_fd_chain(
        vec![
            (open_ro(&top_path), DiskFormat::Qcow2),
            (open_ro(&mid_path), DiskFormat::Qcow2),
            (open_ro(&raw_path), DiskFormat::Raw),
        ],
        true,
    )
    .unwrap();
    let (r0, rb0) = submit_read(&mut reopened, 0, 512);
    assert_eq!(r0, VIRTIO_BLK_S_OK);
    assert_eq!(rb0, vec![0xAA; 512]);
    let (r1, rb1) = submit_read(&mut reopened, CLUSTER_BYTES, 512);
    assert_eq!(r1, VIRTIO_BLK_S_OK);
    assert_eq!(rb1, vec![0x5A; 512]);
    let (r2, rb2) = submit_read(&mut reopened, 2 * CLUSTER_BYTES, 512);
    assert_eq!(r2, VIRTIO_BLK_S_OK);
    assert_eq!(rb2, vec![0x99; 512]);
}

#[test]
fn from_fd_chain_rejects_invalid_chains_permissions_implicit_opens_and_non_files() {
    let dir = tempdir().unwrap();
    let raw_path = raw_image(dir.path());
    let standalone_path = standalone_qcow2(dir.path(), "standalone.qcow2");

    // Empty chain -> InvalidInput.
    let err = ImagoBackend::from_fd_chain(Vec::new(), false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Non-bottom Raw -> InvalidInput.
    let err = ImagoBackend::from_fd_chain(
        vec![
            (open_rw(&raw_path), DiskFormat::Raw),
            (open_ro(&raw_path), DiskFormat::Raw),
        ],
        false,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Missing backing (relative path) -> PermissionDenied.
    let rel_qcow2 = qcow2_with_backing(
        dir.path(),
        "rel.qcow2",
        raw_path.file_name().unwrap().to_str().unwrap().to_owned(),
        "raw",
    );
    let err = ImagoBackend::from_fd_chain(vec![(open_rw(&rel_qcow2), DiskFormat::Qcow2)], false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err:?}");

    // Missing backing (absolute path) -> PermissionDenied.
    let abs_qcow2 = qcow2_with_backing(
        dir.path(),
        "abs.qcow2",
        raw_path.to_str().unwrap().to_owned(),
        "raw",
    );
    let err = ImagoBackend::from_fd_chain(vec![(open_rw(&abs_qcow2), DiskFormat::Qcow2)], false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err:?}");

    // Redundant backing for standalone qcow2 -> InvalidInput.
    let err = ImagoBackend::from_fd_chain(
        vec![
            (open_rw(&standalone_path), DiskFormat::Qcow2),
            (open_ro(&raw_path), DiskFormat::Raw),
        ],
        false,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err:?}");

    // Read-only top rejects writes even when the FD itself was opened O_RDWR.
    let mut ro_backend =
        ImagoBackend::from_fd_chain(vec![(open_rw(&raw_path), DiskFormat::Raw)], true).unwrap();
    assert!(ro_backend.disk_info().read_only);
    assert_eq!(
        submit_write(&mut ro_backend, 0, vec![0x11; 512]),
        VIRTIO_BLK_S_IOERR
    );

    // Writable top opened O_APPEND -> InvalidInput.
    let append_file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(&raw_path)
        .unwrap();
    let err = ImagoBackend::from_fd_chain(vec![(append_file, DiskFormat::Raw)], false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Writable top opened O_RDONLY -> PermissionDenied.
    let err = ImagoBackend::from_fd_chain(vec![(open_ro(&raw_path), DiskFormat::Raw)], false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    // O_WRONLY layer -> PermissionDenied.
    let wo_file = OpenOptions::new().write(true).open(&raw_path).unwrap();
    let err = ImagoBackend::from_fd_chain(vec![(wo_file, DiskFormat::Raw)], true)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    // Backing layer opened O_RDWR -> InvalidInput.
    let err = ImagoBackend::from_fd_chain(
        vec![
            (open_rw(&rel_qcow2), DiskFormat::Qcow2),
            (open_rw(&raw_path), DiskFormat::Raw),
        ],
        false,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Non-regular file (directory FD) -> InvalidInput.
    let dir_fd = File::open(dir.path()).unwrap();
    let err = ImagoBackend::from_fd_chain(vec![(dir_fd, DiskFormat::Raw)], true)
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Linux O_PATH and O_DIRECT FDs -> InvalidInput (without modifying short raw files).
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let path_fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&raw_path)
            .unwrap();
        let err = ImagoBackend::from_fd_chain(vec![(path_fd, DiskFormat::Raw)], true)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        for (name, content) in [
            ("direct-0b.raw", Vec::new()),
            ("direct-512b.raw", vec![0xABu8; 512]),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, &content).unwrap();
            for ro in [true, false] {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_DIRECT)
                    .open(&p)
                {
                    Ok(fd) => {
                        let err = ImagoBackend::from_fd_chain(vec![(fd, DiskFormat::Raw)], ro)
                            .err()
                            .unwrap();
                        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name} ro={ro}");
                        assert_eq!(std::fs::read(&p).unwrap(), content, "{name} modified");
                    }
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                        // tmpfs or filesystem without O_DIRECT support.
                    }
                    Err(e) => panic!("unexpected open error for {name}: {e}"),
                }
            }
        }
    }
}

#[test]
fn from_fd_chain_rejects_implicit_deps_without_modifying_qcow2_header_and_rejects_truncation() {
    let dir = tempdir().unwrap();
    let raw_path = raw_image(dir.path());

    // Missing backing (relative & absolute) with an autoclear bit set must
    // fail with PermissionDenied without modifying a single byte of the file.
    for (name, backing_str) in [
        (
            "rel-autoclear.qcow2",
            raw_path.file_name().unwrap().to_str().unwrap().to_owned(),
        ),
        ("abs-autoclear.qcow2", raw_path.to_str().unwrap().to_owned()),
    ] {
        let path = qcow2_with_backing(dir.path(), name, backing_str, "raw");
        let mut bytes = std::fs::read(&path).unwrap();
        // Set an autoclear feature bit (bytes 88..96) so an unsafe open would clear it.
        bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let err = ImagoBackend::from_fd_chain(vec![(open_rw(&path), DiskFormat::Qcow2)], false)
            .err()
            .unwrap();
        assert_eq!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "{name}: {err:?}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "{name} was modified before rejection"
        );
    }

    // Zero-length backing (backing_file_offset != 0, backing_file_size == 0)
    // with autoclear bit set must fail with PermissionDenied without modifying
    // the file (matches imago-0.2.6 offset-based backing detection).
    {
        let path = qcow2_with_backing(
            dir.path(),
            "zero-len-backing.qcow2",
            "base.raw".into(),
            "raw",
        );
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[16..20].copy_from_slice(&0u32.to_be_bytes());
        bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let err = ImagoBackend::from_fd_chain(vec![(open_rw(&path), DiskFormat::Qcow2)], false)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err:?}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "zero-len-backing.qcow2 was modified before rejection"
        );
    }

    // Corrupt bit (incompatible_features bit 1) + autoclear bit must fail with
    // InvalidData without modifying the file.
    {
        let path = standalone_qcow2(dir.path(), "corrupt-autoclear.qcow2");
        let mut bytes = std::fs::read(&path).unwrap();
        let incompat = u64::from_be_bytes(bytes[72..80].try_into().unwrap()) | (1 << 1);
        bytes[72..80].copy_from_slice(&incompat.to_be_bytes());
        bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let err = ImagoBackend::from_fd_chain(vec![(open_rw(&path), DiskFormat::Qcow2)], false)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err:?}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "corrupt-autoclear.qcow2 was modified before rejection"
        );
    }

    // Corrupt + ExternalDataFile bits combined + autoclear bit must prioritize
    // PermissionDenied without modifying the file.
    {
        let path = standalone_qcow2(dir.path(), "corrupt-ext-autoclear.qcow2");
        let mut bytes = std::fs::read(&path).unwrap();
        let incompat = u64::from_be_bytes(bytes[72..80].try_into().unwrap()) | (1 << 1) | (1 << 2);
        bytes[72..80].copy_from_slice(&incompat.to_be_bytes());
        bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let err = ImagoBackend::from_fd_chain(vec![(open_rw(&path), DiskFormat::Qcow2)], false)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err:?}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "corrupt-ext-autoclear.qcow2 was modified before rejection"
        );
    }

    // Real qcow2 images with external data files (relative & absolute paths)
    // and autoclear bit set must fail with PermissionDenied without modifying
    // the file.
    for (name, data_file_name, data_file_ref) in [
        ("ext-rel.qcow2", "ext-rel.raw", "ext-rel.raw".to_owned()),
        (
            "ext-abs.qcow2",
            "ext-abs.raw",
            dir.path().join("ext-abs.raw").to_str().unwrap().to_owned(),
        ),
    ] {
        let qcow_path = dir.path().join(name);
        let data_path = dir.path().join(data_file_name);
        let meta_file =
            ImagoFile::create_open(StorageCreateOptions::new().filename(&qcow_path).size(0))
                .unwrap();
        let data_file =
            ImagoFile::create_open(StorageCreateOptions::new().filename(&data_path).size(0))
                .unwrap();
        Qcow2::<ImagoFile>::create_builder(meta_file)
            .size(IMAGE_BYTES)
            .data_file(data_file_ref, data_file)
            .create()
            .unwrap();

        let mut bytes = std::fs::read(&qcow_path).unwrap();
        bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
        std::fs::write(&qcow_path, &bytes).unwrap();

        let err =
            ImagoBackend::from_fd_chain(vec![(open_rw(&qcow_path), DiskFormat::Qcow2)], false)
                .err()
                .unwrap();
        assert_eq!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "{name}: {err:?}"
        );
        assert_eq!(
            std::fs::read(&qcow_path).unwrap(),
            bytes,
            "{name} was modified before rejection"
        );
    }

    // Truncated v2/v3 headers built from a real qcow2 image header (valid
    // cluster_bits/size/etc.), plus header_length < 104, header_length > len,
    // and unsupported version -> InvalidData.
    let valid_v3_path = standalone_qcow2(dir.path(), "valid-v3-source.qcow2");
    let valid_v3_bytes = std::fs::read(&valid_v3_path).unwrap();
    let valid_v3_104 = &valid_v3_bytes[..104];

    let mut valid_v2_72 = [0u8; 72];
    valid_v2_72.copy_from_slice(&valid_v3_bytes[..72]);
    valid_v2_72[4..8].copy_from_slice(&2u32.to_be_bytes());

    // Cluster-aligned minimal valid v2/v3 headers (virtual_size == 0,
    // refcount table at cluster 1 inside file_len) pass `inspect_qcow2_header`.
    let make_valid_empty_hdr = |version: u32, bits: u32| {
        let cluster_size = 1u64 << bits;
        let mut hdr = valid_v3_104.to_vec();
        if version == 2 {
            hdr.truncate(72);
        }
        hdr[4..8].copy_from_slice(&version.to_be_bytes());
        hdr[20..24].copy_from_slice(&bits.to_be_bytes());
        hdr[24..32].copy_from_slice(&0u64.to_be_bytes());
        hdr[36..60].fill(0);
        hdr[48..56].copy_from_slice(&cluster_size.to_be_bytes());
        hdr[56..60].copy_from_slice(&1u32.to_be_bytes());
        let len = cluster_size * 2;
        (hdr, len)
    };
    for (name, version, bits) in [
        ("ok-v2-min.qcow2", 2u32, 9u32),
        ("ok-v3-min.qcow2", 3u32, 9u32),
        ("ok-cluster-bits-21.qcow2", 3u32, 21u32),
    ] {
        let (hdr, len) = make_valid_empty_hdr(version, bits);
        let path = dir.path().join(name);
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(len).unwrap();
        std::io::Write::write_all(&mut &f, &hdr).unwrap();
        let info = crate::virtio::blk::imago::inspect_qcow2_header(&open_ro(&path)).unwrap();
        assert!(!info.has_backing);
        assert!(!info.has_external_data_file);
        assert!(!info.has_unsupported_incompat);
    }

    // Valid empty (0-byte virtual size) real qcow2 passes `from_fd_chain`.
    let empty_real_path = dir.path().join("empty-real.qcow2");
    {
        let file = ImagoFile::create_open(
            StorageCreateOptions::new()
                .filename(&empty_real_path)
                .size(0),
        )
        .unwrap();
        Qcow2::<ImagoFile>::create_builder(file)
            .size(0)
            .create()
            .unwrap();
    }
    ImagoBackend::from_fd_chain(vec![(open_ro(&empty_real_path), DiskFormat::Qcow2)], true)
        .unwrap();

    let (base_hdr, base_len) = make_valid_empty_hdr(3, 9);
    let write_case = |name: &str, hdr: &[u8], file_len: u64| -> PathBuf {
        let path = dir.path().join(name);
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(file_len).unwrap();
        std::io::Write::write_all(&mut &f, hdr).unwrap();
        path
    };

    let mut bad_ver = base_hdr.clone();
    bad_ver[4..8].copy_from_slice(&4u32.to_be_bytes());

    let mut short_hdr_len = base_hdr.clone();
    short_hdr_len[100..104].copy_from_slice(&100u32.to_be_bytes());

    let mut long_hdr_len = base_hdr.clone();
    long_hdr_len[100..104].copy_from_slice(&(base_len as u32 + 512).to_be_bytes());

    let mut cluster_bits_8 = base_hdr.clone();
    cluster_bits_8[20..24].copy_from_slice(&8u32.to_be_bytes());

    let mut cluster_bits_22 = base_hdr.clone();
    cluster_bits_22[20..24].copy_from_slice(&22u32.to_be_bytes());

    // Non-empty virtual_size with l1_size == 0 or fewer entries than required
    // to cover virtual_size must be rejected.
    let mut nonempty_no_l1 = base_hdr.clone();
    nonempty_no_l1[24..32].copy_from_slice(&IMAGE_BYTES.to_be_bytes());
    nonempty_no_l1[36..48].fill(0);

    // cluster_bits=9 (512B cluster, 64 L2 entries/cluster => 32 KiB per L1
    // entry), virtual_size=1 MiB requires at least 32 L1 entries.
    let mut nonempty_short_l1 = base_hdr.clone();
    nonempty_short_l1[24..32].copy_from_slice(&IMAGE_BYTES.to_be_bytes());
    nonempty_short_l1[36..40].copy_from_slice(&1u32.to_be_bytes());
    nonempty_short_l1[40..48].copy_from_slice(&1024u64.to_be_bytes());

    // Exact minimum L1 entry count (32) passes `inspect_qcow2_header`.
    let mut nonempty_exact_l1 = base_hdr.clone();
    nonempty_exact_l1[24..32].copy_from_slice(&IMAGE_BYTES.to_be_bytes());
    nonempty_exact_l1[36..40].copy_from_slice(&32u32.to_be_bytes());
    nonempty_exact_l1[40..48].copy_from_slice(&1024u64.to_be_bytes());
    {
        let exact_path = write_case("ok-exact-l1.qcow2", &nonempty_exact_l1, 1024 + 32 * 8);
        crate::virtio::blk::imago::inspect_qcow2_header(&open_ro(&exact_path)).unwrap();
    }

    // virtual_size == 0 && l1_size == 0 with non-zero unaligned L1 offset must
    // be rejected to match imago-0.2.6 metadata.rs alignment checks.
    let mut empty_l1_unaligned = base_hdr.clone();
    empty_l1_unaligned[36..40].copy_from_slice(&0u32.to_be_bytes());
    empty_l1_unaligned[40..48].copy_from_slice(&(1024u64 + 8).to_be_bytes());

    // Missing refcount table must be rejected even when virtual_size == 0.
    let mut missing_rt = base_hdr.clone();
    missing_rt[48..60].fill(0);

    // Cluster-aligned L1 table bounds (with file_len large enough to isolate
    // each failure mode).
    let mut l1_zero_off = base_hdr.clone();
    l1_zero_off[36..40].copy_from_slice(&1u32.to_be_bytes());
    l1_zero_off[40..48].copy_from_slice(&0u64.to_be_bytes());

    let mut l1_unaligned = base_hdr.clone();
    l1_unaligned[36..40].copy_from_slice(&1u32.to_be_bytes());
    l1_unaligned[40..48].copy_from_slice(&(1024u64 + 8).to_be_bytes());

    let mut l1_truncated = base_hdr.clone();
    l1_truncated[36..40].copy_from_slice(&1u32.to_be_bytes());
    l1_truncated[40..48].copy_from_slice(&1024u64.to_be_bytes());

    let mut l1_overflow = base_hdr.clone();
    l1_overflow[36..40].copy_from_slice(&128u32.to_be_bytes());
    l1_overflow[40..48].copy_from_slice(&0xFFFF_FFFF_FFFF_FE00u64.to_be_bytes());

    // Cluster-aligned refcount table bounds (with file_len large enough to
    // isolate each failure mode).
    let mut rt_zero_off = base_hdr.clone();
    rt_zero_off[48..56].copy_from_slice(&0u64.to_be_bytes());
    rt_zero_off[56..60].copy_from_slice(&1u32.to_be_bytes());

    let mut rt_unaligned = base_hdr.clone();
    rt_unaligned[48..56].copy_from_slice(&(512u64 + 8).to_be_bytes());
    rt_unaligned[56..60].copy_from_slice(&1u32.to_be_bytes());

    let mut rt_truncated = base_hdr.clone();
    rt_truncated[48..56].copy_from_slice(&512u64.to_be_bytes());
    rt_truncated[56..60].copy_from_slice(&1u32.to_be_bytes());

    let mut rt_overflow = base_hdr.clone();
    rt_overflow[48..56].copy_from_slice(&0xFFFF_FFFF_FFFF_FE00u64.to_be_bytes());
    rt_overflow[56..60].copy_from_slice(&1u32.to_be_bytes());

    for (name, payload, len, expected_msg) in [
        (
            "v2-71.qcow2",
            &valid_v2_72[..71],
            71,
            "truncated qcow2 header",
        ),
        (
            "v2-72-trunc-tables.qcow2",
            valid_v2_72.as_slice(),
            72,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "v3-79.qcow2",
            &valid_v3_104[..79],
            79,
            "truncated qcow2 v3 header",
        ),
        (
            "v3-80.qcow2",
            &valid_v3_104[..80],
            80,
            "truncated qcow2 v3 header",
        ),
        (
            "v3-103.qcow2",
            &valid_v3_104[..103],
            103,
            "truncated qcow2 v3 header",
        ),
        (
            "v3-104-trunc-tables.qcow2",
            valid_v3_104,
            104,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "bad-ver.qcow2",
            bad_ver.as_slice(),
            base_len,
            "unsupported qcow2 version",
        ),
        (
            "short-hdr-len.qcow2",
            short_hdr_len.as_slice(),
            base_len,
            "invalid qcow2 v3 header length",
        ),
        (
            "long-hdr-len.qcow2",
            long_hdr_len.as_slice(),
            base_len,
            "invalid qcow2 v3 header length",
        ),
        (
            "cluster-bits-8.qcow2",
            cluster_bits_8.as_slice(),
            base_len,
            "invalid qcow2 cluster_bits",
        ),
        (
            "cluster-bits-22.qcow2",
            cluster_bits_22.as_slice(),
            base_len,
            "invalid qcow2 cluster_bits",
        ),
        (
            "nonempty-no-l1.qcow2",
            nonempty_no_l1.as_slice(),
            base_len,
            "qcow2 L1 table too small",
        ),
        (
            "nonempty-short-l1.qcow2",
            nonempty_short_l1.as_slice(),
            2048,
            "qcow2 L1 table too small",
        ),
        (
            "empty-l1-unaligned.qcow2",
            empty_l1_unaligned.as_slice(),
            2048,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "missing-rt.qcow2",
            missing_rt.as_slice(),
            base_len,
            "missing qcow2 refcount table",
        ),
        (
            "l1-zero-off.qcow2",
            l1_zero_off.as_slice(),
            2048,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "l1-unaligned.qcow2",
            l1_unaligned.as_slice(),
            2048,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "l1-truncated.qcow2",
            l1_truncated.as_slice(),
            1024 + 7,
            "truncated or invalid qcow2 L1 table",
        ),
        (
            "l1-overflow.qcow2",
            l1_overflow.as_slice(),
            2048,
            "qcow2 L1 table offset overflow",
        ),
        (
            "rt-zero-off.qcow2",
            rt_zero_off.as_slice(),
            2048,
            "truncated or invalid qcow2 refcount table",
        ),
        (
            "rt-unaligned.qcow2",
            rt_unaligned.as_slice(),
            2048,
            "truncated or invalid qcow2 refcount table",
        ),
        (
            "rt-truncated.qcow2",
            rt_truncated.as_slice(),
            512 + 511,
            "truncated or invalid qcow2 refcount table",
        ),
        (
            "rt-overflow.qcow2",
            rt_overflow.as_slice(),
            2048,
            "qcow2 refcount table offset overflow",
        ),
    ] {
        let path = write_case(name, payload, len);
        let inspect_err = crate::virtio::blk::imago::inspect_qcow2_header(&open_ro(&path))
            .err()
            .unwrap();
        assert_eq!(
            inspect_err.kind(),
            io::ErrorKind::InvalidData,
            "{name}: {inspect_err:?}"
        );
        assert!(
            inspect_err.to_string().contains(expected_msg),
            "{name}: expected {expected_msg:?}, got {inspect_err:?}"
        );
        let err = ImagoBackend::from_fd_chain(vec![(open_ro(&path), DiskFormat::Qcow2)], true)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{name}: {err:?}");
    }
}

#[test]
fn vm_control_attach_disk_binds_deferred_slot_and_rejects_missing_or_duplicate() {
    let dir = tempdir().unwrap();
    let raw_path = raw_image(dir.path());
    let mut registry = crate::control::ControlRegistry::default();
    let controls = registry.register_disk("container", true, false).unwrap();
    let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
        EventLoop::new().unwrap().sender(),
        false,
    )));

    let mut blk = VirtioBlk::new(
        "container".into(),
        Box::new(DeferredBackend::new(false)),
        controls,
    );
    let features = blk.spec().features;
    blk.set_features(features).unwrap();

    let leaked: &'static GuestMemoryMmap = Box::leak(Box::new(
        GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap(),
    ));
    let memory = Arc::new(leaked.clone());
    let mock = MockSplitQueue::new(leaked, QUEUE_MAX);
    let interrupt = Arc::new(TestInterrupt::default());
    let registrar = Arc::new(TestRegistrar::default());
    let mut queue = Queue::new(QUEUE_MAX).unwrap();
    queue.try_set_size(QUEUE_MAX).unwrap();
    queue
        .try_set_desc_table_address(mock.desc_table_addr())
        .unwrap();
    queue.try_set_avail_ring_address(mock.avail_addr()).unwrap();
    queue
        .try_set_used_ring_address(GuestAddress(USED_RING))
        .unwrap();
    queue.set_ready(true);
    let queues = VirtQueues::prepare(
        vec![queue],
        QUEUE_MAXIMUM,
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    blk.activate(ActivationContext {
        memory: Arc::clone(&memory).into(),
        queues,
        interrupt: Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>,
        events: Arc::clone(&registrar) as Arc<dyn EventRegistrar>,
        waker: Arc::new(|| {}),
        sender: EventLoop::new().unwrap().sender(),
    })
    .unwrap();
    let control_id = SourceId(registrar.registered.load(Ordering::SeqCst) as u32 - 1);

    // Missing block_id returns InvalidInput synchronously.
    assert_eq!(
        control
            .attach_disk(
                "missing",
                vec![(open_rw(&raw_path), DiskFormat::Raw)],
                false,
                Duration::from_secs(1),
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );

    // Valid attach_disk binds the slot and raises a config interrupt.
    let c = control.clone();
    let p = raw_path.clone();
    let caller = thread::spawn(move || {
        c.attach_disk(
            "container",
            vec![(open_rw(&p), DiskFormat::Raw)],
            false,
            Duration::from_secs(5),
        )
    });
    while !caller.is_finished() {
        blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(caller.join().unwrap().unwrap(), IMAGE_BYTES);
    assert_eq!(interrupt.config_raised.load(Ordering::SeqCst), 1);

    // Duplicate attach_disk returns AlreadyExists.
    let c = control.clone();
    let p = raw_path.clone();
    let caller = thread::spawn(move || {
        c.attach_disk(
            "container",
            vec![(open_rw(&p), DiskFormat::Raw)],
            false,
            Duration::from_secs(5),
        )
    });
    while !caller.is_finished() {
        blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        caller.join().unwrap().unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
}

#[test]
fn vm_control_attach_disk_lease_prevents_concurrent_open_header_clobber_and_releases_on_error() {
    let dir = tempdir().unwrap();
    let qcow_path = standalone_qcow2(dir.path(), "autoclear.qcow2");
    let mut orig_bytes = std::fs::read(&qcow_path).unwrap();
    orig_bytes[88..96].copy_from_slice(&1u64.to_be_bytes());
    std::fs::write(&qcow_path, &orig_bytes).unwrap();

    // Helper: create an activated VirtioBlk with an unbound deferred slot.
    let make_slot = |backend: Box<dyn DiskBackend>, deferred: bool, read_only: bool| {
        let mut registry = crate::control::ControlRegistry::default();
        let controls = registry
            .register_disk("container", deferred, read_only)
            .unwrap();
        let control = registry.finish(Arc::new(crate::lifecycle::Lifecycle::new(
            EventLoop::new().unwrap().sender(),
            false,
        )));
        let mut blk = VirtioBlk::new("container".into(), backend, controls);
        let features = blk.spec().features;
        blk.set_features(features).unwrap();
        let leaked: &'static GuestMemoryMmap = Box::leak(Box::new(
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY_BYTES)]).unwrap(),
        ));
        let memory = Arc::new(leaked.clone());
        let mock = MockSplitQueue::new(leaked, QUEUE_MAX);
        let interrupt = Arc::new(TestInterrupt::default());
        let registrar = Arc::new(TestRegistrar::default());
        let mut queue = Queue::new(QUEUE_MAX).unwrap();
        queue.try_set_size(QUEUE_MAX).unwrap();
        queue
            .try_set_desc_table_address(mock.desc_table_addr())
            .unwrap();
        queue.try_set_avail_ring_address(mock.avail_addr()).unwrap();
        queue
            .try_set_used_ring_address(GuestAddress(USED_RING))
            .unwrap();
        queue.set_ready(true);
        let queues = VirtQueues::prepare(
            vec![queue],
            QUEUE_MAXIMUM,
            false,
            false,
            Arc::clone(&memory).into(),
        )
        .unwrap();
        blk.activate(ActivationContext {
            memory: Arc::clone(&memory).into(),
            queues,
            interrupt: Arc::clone(&interrupt) as Arc<dyn VirtioInterrupt>,
            events: Arc::clone(&registrar) as Arc<dyn EventRegistrar>,
            waker: Arc::new(|| {}),
            sender: EventLoop::new().unwrap().sender(),
        })
        .unwrap();
        let control_id = SourceId(registrar.registered.load(Ordering::SeqCst) as u32 - 1);
        (blk, control, control_id, interrupt)
    };

    // 1. Paused/blocked worker: first attach times out holding the lease,
    //    second concurrent attach returns WouldBlock without touching the
    //    autoclear bits or queueing a second request.
    {
        let (mut blk, control, control_id, _interrupt) =
            make_slot(Box::new(DeferredBackend::new(false)), true, false);
        let raw_path = raw_image(dir.path());
        assert_eq!(
            control
                .attach_disk(
                    "container",
                    vec![(open_rw(&raw_path), DiskFormat::Raw)],
                    false,
                    Duration::from_millis(20),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );

        let err = control
            .attach_disk(
                "container",
                vec![(open_rw(&qcow_path), DiskFormat::Qcow2)],
                false,
                Duration::from_millis(20),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            std::fs::read(&qcow_path).unwrap(),
            orig_bytes,
            "concurrent attach modified qcow2 autoclear bits"
        );

        // Drain the queued first attach so it commits BOUND.
        blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
        assert_eq!(
            control
                .attach_disk(
                    "container",
                    vec![(open_rw(&qcow_path), DiskFormat::Qcow2)],
                    false,
                    Duration::from_millis(20),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            std::fs::read(&qcow_path).unwrap(),
            orig_bytes,
            "already-bound attach modified qcow2 autoclear bits"
        );
    }

    // 2. Non-deferred already-bound disk rejects attach with AlreadyExists
    //    without clearing autoclear bits.
    {
        let raw_path = raw_image(dir.path());
        let bound_backend = ImagoBackend::open(&raw_path, DiskFormat::Raw, false).unwrap();
        let (_blk, control, _control_id, _interrupt) =
            make_slot(Box::new(bound_backend), false, false);
        assert_eq!(
            control
                .attach_disk(
                    "container",
                    vec![(open_rw(&qcow_path), DiskFormat::Qcow2)],
                    false,
                    Duration::from_millis(20),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            std::fs::read(&qcow_path).unwrap(),
            orig_bytes,
            "non-deferred attach modified qcow2 autoclear bits"
        );
    }

    // 3. read_only mismatch on an unbound slot rejects with InvalidInput before
    //    opening imago, without clearing autoclear bits, and leaves slot usable.
    {
        let (mut blk, control, control_id, _interrupt) =
            make_slot(Box::new(DeferredBackend::new(true)), true, true);
        assert_eq!(
            control
                .attach_disk(
                    "container",
                    vec![(open_rw(&qcow_path), DiskFormat::Qcow2)],
                    false,
                    Duration::from_millis(20),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            std::fs::read(&qcow_path).unwrap(),
            orig_bytes,
            "read_only mismatch modified qcow2 autoclear bits"
        );

        let c = control.clone();
        let p = qcow_path.clone();
        let caller = thread::spawn(move || {
            c.attach_disk(
                "container",
                vec![(open_ro(&p), DiskFormat::Qcow2)],
                true,
                Duration::from_secs(5),
            )
        });
        while !caller.is_finished() {
            blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(caller.join().unwrap().unwrap(), IMAGE_BYTES);
    }

    // 4. Failed attach (rejected by worker for zero capacity) releases the
    //    lease before replying so an immediate retry never sees WouldBlock.
    {
        let (mut blk, control, control_id, _interrupt) =
            make_slot(Box::new(DeferredBackend::new(false)), true, false);
        let empty_raw = dir.path().join("empty.raw");
        std::fs::File::create(&empty_raw).unwrap();

        let c = control.clone();
        let p = empty_raw.clone();
        let caller = thread::spawn(move || {
            c.attach_disk(
                "container",
                vec![(open_rw(&p), DiskFormat::Raw)],
                false,
                Duration::from_secs(5),
            )
        });
        while !caller.is_finished() {
            blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            caller.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Immediately retry without waiting: lease is already released.
        let raw_path = raw_image(dir.path());
        let c = control.clone();
        let p = raw_path.clone();
        let caller = thread::spawn(move || {
            c.attach_disk(
                "container",
                vec![(open_rw(&p), DiskFormat::Raw)],
                false,
                Duration::from_secs(5),
            )
        });
        while !caller.is_finished() {
            blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(caller.join().unwrap().unwrap(), IMAGE_BYTES);
    }

    // 5. Dropping a queued attach request when the device is destroyed
    //    releases the lease; consecutive attaches both fail with BrokenPipe.
    {
        let (blk, control, _control_id, _interrupt) =
            make_slot(Box::new(DeferredBackend::new(false)), true, false);
        let raw_path = raw_image(dir.path());
        assert_eq!(
            control
                .attach_disk(
                    "container",
                    vec![(open_rw(&raw_path), DiskFormat::Raw)],
                    false,
                    Duration::from_millis(20),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(blk);
        for attempt in 0..2 {
            assert_eq!(
                control
                    .attach_disk(
                        "container",
                        vec![(open_rw(&raw_path), DiskFormat::Raw)],
                        false,
                        Duration::from_millis(20),
                    )
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::BrokenPipe,
                "attempt {attempt}"
            );
        }
    }

    // 6. Preflight passes and lease is acquired, then imago open fails (bad
    //    refcount_order=7); lease releases so a subsequent valid attach works.
    {
        let (mut blk, control, control_id, _interrupt) =
            make_slot(Box::new(DeferredBackend::new(false)), true, false);
        let mut bad_open_hdr = orig_bytes[..104].to_vec();
        bad_open_hdr[20..24].copy_from_slice(&9u32.to_be_bytes());
        bad_open_hdr[24..32].copy_from_slice(&0u64.to_be_bytes());
        bad_open_hdr[36..60].fill(0);
        bad_open_hdr[48..56].copy_from_slice(&512u64.to_be_bytes());
        bad_open_hdr[56..60].copy_from_slice(&1u32.to_be_bytes());
        bad_open_hdr[88..96].fill(0);
        bad_open_hdr[96..100].copy_from_slice(&7u32.to_be_bytes());
        let bad_open_path = dir.path().join("bad-refcount-order.qcow2");
        let f = std::fs::File::create(&bad_open_path).unwrap();
        f.set_len(1024).unwrap();
        std::io::Write::write_all(&mut &f, &bad_open_hdr).unwrap();
        crate::virtio::blk::imago::inspect_qcow2_header(&open_ro(&bad_open_path)).unwrap();

        let err = control
            .attach_disk(
                "container",
                vec![(open_rw(&bad_open_path), DiskFormat::Qcow2)],
                false,
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err:?}");

        let raw_path = raw_image(dir.path());
        let c = control.clone();
        let p = raw_path.clone();
        let caller = thread::spawn(move || {
            c.attach_disk(
                "container",
                vec![(open_rw(&p), DiskFormat::Raw)],
                false,
                Duration::from_secs(5),
            )
        });
        while !caller.is_finished() {
            blk.on_event(DeviceEvent::BackendReady(control_id)).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(caller.join().unwrap().unwrap(), IMAGE_BYTES);
    }

    // 7. Doorbell write failure after enqueueing cancels the payload, releases
    //    the lease immediately, and leaves no active payload for the worker.
    {
        let (sender, mut controls) = control::channel(true, false).unwrap();
        sender.close_bell().unwrap();
        let lease = sender.acquire_attach_lease(false).unwrap();
        let backend = StubSyncBackend::new(DiskInfo {
            capacity_sectors: 16,
            read_only: false,
            discard_sector_alignment: 1,
        });
        let err = sender
            .attach_with_lease(Box::new(backend), lease, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err:?}");

        // Slot must be back in UNBOUND immediately.
        let _retry_lease = sender.acquire_attach_lease(false).unwrap();
        let mut taken = controls.take();
        assert_eq!(taken.len(), 1);
        match taken.pop().unwrap() {
            crate::virtio::blk::control::BlockControlRequest::Attach { payload, .. } => {
                assert!(payload.lock().unwrap().is_none());
            }
            _ => panic!("expected Attach request"),
        }
    }

    // 8. When the worker already claimed the payload before ring_bell() fails,
    //    the caller returns the worker's actual reply instead of the wake error.
    {
        let (sender, mut controls) = control::channel(true, false).unwrap();
        sender.close_bell().unwrap();
        let lease = sender.acquire_attach_lease(false).unwrap();
        let backend = StubSyncBackend::new(DiskInfo {
            capacity_sectors: IMAGE_BYTES / SECTOR_SIZE,
            read_only: false,
            discard_sector_alignment: 1,
        });
        let result = sender.attach_with_lease_after_enqueue(
            Box::new(backend),
            lease,
            Duration::from_secs(1),
            || {
                let mut taken = controls.take();
                assert_eq!(taken.len(), 1);
                match taken.pop().unwrap() {
                    crate::virtio::blk::control::BlockControlRequest::Attach { payload, reply } => {
                        let (_backend, lease) = payload.lock().unwrap().take().unwrap();
                        lease.commit_bound();
                        reply.try_send(Ok(IMAGE_BYTES)).unwrap();
                    }
                    _ => panic!("expected Attach request"),
                }
            },
        );
        assert_eq!(result.unwrap(), IMAGE_BYTES);
        assert_eq!(
            sender.acquire_attach_lease(false).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
