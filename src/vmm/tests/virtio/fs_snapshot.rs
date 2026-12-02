// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Smoke tests for virtio-fs freeze, save, restore and state validation.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
};

use virtio_queue::{Queue, QueueState, QueueT, desc::split::Descriptor};
use vm_memory::{ByteValued, Bytes, GuestAddress};

use crate::{
    events::EventLoop,
    memory::GuestMemoryMmap,
    virtio::{
        ActivationContext, DeviceError, DeviceEvent, DeviceSnapshot, EventError, EventRegistrar,
        EventSource, RestoreContext, SnapshotError, SourceId, VirtioDevice, VirtioInterrupt,
        fs::{
            AggregateFs, ExportPhase, RestoreExport, Share,
            device::Fs,
            fuse::*,
            insert_aggregate,
            linux::passthrough,
            lookup_aggregate, remove_aggregate,
            state::{
                self, ExportState, FileHandle, FsState, HandleState, IdentityState, NodeLocation,
                NodeState,
            },
        },
        queue::VirtQueues,
    },
};

const SIZE: u16 = 1024;
const DESC: [u64; 2] = [0x1000, 0xb000];
const AVAIL: [u64; 2] = [0x5000, 0xf000];
const USED: [u64; 2] = [0x6000, 0x10000];
const REQUEST: u64 = 0x20000;
const RESPONSE: u64 = 0x21000;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Directory {
    path: PathBuf,
    tag: String,
}
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "boxlite-fs-snapshot-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        let tag = path.file_name().unwrap().to_str().unwrap().to_owned();
        Self { path, tag }
    }
    fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, contents).unwrap();
        path
    }
    fn share(&self, name: &str, read_only: bool) -> Share {
        Share {
            name: name.into(),
            path: self.path.clone(),
            read_only,
        }
    }
    fn export(&self, name: &str, read_only: bool) -> RestoreExport {
        export(name, &self.path, read_only)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}

fn export(name: &str, path: &Path, read_only: bool) -> RestoreExport {
    RestoreExport {
        name: name.into(),
        directory: File::open(path).unwrap(),
        read_only,
    }
}

#[derive(Default)]
struct Interrupt(AtomicU8);
impl VirtioInterrupt for Interrupt {
    fn raise(&self) {
        self.0.fetch_or(1, Ordering::SeqCst);
    }
    fn interrupt_status(&self) -> u8 {
        self.0.load(Ordering::SeqCst)
    }
    fn ack_interrupt(&self, bits: u8) {
        self.0.fetch_and(!bits, Ordering::SeqCst);
    }
    fn config_generation(&self) -> u8 {
        0
    }
    fn raise_config(&self) {
        self.0.fetch_or(2, Ordering::SeqCst);
    }
    fn device_status(&self) -> u8 {
        0
    }
    fn set_device_status(&self, _: u8) {}
    fn set_needs_reset(&self) {
        panic!("direct device tests do not invoke the worker's status path")
    }
}
struct Registrar;
impl EventRegistrar for Registrar {
    fn register(&self, _: Box<dyn EventSource>) -> Result<SourceId, EventError> {
        panic!("synchronous fs must not register backend sources")
    }
    fn deregister(&self, _: SourceId) {
        panic!("no fs backend sources exist")
    }
}

struct Guest {
    device: Fs,
    memory: Arc<GuestMemoryMmap>,
    available: [u16; 2],
    used: [u16; 2],
    unique: u64,
    interrupt: Arc<Interrupt>,
}
impl Guest {
    fn new(tag: &str, shares: Vec<Share>) -> Self {
        let mut guest = Self::inactive(tag, shares, Vec::new());
        guest.activate();
        guest
    }
    /// A device that was never activated, either serving `shares` or holding
    /// the `directories` a saved session restores into.
    fn inactive(tag: &str, shares: Vec<Share>, directories: Vec<RestoreExport>) -> Self {
        Self {
            device: if directories.is_empty() {
                Fs::new(tag, shares)
            } else {
                Fs::restoring(tag, directories)
            }
            .unwrap(),
            memory: Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x30000)]).unwrap()),
            available: [0; 2],
            used: [0; 2],
            unique: 0,
            interrupt: Arc::new(Interrupt::default()),
        }
    }
    fn restore_context(&self) -> RestoreContext {
        RestoreContext {
            memory: Arc::clone(&self.memory).into(),
            interrupt: self.interrupt.clone(),
            events: Arc::new(Registrar),
            waker: Arc::new(|| {}),
            sender: EventLoop::new().unwrap().sender(),
            event_idx: false,
            indirect: false,
        }
    }
    fn restore(
        source: &Self,
        tag: &str,
        snapshot: DeviceSnapshot,
        exports: Vec<RestoreExport>,
    ) -> Result<Self, DeviceError> {
        let mut guest = Self::inactive(tag, Vec::new(), exports);
        guest.available = source.available;
        guest.used = source.used;
        guest.unique = source.unique;
        // Restore the ring headers as part of guest RAM, without resetting cursors.
        for index in 0..2 {
            guest
                .memory
                .write_obj(
                    guest.available[index].to_le(),
                    GuestAddress(AVAIL[index] + 2),
                )
                .unwrap();
            guest
                .memory
                .write_obj(guest.used[index].to_le(), GuestAddress(USED[index] + 2))
                .unwrap();
        }
        guest
            .device
            .restore_state(snapshot, guest.restore_context())?;
        Ok(guest)
    }
    fn activate(&mut self) {
        self.available = [0; 2];
        self.used = [0; 2];
        let queues = (0..2)
            .map(|index| {
                let mut queue = Queue::new(SIZE).unwrap();
                queue.try_set_size(SIZE).unwrap();
                queue
                    .try_set_desc_table_address(GuestAddress(DESC[index]))
                    .unwrap();
                queue
                    .try_set_avail_ring_address(GuestAddress(AVAIL[index]))
                    .unwrap();
                queue
                    .try_set_used_ring_address(GuestAddress(USED[index]))
                    .unwrap();
                queue.set_ready(true);
                queue
            })
            .collect();
        self.device
            .activate(ActivationContext {
                memory: Arc::clone(&self.memory).into(),
                queues: VirtQueues::prepare(
                    queues,
                    &[SIZE, SIZE],
                    false,
                    false,
                    Arc::clone(&self.memory).into(),
                )
                .unwrap(),
                interrupt: self.interrupt.clone(),
                events: Arc::new(Registrar),
                waker: Arc::new(|| {}),
                sender: EventLoop::new().unwrap().sender(),
            })
            .unwrap();
    }
    fn call(&mut self, opcode: Opcode, node: u64, body: &[u8]) -> (i32, Vec<u8>) {
        self.unique += 1;
        let header = InHeader {
            len: (size_of::<InHeader>() + body.len()) as u32,
            opcode: opcode as u32,
            unique: self.unique,
            nodeid: node,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            ..Default::default()
        };
        let mut input = header.as_slice().to_vec();
        input.extend_from_slice(body);
        self.memory
            .write_slice(&input, GuestAddress(REQUEST))
            .unwrap();
        self.memory
            .write_obj(
                Descriptor::new(REQUEST, input.len() as u32, 1, 1),
                GuestAddress(DESC[1]),
            )
            .unwrap();
        self.memory
            .write_obj(
                Descriptor::new(RESPONSE, 8192, 2, 0),
                GuestAddress(DESC[1] + 16),
            )
            .unwrap();
        let slot = self.available[1] % SIZE;
        self.memory
            .write_obj(0u16, GuestAddress(AVAIL[1] + 4 + u64::from(slot) * 2))
            .unwrap();
        self.available[1] = self.available[1].wrapping_add(1);
        self.memory
            .write_obj(self.available[1].to_le(), GuestAddress(AVAIL[1] + 2))
            .unwrap();
        self.device.on_event(DeviceEvent::QueueKick(1)).unwrap();

        let used = u16::from_le(self.memory.read_obj(GuestAddress(USED[1] + 2)).unwrap());
        assert_eq!(used, self.used[1].wrapping_add(1));
        let slot = u64::from(self.used[1] % SIZE);
        let len = u32::from_le(
            self.memory
                .read_obj(GuestAddress(USED[1] + 8 + slot * 8))
                .unwrap(),
        );
        self.used[1] = used;
        let mut response = vec![0; len as usize];
        self.memory
            .read_slice(&mut response, GuestAddress(RESPONSE))
            .unwrap();
        if response.is_empty() {
            return (0, Vec::new());
        }
        let header = obj::<OutHeader>(&response);
        assert_eq!(header.unique, self.unique);
        (-header.error, response[size_of::<OutHeader>()..].to_vec())
    }
    fn ok(&mut self, opcode: Opcode, node: u64, body: &[u8]) -> Vec<u8> {
        let (error, reply) = self.call(opcode, node, body);
        assert_eq!(error, 0, "{opcode:?} on node {node} failed");
        reply
    }
    fn init(&mut self) {
        self.ok(
            Opcode::Init,
            0,
            InitInCompat {
                major: 7,
                minor: 41,
                max_readahead: 4096,
                flags: 1 << 13,
            }
            .as_slice(),
        );
    }
    fn lookup(&mut self, parent: u64, name: &[u8]) -> EntryOut {
        let mut entry = name.to_vec();
        entry.push(0);
        obj::<EntryOut>(&self.ok(Opcode::Lookup, parent, &entry))
    }
    fn getattr(&mut self, node: u64) -> i32 {
        self.call(Opcode::Getattr, node, GetattrIn::default().as_slice())
            .0
    }
    fn open(&mut self, node: u64, flags: i32) -> u64 {
        obj::<OpenOut>(
            &self.ok(
                Opcode::Open,
                node,
                OpenIn {
                    flags: flags as u32,
                    ..Default::default()
                }
                .as_slice(),
            ),
        )
        .fh
    }
    fn read(&mut self, node: u64, fh: u64) -> Result<Vec<u8>, i32> {
        let (error, reply) = self.call(
            Opcode::Read,
            node,
            ReadIn {
                fh,
                size: 4096,
                ..Default::default()
            }
            .as_slice(),
        );
        if error == 0 { Ok(reply) } else { Err(error) }
    }
    fn write(&mut self, node: u64, fh: u64, offset: u64, bytes: &[u8]) -> usize {
        let mut body = WriteIn {
            fh,
            offset,
            size: bytes.len() as u32,
            ..Default::default()
        }
        .as_slice()
        .to_vec();
        body.extend_from_slice(bytes);
        obj::<WriteOut>(&self.ok(Opcode::Write, node, &body)).size as usize
    }
    fn forget(&mut self, node: u64, lookups: u64) {
        self.call(
            Opcode::Forget,
            node,
            ForgetIn { nlookup: lookups }.as_slice(),
        );
    }
    fn release(&mut self, node: u64, fh: u64) {
        self.ok(
            Opcode::Release,
            node,
            ReleaseIn {
                fh,
                ..Default::default()
            }
            .as_slice(),
        );
    }

    fn opendir(&mut self, node: u64) -> u64 {
        obj::<OpenOut>(&self.ok(Opcode::Opendir, node, OpenIn::default().as_slice())).fh
    }
    fn readdir(&mut self, node: u64, fh: u64, offset: u64) -> Result<Vec<u8>, i32> {
        let (error, reply) = self.call(
            Opcode::Readdir,
            node,
            ReadIn {
                fh,
                offset,
                size: 4096,
                ..Default::default()
            }
            .as_slice(),
        );
        if error == 0 { Ok(reply) } else { Err(error) }
    }
    fn save(&mut self) -> DeviceSnapshot {
        self.device.quiesce().unwrap();
        let snapshot = self.device.save_state();
        self.device.resume().unwrap();
        snapshot.unwrap()
    }
}

fn obj<T: ByteValued>(bytes: &[u8]) -> T {
    assert!(bytes.len() >= size_of::<T>());
    unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) }
}

fn consistent() -> FsState {
    FsState {
        tag: "boxlite".into(),
        fuse_initialized: true,
        fuse_options: 1 << 13,
        fuse_version: (KERNEL_VERSION, KERNEL_MINOR_VERSION),
        exports: vec![ExportState {
            root: 2,
            identity: 2,
            name: "data".into(),
            read_only: false,
            next_inode: 3,
            next_handle: 2,
        }],
        nodes: vec![
            NodeState {
                node: 2,
                identity: 2,
                export_root: 2,
                lookups: 1,
                local: 1,
                location: NodeLocation::Path(Vec::new()),
                dev: 7,
                ino: 100,
                handle: Some(FileHandle {
                    handle_type: 1,
                    handle: vec![1, 2],
                }),
            },
            NodeState {
                node: 3,
                identity: 3,
                export_root: 2,
                lookups: 0,
                local: 2,
                location: NodeLocation::Path(vec![b"file".to_vec()]),
                dev: 7,
                ino: 101,
                handle: Some(FileHandle {
                    handle_type: 1,
                    handle: vec![3, 4],
                }),
            },
        ],
        handles: vec![HandleState {
            fh: 1,
            node: 3,
            local: 1,
            flags: libc::O_RDONLY as u32,
            directory: false,
        }],
        identities: Vec::new(),
        next_node: 4,
        next_identity: 4,
        next_handle: 2,
    }
}

#[test]
fn snapshot_state_codec_validates_invariants() {
    let saved = consistent();
    // The codec carries both slots; the device validates their queue geometry.
    let wrap = |session: &FsState, queues: Vec<state::QueueSnapshot>| state::FsSnapshot {
        session: session.clone(),
        queues,
    };
    let queues = |session: &FsState| {
        wrap(
            session,
            vec![state::QueueSnapshot::from(QueueState::default()); 2],
        )
    };
    let unchecked = |snapshot: &state::FsSnapshot| DeviceSnapshot {
        format: state::FORMAT,
        version: state::VERSION,
        payload: postcard::to_allocvec(snapshot).unwrap(),
    };
    let refuse = |session: &FsState| {
        assert!(matches!(
            state::decode(&unchecked(&queues(session)), "boxlite"),
            Err(SnapshotError::Refused(_))
        ));
    };

    let encoded = state::encode(&queues(&saved)).unwrap();
    assert_eq!(state::decode(&encoded, "boxlite").unwrap().session, saved);
    // The queue count is part of the envelope, whatever the session holds.
    assert!(matches!(
        state::decode(&unchecked(&wrap(&saved, Vec::new())), "boxlite"),
        Err(SnapshotError::Refused(_))
    ));

    let mut bad = saved.clone();
    bad.tag = "other".into();
    refuse(&bad);

    let mut bad = saved.clone();
    bad.nodes[1].location = NodeLocation::Path(vec![b"..".to_vec()]);
    refuse(&bad);

    let mut bad = saved.clone();
    bad.next_node = 3;
    refuse(&bad);

    let mut bad = saved.clone();
    bad.nodes[1].location = NodeLocation::Path(vec![Vec::new(); state::MAX_PATH_BYTES + 1]);
    refuse(&bad);

    let identity = |export_root, dev, ino, identity| IdentityState {
        export_root,
        dev,
        ino,
        mount_id: 3,
        identity,
    };
    // A visible number the guest has seen travels with the state and comes back unchanged.
    let mut seen = saved.clone();
    seen.identities = vec![identity(2, 7, 102, 4)];
    seen.next_identity = 5;
    assert_eq!(
        state::decode(&unchecked(&queues(&seen)), "boxlite")
            .unwrap()
            .session,
        seen
    );

    let mut bad = seen.clone();
    bad.identities = vec![identity(9, 7, 102, 4)];
    refuse(&bad);

    let mut bad = seen.clone();
    bad.identities = vec![identity(2, 7, 102, 1)];
    refuse(&bad);

    let mut bad = seen.clone();
    bad.identities = vec![identity(2, 7, 102, 4), identity(2, 7, 102, 5)];
    bad.next_identity = 6;
    refuse(&bad);

    let mut bad = seen.clone();
    bad.identities = vec![identity(2, 7, 102, 4), identity(2, 7, 103, 4)];
    refuse(&bad);

    // A node's host inode and its visible number belong together.
    let mut bad = seen.clone();
    bad.identities = vec![identity(2, 7, 101, 4)];
    refuse(&bad);
    let mut bad = seen.clone();
    bad.identities = vec![identity(2, 7, 102, 3)];
    refuse(&bad);
}

#[test]
fn snapshot_save_restore_preserves_handles_and_marks_replaced_node_stale() {
    let directory = Directory::new();
    let replaced = directory.file("replaced", b"old");
    directory.file("kept", b"hello");

    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let root = guest.lookup(ROOT_ID, b"data").nodeid;
    let kept = guest.lookup(root, b"kept");
    let kept_fh = guest.open(kept.nodeid, libc::O_RDWR);
    let old = guest.lookup(root, b"replaced").nodeid;
    let old_fh = guest.open(old, libc::O_RDONLY);

    let snapshot = guest.save();
    fs::remove_file(&replaced).unwrap();
    fs::write(&replaced, b"new").unwrap();

    let mut restored = Guest::restore(
        &guest,
        &directory.tag,
        snapshot,
        vec![directory.export("data", false)],
    )
    .unwrap();

    assert_eq!(restored.read(kept.nodeid, kept_fh).unwrap(), b"hello");
    assert_eq!(restored.write(kept.nodeid, kept_fh, 5, b"!"), 1);
    assert_eq!(restored.lookup(root, b"kept").nodeid, kept.nodeid);

    assert_eq!(restored.getattr(old), libc::ESTALE);
    assert_eq!(restored.read(old, old_fh), Err(libc::ESTALE));
    restored.release(old, old_fh);
    restored.forget(old, 1);
    assert_eq!(restored.getattr(old), libc::EBADF);

    let fresh = restored.lookup(root, b"replaced").nodeid;
    assert_ne!(fresh, old);
    let fresh_fh = restored.open(fresh, libc::O_RDONLY);
    assert_eq!(restored.read(fresh, fresh_fh).unwrap(), b"new");
}

#[test]
fn snapshot_freeze_blocks_mount_changes_until_resume_or_session_end() {
    let directory = Directory::new();
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let fs = guest.device.filesystem();

    guest.device.quiesce().unwrap();
    assert_eq!(
        fs.register_fd("late".into(), File::open(&directory.path).unwrap(), false)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EBUSY)
    );
    assert_eq!(
        fs.set_export_phase("data", ExportPhase::Detaching)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EBUSY)
    );
    guest.device.resume().unwrap();
    fs.register_fd("late".into(), File::open(&directory.path).unwrap(), false)
        .unwrap();

    // Ending the session via FUSE_DESTROY also clears the freeze.
    guest.device.quiesce().unwrap();
    assert_eq!(guest.call(Opcode::Destroy, 0, &[]).0, 0);
    guest.init();
    fs.register_fd("after".into(), File::open(&directory.path).unwrap(), false)
        .unwrap();
}

#[test]
fn snapshot_open_beneath_rejects_symlink_escape() {
    let root = Directory::new();
    let outside = Directory::new();
    outside.file("secret", b"outside");
    std::os::unix::fs::symlink(&outside.path, root.path.join("escape")).unwrap();
    let fs = passthrough::PassthroughFs::new(root.path.clone()).unwrap();
    let err = fs
        .open_beneath(&[b"escape".to_vec(), b"secret".to_vec()])
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
}

/// The offset and name of every entry in a READDIR reply.
fn dirents(reply: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut entries = Vec::new();
    let mut rest = reply;
    while rest.len() >= size_of::<Dirent>() {
        let dirent = obj::<Dirent>(rest);
        let name_len = dirent.namelen as usize;
        let name = rest[size_of::<Dirent>()..size_of::<Dirent>() + name_len].to_vec();
        entries.push((dirent.off, name));
        let record = size_of::<Dirent>() + name_len;
        rest = &rest[record.div_ceil(8) * 8..];
    }
    entries
}

/// The names of the entries `dirents` returned.
fn names(entries: &[(u64, Vec<u8>)]) -> Vec<&[u8]> {
    entries.iter().map(|(_, name)| name.as_slice()).collect()
}

#[test]
fn snapshot_restored_directory_handle_restarts_its_enumeration() {
    let directory = Directory::new();
    directory.file("a", b"");
    directory.file("b", b"");
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let root = guest.lookup(ROOT_ID, b"data").nodeid;
    let fh = guest.opendir(root);

    let snapshot = guest.save();
    let mut restored = Guest::restore(
        &guest,
        &directory.tag,
        snapshot,
        vec![directory.export("data", false)],
    )
    .unwrap();

    // The reopened directory has no position for a cookie of the previous host open.
    assert_eq!(restored.readdir(root, fh, 3).unwrap_err(), libc::ESTALE);
    let entries = dirents(&restored.readdir(root, fh, 0).unwrap());
    assert_eq!(names(&entries)[..2], [b".".as_slice(), b".."][..]);
    let mut files = names(&entries)[2..].to_vec();
    files.sort_unstable();
    assert_eq!(files, [b"a".as_slice(), b"b"]);
    // Once restarted, the handle resumes at a cookie it returned.
    let resumed = dirents(&restored.readdir(root, fh, entries[1].0).unwrap());
    let mut files = names(&resumed);
    files.sort_unstable();
    assert_eq!(files, [b"a".as_slice(), b"b"]);
}

#[test]
fn snapshot_restore_keeps_the_registration_of_another_device() {
    let directory = Directory::new();
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let snapshot = guest.save();

    // Another device is published under the same tag while this one is detached.
    let owner = Arc::new(AggregateFs::new(Vec::new()).unwrap());
    insert_aggregate(&directory.tag, owner.clone());
    let mut detached = Guest::inactive(
        &directory.tag,
        Vec::new(),
        vec![directory.export("data", false)],
    );
    detached
        .device
        .restore_state(snapshot, detached.restore_context())
        .unwrap();
    assert!(Arc::ptr_eq(
        &lookup_aggregate(&directory.tag).unwrap(),
        &owner
    ));
    // Dropping the detached device removes only a registration that still points at it.
    drop(detached);
    assert!(Arc::ptr_eq(
        &lookup_aggregate(&directory.tag).unwrap(),
        &owner
    ));
    remove_aggregate(&directory.tag, &owner);
}

#[test]
fn snapshot_restore_keeps_a_frozen_device_frozen_until_resume() {
    let directory = Directory::new();
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let snapshot = guest.save();

    let mut restored = Guest::inactive(
        &directory.tag,
        Vec::new(),
        vec![directory.export("data", false)],
    );
    restored.device.quiesce().unwrap();
    restored
        .device
        .restore_state(snapshot, restored.restore_context())
        .unwrap();
    assert!(restored.device.filesystem().is_frozen());
    restored.device.resume().unwrap();
    assert!(!restored.device.filesystem().is_frozen());
}

#[test]
fn snapshot_save_restore_keeps_the_inode_number_of_a_forgotten_node() {
    let directory = Directory::new();
    directory.file("kept", b"hello");
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let root = guest.lookup(ROOT_ID, b"data").nodeid;
    let first = guest.lookup(root, b"kept");
    guest.forget(first.nodeid, 1);

    let snapshot = guest.save();
    let mut restored = Guest::restore(
        &guest,
        &directory.tag,
        snapshot,
        vec![directory.export("data", false)],
    )
    .unwrap();
    assert_eq!(restored.lookup(root, b"kept").attr.ino, first.attr.ino);
}

#[test]
fn snapshot_restore_refuses_two_directories_for_one_export() {
    let directory = Directory::new();
    let shares = vec![
        directory.share("data", false),
        directory.share("log", false),
    ];
    let mut guest = Guest::new(&directory.tag, shares);
    guest.init();
    let snapshot = guest.save();

    let dirs = vec![
        directory.export("data", false),
        directory.export("data", false),
    ];
    assert!(matches!(
        Guest::restore(&guest, &directory.tag, snapshot, dirs),
        Err(DeviceError::Unsupported("virtio-fs restore_state"))
    ));
}

#[test]
fn snapshot_save_restore_keeps_queue_positions() {
    let directory = Directory::new();
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let root = guest.lookup(ROOT_ID, b"data").nodeid;
    assert_eq!(guest.getattr(root), 0);
    assert_eq!(guest.getattr(root), 0);
    let snapshot = guest.save();
    let mut restored = Guest::restore(
        &guest,
        &directory.tag,
        snapshot,
        vec![directory.export("data", false)],
    )
    .unwrap();
    assert_eq!(restored.getattr(root), 0);
    assert_eq!(restored.used[1], guest.used[1] + 1);
}

#[test]
fn snapshot_saves_an_export_the_guest_has_not_mounted() {
    let directory = Directory::new();
    let late = Directory::new();
    late.file("note", b"late note");
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    let fs = guest.device.filesystem();
    // No mount controller reports the export, so it stays `Preparing`.
    fs.register_fd("late".into(), File::open(&late.path).unwrap(), false)
        .unwrap();
    assert_eq!(fs.export_phase("late").unwrap(), ExportPhase::Preparing);
    let late_root = guest.lookup(ROOT_ID, b"late").nodeid;
    let note = guest.lookup(late_root, b"note").nodeid;

    let snapshot = guest.save();
    let mut restored = Guest::restore(
        &guest,
        &directory.tag,
        snapshot,
        vec![directory.export("data", false), late.export("late", false)],
    )
    .unwrap();
    let fs = restored.device.filesystem();
    assert_eq!(fs.export_phase("late").unwrap(), ExportPhase::Mounted);
    assert_eq!(restored.lookup(late_root, b"note").nodeid, note);
    let fh = restored.open(note, libc::O_RDONLY);
    assert_eq!(restored.read(note, fh).unwrap(), b"late note");
}

#[test]
fn snapshot_still_refuses_a_detaching_export() {
    let directory = Directory::new();
    let mut guest = Guest::new(&directory.tag, vec![directory.share("data", false)]);
    guest.init();
    guest
        .device
        .filesystem()
        .set_export_phase("data", ExportPhase::Detaching)
        .unwrap();

    guest.device.quiesce().unwrap();
    let refused = guest.device.save_state().unwrap_err();
    guest.device.resume().unwrap();
    assert!(matches!(
        refused,
        SnapshotError::Refused(reason) if reason == "export data is Detaching"
    ));
}
