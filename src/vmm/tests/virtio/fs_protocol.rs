// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! FUSE parser and volatile descriptor boundaries, without a VM or /dev/kvm.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use virtio_queue::{DescriptorChain, Queue, QueueOwnedT, QueueT, desc::split::Descriptor};
use vm_memory::{ByteValued, Bytes, GuestAddress, GuestMemoryMmap};

use crate::virtio::fs::{
    aggregate::{AggregateFs, Share},
    descriptor::request_buffers,
    filesystem::FileSystem,
    fuse::*,
    server::{FsError, Server},
};

const INPUT: u64 = 0x4000;
const OUTPUT: u64 = 0x8000;

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "boxlite-fs-protocol-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> File {
        OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(self.0.join("file"))
            .unwrap()
    }
    fn server(&self) -> Server<AggregateFs> {
        Server::new(
            AggregateFs::new(vec![Share {
                name: "shared".into(),
                path: self.0.clone(),
                read_only: false,
            }])
            .unwrap(),
        )
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn memory() -> GuestMemoryMmap {
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x20000)]).unwrap()
}

fn chain<'a>(
    memory: &'a GuestMemoryMmap,
    readable: usize,
    writable: &[usize],
) -> DescriptorChain<&'a GuestMemoryMmap> {
    let mut queue = Queue::new(16).unwrap();
    queue.try_set_size(16).unwrap();
    queue
        .try_set_desc_table_address(GuestAddress(0x1000))
        .unwrap();
    queue
        .try_set_avail_ring_address(GuestAddress(0x2000))
        .unwrap();
    queue
        .try_set_used_ring_address(GuestAddress(0x3000))
        .unwrap();
    queue.set_ready(true);
    memory
        .write_obj(
            Descriptor::new(
                INPUT,
                readable as u32,
                if writable.is_empty() { 0 } else { 1 },
                1,
            ),
            GuestAddress(0x1000),
        )
        .unwrap();
    let mut offset = 0;
    for (index, length) in writable.iter().enumerate() {
        let flags = 2 | if index + 1 < writable.len() { 1 } else { 0 };
        memory
            .write_obj(
                Descriptor::new(OUTPUT + offset, *length as u32, flags, index as u16 + 2),
                GuestAddress(0x1010 + index as u64 * 16),
            )
            .unwrap();
        offset += *length as u64;
    }
    memory.write_obj(0u16, GuestAddress(0x2004)).unwrap();
    memory.write_obj(1u16, GuestAddress(0x2002)).unwrap();
    queue.iter(memory).unwrap().next().unwrap()
}

fn request(opcode: u32, nodeid: u64, body: &[u8]) -> Vec<u8> {
    let mut bytes = InHeader {
        len: (size_of::<InHeader>() + body.len()) as u32,
        opcode,
        unique: 42,
        nodeid,
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    bytes.extend_from_slice(body);
    bytes
}

fn execute<F: FileSystem + Sync>(
    server: &Server<F>,
    request: &[u8],
    writable: &[usize],
) -> (Result<usize, FsError>, Vec<u8>) {
    let memory = memory();
    execute_in(&memory, server, request, writable)
}

fn execute_in<F: FileSystem + Sync>(
    memory: &GuestMemoryMmap,
    server: &Server<F>,
    request: &[u8],
    writable: &[usize],
) -> (Result<usize, FsError>, Vec<u8>) {
    memory.write_slice(request, GuestAddress(INPUT)).unwrap();
    let capacity: usize = writable.iter().sum();
    memory
        .write_slice(&vec![0xa5; capacity], GuestAddress(OUTPUT))
        .unwrap();
    let chain = chain(memory, request.len(), writable);
    let (reader, writer) = request_buffers(memory, chain).unwrap();
    let result = server.handle_message(reader, writer);
    let mut output = vec![0; capacity];
    memory
        .read_slice(&mut output, GuestAddress(OUTPUT))
        .unwrap();
    (result, output)
}

fn object<T: ByteValued>(bytes: &[u8], offset: usize) -> T {
    assert!(bytes.len() >= offset + size_of::<T>());
    // SAFETY: the bounds check covers T, and ByteValued allows all bit patterns.
    unsafe { std::ptr::read_unaligned(bytes[offset..].as_ptr().cast::<T>()) }
}
fn header(bytes: &[u8]) -> OutHeader {
    object(bytes, 0)
}
fn init<F: FileSystem + Sync>(server: &Server<F>) -> InitOut {
    let body = InitInCompat {
        major: KERNEL_VERSION,
        minor: KERNEL_MINOR_VERSION,
        max_readahead: 4096,
        flags: !(1 << 30),
    };
    let (result, bytes) = execute(
        server,
        &request(Opcode::Init as u32, 0, body.as_slice()),
        &[256],
    );
    assert_eq!(
        result.unwrap(),
        size_of::<OutHeader>() + size_of::<InitOut>()
    );
    assert_eq!(header(&bytes).error, 0);
    object(&bytes, size_of::<OutHeader>())
}
fn lookup(server: &Server<AggregateFs>, parent: u64, name: &[u8]) -> EntryOut {
    let (result, bytes) = execute(
        server,
        &request(Opcode::Lookup as u32, parent, name),
        &[256],
    );
    assert!(result.is_ok());
    assert_eq!(header(&bytes).error, 0);
    object(&bytes, size_of::<OutHeader>())
}

#[test]
fn malformed_declared_lengths_and_fixed_bodies_never_open_or_truncate() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"unchanged", 0).unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let open = OpenIn {
        flags: (libc::O_WRONLY | libc::O_TRUNC) as u32,
        ..Default::default()
    };
    let valid = request(Opcode::Open as u32, inode, open.as_slice());
    for declared in [
        0,
        size_of::<InHeader>() - 1,
        size_of::<InHeader>(),
        valid.len() - 1,
        valid.len() + 1,
        (1 << 20) + 0x1001,
    ] {
        let mut malformed = valid.clone();
        malformed[..4].copy_from_slice(&(declared as u32).to_ne_bytes());
        let (result, bytes) = execute(&server, &malformed, &[256]);
        assert_eq!(result.unwrap(), size_of::<OutHeader>());
        assert_eq!(header(&bytes).error, -libc::EINVAL);
        assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"unchanged");
    }
    let mut extra = open.as_slice().to_vec();
    extra.push(0);
    let (_, bytes) = execute(
        &server,
        &request(Opcode::Open as u32, inode, &extra),
        &[256],
    );
    assert_eq!(header(&bytes).error, -libc::EINVAL);
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"unchanged");
}

#[test]
fn write_exact_size_and_short_output_are_checked_before_mutation() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"safe", 0).unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let (_, opened) = execute(
        &server,
        &request(
            Opcode::Open as u32,
            inode,
            OpenIn {
                flags: libc::O_RDWR as u32,
                ..Default::default()
            }
            .as_slice(),
        ),
        &[256],
    );
    let fh = object::<OpenOut>(&opened, size_of::<OutHeader>()).fh;
    for actual in [0, 1, 3] {
        let mut body = WriteIn {
            fh,
            size: 2,
            ..Default::default()
        }
        .as_slice()
        .to_vec();
        body.extend(std::iter::repeat_n(b'X', actual));
        let (_, reply) = execute(
            &server,
            &request(Opcode::Write as u32, inode, &body),
            &[256],
        );
        assert_eq!(header(&reply).error, -libc::EINVAL);
        assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"safe");
    }
    let mut body = WriteIn {
        fh,
        size: 2,
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    body.extend_from_slice(b"XX");
    let frame = request(Opcode::Write as u32, inode, &body);
    for capacity in 0..size_of::<OutHeader>() {
        assert!(matches!(
            execute(&server, &frame, &[capacity]).0,
            Err(FsError::EncodeMessage(_))
        ));
    }
    let (_, reply) = execute(&server, &frame, &[size_of::<OutHeader>()]);
    assert_eq!(header(&reply).error, -libc::ENOMEM);
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"safe");
}

#[test]
fn init_negotiates_only_implemented_flags_rejects_reinit_and_resets() {
    let dir = TempDir::new();
    let server = dir.server();
    let future = InitInCompat {
        major: KERNEL_VERSION + 1,
        minor: 0,
        ..Default::default()
    };
    let (_, reply) = execute(
        &server,
        &request(Opcode::Init as u32, 0, future.as_slice()),
        &[256],
    );
    assert_eq!(header(&reply).error, 0);
    assert_eq!(object::<InitOut>(&reply, 16).major, KERNEL_VERSION);
    let out = init(&server);
    let forbidden =
        (1u64 << 0) | (1 << 15) | (1 << 18) | (1 << 11) | (1 << 32) | (1 << 30) | (1 << 40);
    assert_eq!(out.flags as u64 & forbidden, 0);
    assert_eq!(out.flags2, 0);
    let (_, reply) = execute(
        &server,
        &request(Opcode::Init as u32, 0, future.as_slice()),
        &[256],
    );
    assert_eq!(header(&reply).error, -libc::EPROTO);
    server.reset();
    let (_, reply) = execute(
        &server,
        &request(Opcode::Lookup as u32, ROOT_ID, b"shared\0"),
        &[256],
    );
    assert_eq!(header(&reply).error, -libc::EPROTO);
    init(&server);
    lookup(&server, ROOT_ID, b"shared\0");
}

#[test]
fn extended_init_is_bounded_and_unnegotiated_creation_extensions_fail() {
    let dir = TempDir::new();
    let server = dir.server();
    let base = InitInCompat {
        major: KERNEL_VERSION,
        minor: KERNEL_MINOR_VERSION,
        flags: 1 << 30,
        ..Default::default()
    };
    for size in [0, 1, size_of::<InitInExt>() - 1] {
        let mut body = base.as_slice().to_vec();
        body.resize(body.len() + size, 0);
        let (_, reply) = execute(&server, &request(Opcode::Init as u32, 0, &body), &[256]);
        assert_eq!(header(&reply).error, -libc::EINVAL);
    }
    let mut body = base.as_slice().to_vec();
    body.extend_from_slice(
        InitInExt {
            flags2: u32::MAX,
            ..Default::default()
        }
        .as_slice(),
    );
    let (_, reply) = execute(&server, &request(Opcode::Init as u32, 0, &body), &[256]);
    assert_eq!(header(&reply).error, 0);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    for (size, kind) in [(u32::MAX, 0u32), (8, 32)] {
        let mut body = MkdirIn {
            mode: 0o755,
            umask: 0,
        }
        .as_slice()
        .to_vec();
        body.extend_from_slice(b"no-directory\0");
        body.extend_from_slice(&size.to_ne_bytes());
        body.extend_from_slice(&kind.to_ne_bytes());
        let (_, reply) = execute(&server, &request(Opcode::Mkdir as u32, root, &body), &[256]);
        assert_eq!(header(&reply).error, -libc::EINVAL);
        assert!(!dir.0.join("no-directory").exists());
    }
}

#[test]
fn real_backend_read_and_write_use_disjoint_split_response() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"abcdefgh", 0).unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let (_, opened) = execute(
        &server,
        &request(
            Opcode::Open as u32,
            inode,
            OpenIn {
                flags: libc::O_RDWR as u32,
                ..Default::default()
            }
            .as_slice(),
        ),
        &[256],
    );
    let fh = object::<OpenOut>(&opened, 16).fh;
    let read = request(
        Opcode::Read as u32,
        inode,
        ReadIn {
            fh,
            size: 3,
            offset: 2,
            ..Default::default()
        }
        .as_slice(),
    );
    for output in [&[64][..], &[5, 7, 52][..], &[16, 48][..]] {
        let (result, reply) = execute(&server, &read, output);
        assert_eq!(result.unwrap(), 19);
        assert_eq!(header(&reply).len, 19);
        assert_eq!(header(&reply).error, 0);
        assert_eq!(&reply[16..19], b"cde");
        assert!(reply[19..].iter().all(|byte| *byte == 0xa5));
    }
    let mut write = WriteIn {
        fh,
        size: 1,
        offset: 4,
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    write.push(b'Z');
    let (_, reply) = execute(
        &server,
        &request(Opcode::Write as u32, inode, &write),
        &[5, 59],
    );
    assert_eq!(header(&reply).error, 0);
    assert_eq!(object::<WriteOut>(&reply, 16).size, 1);
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"abcdZfgh");
}

#[test]
fn append_handle_mapped_writeback_preserves_offsets_and_open_authority() {
    use std::os::unix::fs::PermissionsExt;

    for create in [false, true] {
        let dir = TempDir::new();
        let path = dir.0.join("file");
        if !create {
            drop(dir.file());
        }
        let server = dir.server();
        init(&server);
        let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
        let flags = (libc::O_RDWR | libc::O_APPEND) as u32;
        let (inode, fh) = if create {
            let mut body = CreateIn {
                flags,
                mode: 0,
                ..Default::default()
            }
            .as_slice()
            .to_vec();
            body.extend_from_slice(b"file\0");
            let (result, reply) = execute(
                &server,
                &request(Opcode::Create as u32, root, &body),
                &[256],
            );
            assert!(result.is_ok());
            assert_eq!(
                header(&reply).error,
                0,
                "CREATE mode 000 must retain its open authority"
            );
            (
                object::<EntryOut>(&reply, size_of::<OutHeader>()).nodeid,
                object::<OpenOut>(&reply, size_of::<OutHeader>() + size_of::<EntryOut>()).fh,
            )
        } else {
            let inode = lookup(&server, root, b"file\0").nodeid;
            let (result, reply) = execute(
                &server,
                &request(
                    Opcode::Open as u32,
                    inode,
                    OpenIn {
                        flags,
                        ..Default::default()
                    }
                    .as_slice(),
                ),
                &[256],
            );
            assert!(result.is_ok());
            assert_eq!(header(&reply).error, 0);
            (inode, object::<OpenOut>(&reply, size_of::<OutHeader>()).fh)
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let host = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        host.write_all_at(&[b'x'; 4096], 0).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o0)).unwrap();
        fs::remove_file(&path).unwrap();

        let write = |payload: &[u8], cached: bool, append: bool| {
            let mut body = WriteIn {
                fh,
                offset: 0,
                size: payload.len() as u32,
                // Linux marks mmap writeback with FUSE_WRITE_CACHE.
                write_flags: u32::from(cached),
                flags: if append {
                    flags
                } else {
                    flags & !libc::O_APPEND as u32
                },
                ..Default::default()
            }
            .as_slice()
            .to_vec();
            body.extend_from_slice(payload);
            let (result, reply) =
                execute(&server, &request(Opcode::Write as u32, inode, &body), &[64]);
            assert!(result.is_ok());
            assert_eq!(header(&reply).error, 0);
            assert_eq!(
                object::<WriteOut>(&reply, size_of::<OutHeader>()).size,
                payload.len() as u32
            );
        };
        write(b"A", false, true);
        assert_eq!(host.metadata().unwrap().len(), 4097);
        write(&[b'B'; 4096], true, true);
        assert_eq!(
            host.metadata().unwrap().len(),
            4097,
            "mapped writeback must overwrite, not append"
        );
        write(b"C", false, true);
        write(b"D", false, false);
        write(b"E", false, true);
        let mut actual = [0; 4099];
        host.read_exact_at(&mut actual, 0).unwrap();
        assert_eq!(actual[0], b'D');
        assert_eq!(&actual[1..4096], &[b'B'; 4095]);
        assert_eq!(&actual[4096..], b"ACE");
        assert_eq!(host.metadata().unwrap().len(), 4099);
        let (_, reply) = execute(
            &server,
            &request(
                Opcode::CopyFileRange as u32,
                inode,
                CopyfilerangeIn {
                    fh_in: fh,
                    off_in: 0,
                    nodeid_out: inode,
                    fh_out: fh,
                    off_out: 4096,
                    len: 1,
                    flags: 0,
                }
                .as_slice(),
            ),
            &[64],
        );
        assert_eq!(header(&reply).error, -libc::EBADF);
        assert_eq!(host.metadata().unwrap().len(), 4099);
    }
}

#[test]
fn positioned_transfers_clamp_count_and_capacity_and_preserve_split_prefix() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"0123456789", 0).unwrap();
    let memory = memory();
    memory
        .write_slice(b"abcdefgh", GuestAddress(INPUT))
        .unwrap();
    memory
        .write_slice(&[0xa5; 32], GuestAddress(OUTPUT))
        .unwrap();
    let chain = chain(&memory, 8, &[32]);
    let (mut reader, mut writer) = request_buffers(&memory, chain).unwrap();
    assert_eq!(reader.read_to_at(&file, 1, 3, false).unwrap(), 1);
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"012a456789");
    assert_eq!(reader.available_bytes(), 7);
    assert!(writer.split_at(33).is_err());
    let mut data = writer.split_at(16).unwrap();
    assert_eq!(data.write_from_at(&file, 2, 4).unwrap(), 2);
    writer.write_all(&[0x11; 16]).unwrap();
    let mut result = [0; 32];
    memory
        .read_slice(&mut result, GuestAddress(OUTPUT))
        .unwrap();
    assert_eq!(&result[..16], &[0x11; 16]);
    assert_eq!(&result[16..18], b"45");
    assert_eq!(&result[18..], &[0xa5; 14]);
    assert!(data.write_from_at(&file, 1, u64::MAX).is_err());
    file.write_all_at(b"01234567890123456789", 0).unwrap();
    assert_eq!(data.write_from_at(&file, usize::MAX, 0).unwrap(), 14);
    let mut rest = [0; 7];
    reader.read_exact(&mut rest).unwrap();
    assert_eq!(&rest, b"bcdefgh");
}

#[test]
fn append_transfer_bounds_vectors_and_preserves_unwritten_input() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"prefix", 0).unwrap();
    let readonly = File::open(dir.0.join("file")).unwrap();
    let count = libc::UIO_MAXIOV as usize + 1;
    let mut regions = Vec::with_capacity(count + 2);
    regions.push((GuestAddress(0), INPUT as usize));
    for index in 0..count {
        regions.push((GuestAddress(INPUT + index as u64), 1));
    }
    regions.push((GuestAddress(OUTPUT), 4096));
    let memory = GuestMemoryMmap::from_ranges(&regions).unwrap();
    memory
        .write_slice(&vec![b'a'; count], GuestAddress(INPUT))
        .unwrap();
    let (mut reader, _) = request_buffers(&memory, chain(&memory, count, &[32])).unwrap();
    assert_eq!(
        reader
            .read_to_at(&readonly, count, 0, true)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EBADF)
    );
    assert_eq!(reader.available_bytes(), count);
    assert_eq!(reader.read_to_at(&file, 0, 0, true).unwrap(), 0);
    assert_eq!(file.metadata().unwrap().len(), 6);
    assert_eq!(reader.available_bytes(), count);
    assert_eq!(reader.read_to_at(&file, count, 0, true).unwrap(), count - 1);
    assert_eq!(reader.available_bytes(), 1);
    assert_eq!(reader.read_to_at(&file, count, 0, true).unwrap(), 1);
    assert_eq!(reader.available_bytes(), 0);
    let actual = fs::read(dir.0.join("file")).unwrap();
    assert_eq!(&actual[..6], b"prefix");
    assert_eq!(&actual[6..], vec![b'a'; count]);
}

#[test]
fn fragmented_append_keeps_each_request_contiguous_with_host_writers() {
    const RECORD: usize = 256;
    const COUNT: usize = 32;
    let dir = TempDir::new();
    drop(dir.file());
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let flags = (libc::O_RDWR | libc::O_APPEND) as u32;
    let (_, opened) = execute(
        &server,
        &request(
            Opcode::Open as u32,
            inode,
            OpenIn {
                flags,
                ..Default::default()
            }
            .as_slice(),
        ),
        &[256],
    );
    assert_eq!(header(&opened).error, 0);
    let fh = object::<OpenOut>(&opened, size_of::<OutHeader>()).fh;
    let mut body = WriteIn {
        fh,
        size: RECORD as u32,
        flags,
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    body.extend_from_slice(&[b'G'; RECORD]);
    let write = request(Opcode::Write as u32, inode, &body);
    let mut host = OpenOptions::new()
        .append(true)
        .open(dir.0.join("file"))
        .unwrap();
    let split = INPUT as usize + size_of::<InHeader>() + size_of::<WriteIn>() + RECORD / 2;
    let memory = GuestMemoryMmap::from_ranges(&[
        (GuestAddress(0), split),
        (GuestAddress(split as u64), 0x20000 - split),
    ])
    .unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            for _ in 0..COUNT {
                let (result, reply) = execute_in(&memory, &server, &write, &[64]);
                assert!(result.is_ok());
                assert_eq!(header(&reply).error, 0);
                assert_eq!(
                    object::<WriteOut>(&reply, size_of::<OutHeader>()).size,
                    RECORD as u32
                );
            }
        });
        scope.spawn(|| {
            barrier.wait();
            for _ in 0..COUNT {
                host.write_all(&[b'H'; RECORD]).unwrap();
            }
        });
    });
    let actual = fs::read(dir.0.join("file")).unwrap();
    assert_eq!(actual.len(), 2 * COUNT * RECORD);
    let mut guest_records = 0;
    for record in actual.as_chunks::<RECORD>().0 {
        assert!(record[0] == b'G' || record[0] == b'H');
        assert!(record.iter().all(|byte| *byte == record[0]));
        guest_records += usize::from(record[0] == b'G');
    }
    assert_eq!(guest_records, COUNT);
}

#[test]
fn forget_and_destroy_have_zero_used_length_and_destroy_requires_new_init() {
    let dir = TempDir::new();
    let server = dir.server();
    init(&server);
    assert_eq!(
        execute(
            &server,
            &request(
                Opcode::Forget as u32,
                ROOT_ID,
                ForgetIn { nlookup: u64::MAX }.as_slice()
            ),
            &[]
        )
        .0
        .unwrap(),
        0
    );
    assert_eq!(
        execute(&server, &request(Opcode::Destroy as u32, 0, &[]), &[])
            .0
            .unwrap(),
        0
    );
    let (_, reply) = execute(
        &server,
        &request(Opcode::Lookup as u32, ROOT_ID, b"shared\0"),
        &[256],
    );
    assert_eq!(header(&reply).error, -libc::EPROTO);
    init(&server);
    lookup(&server, ROOT_ID, b"shared\0");
}

#[test]
fn request_views_retain_metadata_before_server_mutation() {
    let dir = TempDir::new();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let mut body = MkdirIn {
        mode: 0o755,
        umask: 0,
    }
    .as_slice()
    .to_vec();
    body.extend_from_slice(b"original\0");
    let frame = request(Opcode::Mkdir as u32, root, &body);
    let memory = memory();
    memory.write_slice(&frame, GuestAddress(INPUT)).unwrap();
    memory
        .write_slice(&[0xa5; 256], GuestAddress(OUTPUT))
        .unwrap();
    memory
        .write_slice(&[0xa5; 256], GuestAddress(0xa000))
        .unwrap();
    let chain = chain(&memory, frame.len(), &[256]);
    let (reader, writer) = request_buffers(&memory, chain).unwrap();

    // Change both metadata entries after construction, before any server use.
    // The already validated frame and reply destination must remain authoritative.
    memory
        .write_obj(Descriptor::new(0x1ffff, 256, 2, 0), GuestAddress(0x1000))
        .unwrap();
    memory
        .write_obj(Descriptor::new(0xa000, 256, 2, 0), GuestAddress(0x1010))
        .unwrap();
    assert_eq!(
        server.handle_message(reader, writer).unwrap(),
        size_of::<OutHeader>() + size_of::<EntryOut>()
    );
    assert!(dir.0.join("original").is_dir());
    let reply: OutHeader = memory.read_obj(GuestAddress(OUTPUT)).unwrap();
    assert_eq!(reply.error, 0);
    assert_eq!(reply.unique, 42);
    let mut redirected = [0; 256];
    memory
        .read_slice(&mut redirected, GuestAddress(0xa000))
        .unwrap();
    assert_eq!(redirected, [0xa5; 256]);
}

#[test]
fn invalid_descriptor_suffixes_never_execute_truncating_open() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"unchanged", 0).unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let frame = request(
        Opcode::Open as u32,
        inode,
        OpenIn {
            flags: (libc::O_WRONLY | libc::O_TRUNC) as u32,
            ..Default::default()
        }
        .as_slice(),
    );
    for suffix in [
        Descriptor::new(0x1ffff, 64, 2, 0), // Reply extends beyond guest RAM.
        Descriptor::new(OUTPUT + 64, 1, 0, 0), // Readable after writable.
        Descriptor::new(OUTPUT + 64, 1, 3, 16), // NEXT outside queue.
        Descriptor::new(OUTPUT + 64, 1, 3, 2), // Self cycle.
    ] {
        let memory = memory();
        memory.write_slice(&frame, GuestAddress(INPUT)).unwrap();
        let chain = chain(&memory, frame.len(), &[64, 64]);
        memory.write_obj(suffix, GuestAddress(0x1020)).unwrap();
        match request_buffers(&memory, chain) {
            Ok((reader, writer)) => {
                // On the candidate implementation, the unterminated prefix
                // reaches the real OPEN and truncates the file.
                let _ = server.handle_message(reader, writer);
                panic!(
                    "invalid suffix executed; host bytes: {:?}",
                    fs::read(dir.0.join("file")).unwrap()
                );
            }
            Err(_) => assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"unchanged"),
        }
    }
}

#[test]
fn fuse_header_crosses_readable_descriptors_and_reply_crosses_writable_descriptors() {
    let dir = TempDir::new();
    let server = dir.server();
    init(&server);
    let frame = request(Opcode::Lookup as u32, ROOT_ID, b"shared\0");
    let memory = memory();
    memory.write_slice(&frame, GuestAddress(INPUT)).unwrap();
    let chain = chain(&memory, frame.len(), &[7, 249]);
    for (index, descriptor) in [
        Descriptor::new(INPUT, 17, 1, 1),
        Descriptor::new(INPUT + 17, (frame.len() - 17) as u32, 1, 2),
        Descriptor::new(OUTPUT, 7, 3, 3),
        Descriptor::new(OUTPUT + 7, 249, 2, 0),
    ]
    .into_iter()
    .enumerate()
    {
        memory
            .write_obj(descriptor, GuestAddress(0x1000 + index as u64 * 16))
            .unwrap();
    }
    let (reader, writer) = request_buffers(&memory, chain).unwrap();
    assert_eq!(
        server.handle_message(reader, writer).unwrap(),
        16 + size_of::<EntryOut>()
    );
    let reply: OutHeader = memory.read_obj(GuestAddress(OUTPUT)).unwrap();
    assert_eq!(reply.error, 0);
    let entry: EntryOut = memory.read_obj(GuestAddress(OUTPUT + 16)).unwrap();
    assert_ne!(entry.nodeid, ROOT_ID);
}

#[test]
fn positioned_read_returns_partial_eof_across_guest_slices() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"abc", 0).unwrap();
    let memory = memory();
    memory
        .write_slice(&[0xa5; 4], GuestAddress(OUTPUT))
        .unwrap();
    let chain = chain(&memory, 0, &[2, 2]);
    let (_, mut writer) = request_buffers(&memory, chain).unwrap();
    assert_eq!(writer.write_from_at(&file, 4, 0).unwrap(), 3);
    assert_eq!(writer.bytes_written(), 3);
    assert_eq!(writer.available_bytes(), 1);
    assert_eq!(writer.write_from_at(&file, 1, 3).unwrap(), 0);
    let mut output = [0; 4];
    memory
        .read_slice(&mut output, GuestAddress(OUTPUT))
        .unwrap();
    assert_eq!(&output, b"abc\xa5");
}

#[test]
fn malformed_batch_forget_and_destroy_neither_reply_nor_mutate_session() {
    let dir = TempDir::new();
    let file = dir.file();
    file.write_all_at(b"retained", 0).unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let mut body = BatchForgetIn {
        count: 2,
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    body.extend_from_slice(
        ForgetOne {
            nodeid: inode,
            nlookup: u64::MAX,
        }
        .as_slice(),
    );
    for (opcode, body) in [
        (Opcode::BatchForget as u32, body),
        (Opcode::Destroy as u32, vec![0]),
    ] {
        let (result, reply) = execute(&server, &request(opcode, 0, &body), &[32]);
        assert_eq!(result.unwrap(), 0);
        assert_eq!(reply, [0xa5; 32]);
        let (_, reply) = execute(
            &server,
            &request(
                Opcode::Getattr as u32,
                inode,
                GetattrIn::default().as_slice(),
            ),
            &[256],
        );
        assert_eq!(header(&reply).error, 0);
        assert_eq!(object::<AttrOut>(&reply, 16).attr.size, 8);
    }
    let body = BatchForgetIn::default();
    assert_eq!(
        execute(
            &server,
            &request(Opcode::BatchForget as u32, 0, body.as_slice()),
            &[]
        )
        .0
        .unwrap(),
        0
    );
}

#[test]
fn init_version_floor_and_adaptive_readdirplus_dependency_are_explicit() {
    for (major, minor) in [
        (KERNEL_VERSION - 1, KERNEL_MINOR_VERSION),
        (KERNEL_VERSION, KERNEL_MINOR_VERSION - 1),
    ] {
        let dir = TempDir::new();
        let server = dir.server();
        let body = InitInCompat {
            major,
            minor,
            ..Default::default()
        };
        let (_, reply) = execute(
            &server,
            &request(Opcode::Init as u32, 0, body.as_slice()),
            &[256],
        );
        assert_eq!(header(&reply).error, -libc::EPROTO);
        init(&server);
    }
    for requested in [
        FsOptions::READDIRPLUS_AUTO,
        FsOptions::DO_READDIRPLUS | FsOptions::READDIRPLUS_AUTO,
    ] {
        let dir = TempDir::new();
        let server = dir.server();
        let body = InitInCompat {
            major: KERNEL_VERSION,
            minor: KERNEL_MINOR_VERSION + 1,
            flags: requested.bits() as u32,
            ..Default::default()
        };
        let (_, reply) = execute(
            &server,
            &request(Opcode::Init as u32, 0, body.as_slice()),
            &[256],
        );
        assert_eq!(header(&reply).error, 0);
        let out: InitOut = object(&reply, 16);
        assert_eq!(
            (out.major, out.minor),
            (KERNEL_VERSION, KERNEL_MINOR_VERSION)
        );
        let expected = if requested.contains(FsOptions::DO_READDIRPLUS) {
            requested
        } else {
            FsOptions::empty()
        };
        assert_eq!(out.flags as u64, expected.bits());
        assert_eq!(out.flags2, 0);
    }
}

#[test]
fn init_negotiates_extended_flags_only_when_the_guest_offers_them() {
    for offered in [
        FsOptions::DIRECT_IO_ALLOW_MMAP | FsOptions::ALLOW_IDMAP,
        FsOptions::ALLOW_IDMAP,
        FsOptions::empty(),
    ] {
        let dir = TempDir::new();
        let server = dir.server();
        let init_ext = FsOptions::INIT_EXT.bits() as u32;
        let mut body = InitInCompat {
            major: KERNEL_VERSION,
            minor: KERNEL_MINOR_VERSION,
            flags: init_ext,
            ..Default::default()
        }
        .as_slice()
        .to_vec();
        body.extend_from_slice(
            InitInExt {
                flags2: (offered.bits() >> 32) as u32,
                ..Default::default()
            }
            .as_slice(),
        );
        let (result, reply) = execute(&server, &request(Opcode::Init as u32, 0, &body), &[256]);
        assert_eq!(
            result.unwrap(),
            size_of::<OutHeader>() + size_of::<InitOut>()
        );
        assert_eq!(header(&reply).error, 0);
        let out: InitOut = object(&reply, size_of::<OutHeader>());
        // The kernel reads flags2 only when the reply carries INIT_EXT.
        assert_ne!(out.flags & init_ext, 0);
        assert_eq!(u64::from(out.flags2) << 32, offered.bits());
        lookup(&server, ROOT_ID, b"shared\0");
    }
}

// Every operation goes through fragmented guest reply descriptors and checks
// the used length against the actual FUSE frame, including untouched capacity.
fn wire(
    server: &Server<AggregateFs>,
    opcode: Opcode,
    inode: u64,
    body: &[u8],
    error: i32,
) -> Vec<u8> {
    let (used, mut reply) = execute(server, &request(opcode as u32, inode, body), &[5, 11, 240]);
    let used = used.unwrap();
    assert_eq!(header(&reply).error, -error);
    assert_eq!(header(&reply).unique, 42);
    assert_eq!(header(&reply).len as usize, used);
    assert!(reply[used..].iter().all(|byte| *byte == 0xa5));
    if error != 0 {
        assert_eq!(used, size_of::<OutHeader>());
    }
    reply.truncate(used);
    reply
}

fn named<T: ByteValued>(arguments: T, name: &[u8]) -> Vec<u8> {
    let mut body = arguments.as_slice().to_vec();
    body.extend_from_slice(name);
    body
}

#[test]
fn wire_created_objects_keep_data_attributes_names_and_handles_consistent() {
    let dir = TempDir::new();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let mkdir = named(
        MkdirIn {
            mode: 0o755,
            umask: 0,
        },
        b"nested\0",
    );
    let reply = wire(&server, Opcode::Mkdir, root, &mkdir, 0);
    assert_eq!(reply.len(), 16 + size_of::<EntryOut>());
    let nested = object::<EntryOut>(&reply, 16).nodeid;
    assert!(dir.0.join("nested").is_dir());
    wire(&server, Opcode::Mkdir, root, &mkdir, libc::EEXIST);
    let reply = wire(
        &server,
        Opcode::Opendir,
        nested,
        OpenIn::default().as_slice(),
        0,
    );
    let directory_handle = object::<OpenOut>(&reply, 16).fh;

    let create = named(
        CreateIn {
            flags: (libc::O_CREAT | libc::O_RDWR | libc::O_EXCL) as u32,
            mode: 0o600,
            ..Default::default()
        },
        b"data\0",
    );
    let reply = wire(&server, Opcode::Create, nested, &create, 0);
    assert_eq!(
        reply.len(),
        16 + size_of::<EntryOut>() + size_of::<OpenOut>()
    );
    let entry: EntryOut = object(&reply, 16);
    let inode = entry.nodeid;
    let handle = object::<OpenOut>(&reply, 16 + size_of::<EntryOut>()).fh;
    assert_eq!(entry.attr.size, 0);
    assert_ne!(handle, 0);
    let content = b"\0A\xffB\nC";
    let write = named(
        WriteIn {
            fh: handle,
            size: content.len() as u32,
            ..Default::default()
        },
        content,
    );
    let reply = wire(&server, Opcode::Write, inode, &write, 0);
    assert_eq!(object::<WriteOut>(&reply, 16).size as usize, content.len());
    let path = dir.0.join("nested/data");
    assert_eq!(fs::read(&path).unwrap(), content);

    let setattr = SetattrIn {
        valid: (SetattrValid::MODE | SetattrValid::SIZE | SetattrValid::MTIME).bits() | FATTR_FH,
        fh: handle,
        mode: 0o640,
        size: 4,
        mtime: 1_234_567_890,
        mtimensec: 123_456_789,
        ..Default::default()
    };
    let reply = wire(&server, Opcode::Setattr, inode, setattr.as_slice(), 0);
    let changed: AttrOut = object(&reply, 16);
    assert_eq!(changed.attr.size, 4);
    assert_eq!(changed.attr.mode & 0o777, 0o640);
    assert_eq!(
        (changed.attr.mtime, changed.attr.mtimensec),
        (1_234_567_890, 123_456_789)
    );
    let metadata = fs::metadata(&path).unwrap();
    assert_eq!((metadata.len(), metadata.mode() & 0o777), (4, 0o640));
    assert_eq!(
        (metadata.mtime(), metadata.mtime_nsec()),
        (1_234_567_890, 123_456_789)
    );
    assert_eq!(fs::read(&path).unwrap(), &content[..4]);
    let invalid_handle = SetattrIn {
        valid: SetattrValid::SIZE.bits() | FATTR_FH,
        fh: u64::MAX,
        size: 1,
        ..Default::default()
    };
    wire(
        &server,
        Opcode::Setattr,
        inode,
        invalid_handle.as_slice(),
        libc::EBADF,
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), 4);
    assert_eq!(fs::read(&path).unwrap(), &content[..4]);
    let invalid_time = SetattrIn {
        mode: 0o600,
        mtimensec: 1_000_000_000,
        ..setattr
    };
    wire(
        &server,
        Opcode::Setattr,
        inode,
        invalid_time.as_slice(),
        libc::EINVAL,
    );
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    let getattr = GetattrIn {
        flags: GETATTR_FH,
        fh: handle,
        ..Default::default()
    };
    let reply = wire(&server, Opcode::Getattr, inode, getattr.as_slice(), 0);
    assert_eq!(object::<AttrOut>(&reply, 16).attr.size, 4);
    let read = ReadIn {
        fh: handle,
        offset: 1,
        size: 8,
        ..Default::default()
    };
    let reply = wire(&server, Opcode::Read, inode, read.as_slice(), 0);
    assert_eq!(&reply[16..], &content[1..4]);
    for _ in 0..2 {
        assert_eq!(
            wire(
                &server,
                Opcode::Flush,
                inode,
                FlushIn {
                    fh: handle,
                    ..Default::default()
                }
                .as_slice(),
                0
            )
            .len(),
            16
        );
    }
    wire(
        &server,
        Opcode::Fsync,
        inode,
        FsyncIn {
            fh: handle,
            ..Default::default()
        }
        .as_slice(),
        0,
    );
    wire(
        &server,
        Opcode::Fsyncdir,
        nested,
        FsyncIn {
            fh: directory_handle,
            ..Default::default()
        }
        .as_slice(),
        0,
    );
    wire(
        &server,
        Opcode::Fsync,
        inode,
        FsyncIn {
            fh: u64::MAX,
            ..Default::default()
        }
        .as_slice(),
        libc::EBADF,
    );

    let reply = wire(
        &server,
        Opcode::Link,
        nested,
        &named(LinkIn { oldnodeid: inode }, b"alias\0"),
        0,
    );
    assert_eq!(object::<EntryOut>(&reply, 16).nodeid, inode);
    assert_eq!(
        fs::metadata(&path).unwrap().ino(),
        fs::metadata(dir.0.join("nested/alias")).unwrap().ino()
    );
    let reply = wire(&server, Opcode::Symlink, nested, b"symbol\0renamed\0", 0);
    let symlink = object::<EntryOut>(&reply, 16).nodeid;
    assert_eq!(
        fs::read_link(dir.0.join("nested/symbol")).unwrap(),
        PathBuf::from("renamed")
    );
    let reply = wire(&server, Opcode::Readlink, symlink, &[], 0);
    assert_eq!(&reply[16..], b"renamed");
    let no_replace = named(
        Rename2In {
            newdir: nested,
            flags: libc::RENAME_NOREPLACE,
            ..Default::default()
        },
        b"data\0alias\0",
    );
    wire(&server, Opcode::Rename2, nested, &no_replace, libc::EEXIST);
    let invalid_flags = named(
        Rename2In {
            newdir: nested,
            flags: u32::MAX,
            ..Default::default()
        },
        b"data\0renamed\0",
    );
    wire(
        &server,
        Opcode::Rename2,
        nested,
        &invalid_flags,
        libc::EINVAL,
    );
    let incompatible_flags = named(
        Rename2In {
            newdir: nested,
            flags: libc::RENAME_EXCHANGE | libc::RENAME_NOREPLACE,
            ..Default::default()
        },
        b"data\0alias\0",
    );
    wire(
        &server,
        Opcode::Rename2,
        nested,
        &incompatible_flags,
        libc::EINVAL,
    );
    assert_eq!(fs::read(&path).unwrap(), &content[..4]);
    assert!(dir.0.join("nested/alias").exists());
    wire(
        &server,
        Opcode::Rename2,
        nested,
        &named(
            Rename2In {
                newdir: nested,
                flags: libc::RENAME_NOREPLACE,
                ..Default::default()
            },
            b"alias\0hardlink\0",
        ),
        0,
    );
    assert!(!dir.0.join("nested/alias").exists());
    assert_eq!(
        fs::metadata(dir.0.join("nested/hardlink")).unwrap().ino(),
        fs::metadata(&path).unwrap().ino()
    );
    wire(
        &server,
        Opcode::Rename2,
        nested,
        &named(
            Rename2In {
                newdir: nested,
                flags: libc::RENAME_WHITEOUT | libc::RENAME_EXCHANGE,
                ..Default::default()
            },
            b"hardlink\0other\0",
        ),
        libc::EINVAL,
    );
    assert!(path.exists());
    wire(
        &server,
        Opcode::Rename,
        nested,
        &named(RenameIn { newdir: nested }, b"data\0renamed\0"),
        0,
    );
    assert!(!path.exists());
    assert_eq!(
        fs::read(dir.0.join("nested/symbol")).unwrap(),
        &content[..4]
    );
    wire(&server, Opcode::Rmdir, root, b"nested\0", libc::ENOTEMPTY);
    for name in [
        b"renamed\0".as_slice(),
        b"hardlink\0".as_slice(),
        b"symbol\0".as_slice(),
    ] {
        wire(&server, Opcode::Unlink, nested, name, 0);
    }
    assert_eq!(
        wire(&server, Opcode::Read, inode, read.as_slice(), 0)[16..],
        content[1..4]
    );
    let release = ReleaseIn {
        fh: handle,
        flags: libc::O_RDWR as u32,
        ..Default::default()
    };
    let mut malformed_release = release.as_slice().to_vec();
    malformed_release.push(0);
    wire(
        &server,
        Opcode::Release,
        inode,
        &malformed_release,
        libc::EINVAL,
    );
    assert_eq!(
        wire(&server, Opcode::Read, inode, read.as_slice(), 0)[16..],
        content[1..4]
    );
    wire(&server, Opcode::Release, inode, release.as_slice(), 0);
    wire(&server, Opcode::Read, inode, read.as_slice(), libc::EBADF);
    wire(
        &server,
        Opcode::Releasedir,
        nested,
        ReleaseIn {
            fh: directory_handle,
            ..Default::default()
        }
        .as_slice(),
        0,
    );
    wire(&server, Opcode::Rmdir, root, b"nested\0", 0);
    assert!(!dir.0.join("nested").exists());
}

#[test]
fn ioctl_reports_eopnotsupp_instead_of_enosys() {
    let directory = TempDir::new();
    let server = directory.server();
    init(&server);
    // ENOSYS would reach the guest as ENOTTY; EOPNOTSUPP reports ENOTSUP as
    // libkrun does.
    for _ in 0..2 {
        let (result, reply) = execute(
            &server,
            &request(Opcode::Ioctl as u32, ROOT_ID, &[0; 40]),
            &[16],
        );
        assert_eq!(result.unwrap(), 16);
        assert_eq!(header(&reply).error, -libc::EOPNOTSUPP);
    }
}

#[test]
fn wire_xattrs_and_positioned_range_operations_match_host_results() {
    let dir = TempDir::new();
    let source = dir.file();
    source.write_all_at(b"0123456789abcdef", 0).unwrap();
    fs::write(dir.0.join("target"), b"xxxxxx").unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let inode = lookup(&server, root, b"file\0").nodeid;
    let target = lookup(&server, root, b"target\0").nodeid;
    let mut handles = Vec::new();
    for node in [inode, target] {
        let reply = wire(
            &server,
            Opcode::Open,
            node,
            OpenIn {
                flags: libc::O_RDWR as u32,
                ..Default::default()
            }
            .as_slice(),
            0,
        );
        handles.push(object::<OpenOut>(&reply, 16).fh);
    }
    let (input, output) = (handles[0], handles[1]);

    let name = b"user.boxlite.wire\0";
    let value = b"\0A\xffZ";
    let mut set = named(
        SetxattrIn {
            size: value.len() as u32,
            flags: libc::XATTR_CREATE as u32,
        },
        name,
    );
    set.extend_from_slice(value);
    let mut malformed = set.clone();
    malformed[..4].copy_from_slice(&99u32.to_ne_bytes());
    wire(&server, Opcode::Setxattr, inode, &malformed, libc::EINVAL);
    wire(
        &server,
        Opcode::Getxattr,
        inode,
        &named(GetxattrIn::default(), name),
        libc::ENODATA,
    );
    wire(&server, Opcode::Setxattr, inode, &set, 0);
    wire(&server, Opcode::Setxattr, inode, &set, libc::EEXIST);
    let mut host_value = [0; 4];
    // SAFETY: the live file, NUL-terminated name and writable array cover the call.
    let host_size = unsafe {
        libc::fgetxattr(
            source.as_raw_fd(),
            name.as_ptr().cast(),
            host_value.as_mut_ptr().cast(),
            host_value.len(),
        )
    };
    assert_eq!(host_size, value.len() as isize);
    assert_eq!(&host_value, value);
    let reply = wire(
        &server,
        Opcode::Getxattr,
        inode,
        &named(GetxattrIn::default(), name),
        0,
    );
    assert_eq!(reply.len(), 16 + size_of::<GetxattrOut>());
    assert_eq!(object::<GetxattrOut>(&reply, 16).size, 4);
    let reply = wire(
        &server,
        Opcode::Getxattr,
        inode,
        &named(
            GetxattrIn {
                size: 4,
                ..Default::default()
            },
            name,
        ),
        0,
    );
    assert_eq!(&reply[16..], value);
    wire(
        &server,
        Opcode::Getxattr,
        inode,
        &named(
            GetxattrIn {
                size: 3,
                ..Default::default()
            },
            name,
        ),
        libc::ERANGE,
    );
    let reply = wire(
        &server,
        Opcode::Listxattr,
        inode,
        GetxattrIn::default().as_slice(),
        0,
    );
    let count = object::<GetxattrOut>(&reply, 16).size;
    assert!(count as usize >= name.len());
    // Query the exact list through the production server without assuming which
    // security labels the host filesystem also attached to this temporary file.
    let (used, names) = execute(
        &server,
        &request(
            Opcode::Listxattr as u32,
            inode,
            GetxattrIn {
                size: count,
                ..Default::default()
            }
            .as_slice(),
        ),
        &[16, count as usize],
    );
    assert_eq!(used.unwrap(), 16 + count as usize);
    assert_eq!(header(&names).error, 0);
    assert!(
        names[16..]
            .split_inclusive(|byte| *byte == 0)
            .any(|entry| entry == name)
    );
    wire(
        &server,
        Opcode::Listxattr,
        inode,
        GetxattrIn {
            size: 1,
            ..Default::default()
        }
        .as_slice(),
        libc::ERANGE,
    );
    wire(&server, Opcode::Removexattr, inode, name, 0);
    wire(
        &server,
        Opcode::Getxattr,
        inode,
        &named(GetxattrIn::default(), name),
        libc::ENODATA,
    );

    for node in [root, inode] {
        let reply = wire(&server, Opcode::Statfs, node, &[], 0);
        assert_eq!(reply.len(), 16 + size_of::<Kstatfs>());
        let stats: Kstatfs = object(&reply, 16);
        assert!(stats.bsize > 0);
        assert!(stats.blocks > 0);
        assert!(stats.bfree <= stats.blocks);
        assert!(stats.bavail <= stats.bfree);
    }
    wire(
        &server,
        Opcode::Fallocate,
        target,
        FallocateIn {
            fh: output,
            offset: 8,
            length: 24,
            ..Default::default()
        }
        .as_slice(),
        0,
    );
    assert_eq!(fs::metadata(dir.0.join("target")).unwrap().len(), 32);
    let reply = wire(
        &server,
        Opcode::Lseek,
        target,
        LseekIn {
            fh: output,
            whence: libc::SEEK_END as u32,
            ..Default::default()
        }
        .as_slice(),
        0,
    );
    assert_eq!(object::<LseekOut>(&reply, 16).offset, 32);
    wire(
        &server,
        Opcode::Lseek,
        target,
        LseekIn {
            fh: output,
            whence: u32::MAX,
            ..Default::default()
        }
        .as_slice(),
        libc::EINVAL,
    );
    let host = File::open(dir.0.join("target")).unwrap();
    for whence in [libc::SEEK_DATA, libc::SEEK_HOLE] {
        // SAFETY: the descriptor is owned by this test.
        assert!(unsafe { libc::lseek64(host.as_raw_fd(), -1, whence) } < 0);
        let expected = std::io::Error::last_os_error().raw_os_error().unwrap();
        wire(
            &server,
            Opcode::Lseek,
            target,
            LseekIn {
                fh: output,
                offset: (-1_i64) as u64,
                whence: whence as u32,
                ..Default::default()
            }
            .as_slice(),
            expected,
        );
    }
    let copy = CopyfilerangeIn {
        fh_in: input,
        off_in: 2,
        nodeid_out: target,
        fh_out: output,
        off_out: 4,
        len: 5,
        flags: 0,
    };
    let reply = wire(&server, Opcode::CopyFileRange, inode, copy.as_slice(), 0);
    assert_eq!(object::<WriteOut>(&reply, 16).size, 5);
    let content = fs::read(dir.0.join("target")).unwrap();
    assert_eq!(&content[..4], b"xxxx");
    assert_eq!(&content[4..9], b"23456");
    assert!(content[9..].iter().all(|byte| *byte == 0));
    wire(
        &server,
        Opcode::CopyFileRange,
        inode,
        CopyfilerangeIn { flags: 1, ..copy }.as_slice(),
        libc::EINVAL,
    );
    assert_eq!(fs::read(dir.0.join("target")).unwrap(), content);
    let reply = wire(
        &server,
        Opcode::CopyFileRange,
        inode,
        CopyfilerangeIn {
            off_in: 14,
            off_out: 12,
            len: 8,
            ..copy
        }
        .as_slice(),
        0,
    );
    assert_eq!(object::<WriteOut>(&reply, 16).size, 2);
    assert_eq!(&fs::read(dir.0.join("target")).unwrap()[12..14], b"ef");
    for (node, handle) in [(inode, input), (target, output)] {
        wire(
            &server,
            Opcode::Release,
            node,
            ReleaseIn {
                fh: handle,
                ..Default::default()
            }
            .as_slice(),
            0,
        );
    }
}

#[test]
fn wire_mknod_creates_fifo_and_socket_nodes_but_never_devices() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let dir = TempDir::new();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    for (name, kind, mode) in [
        ("fifo", libc::S_IFIFO, 0o640),
        ("socket", libc::S_IFSOCK, 0o600),
    ] {
        let mknod = named(
            MknodIn {
                mode: kind | mode,
                rdev: 0,
                umask: 0o022,
                padding: 0,
            },
            &[name.as_bytes(), b"\0"].concat(),
        );
        let reply = wire(&server, Opcode::Mknod, root, &mknod, 0);
        assert_eq!(reply.len(), 16 + size_of::<EntryOut>());
        let entry: EntryOut = object(&reply, 16);
        assert_eq!(entry.attr.mode, kind | (mode & !0o022));
        let metadata = fs::metadata(dir.0.join(name)).unwrap();
        assert_eq!(metadata.permissions().mode(), kind | (mode & !0o022));
        assert_eq!(metadata.file_type().is_fifo(), kind == libc::S_IFIFO);
        assert_eq!(metadata.file_type().is_socket(), kind == libc::S_IFSOCK);
        wire(&server, Opcode::Mknod, root, &mknod, libc::EEXIST);
    }
    for kind in [libc::S_IFCHR, libc::S_IFBLK] {
        let mknod = named(
            MknodIn {
                mode: kind | 0o600,
                rdev: 0,
                umask: 0,
                padding: 0,
            },
            b"device\0",
        );
        wire(&server, Opcode::Mknod, root, &mknod, libc::EOPNOTSUPP);
        assert!(!dir.0.join("device").exists());
    }
}

#[test]
fn optional_kernel_requests_preserve_standard_enosys_fallback() {
    let directory = TempDir::new();
    let server = directory.server();
    init(&server);
    // Optional requests retain the kernel's standard ENOSYS fallback.
    let (result, reply) = execute(
        &server,
        &request(Opcode::Poll as u32, ROOT_ID, &[0; 24]),
        &[16],
    );
    assert_eq!(result.unwrap(), 16);
    assert_eq!(header(&reply).error, -libc::ENOSYS);
    for opcode in [37, 48, 31, 52, u32::MAX] {
        let (_, reply) = execute(&server, &request(opcode, ROOT_ID, &[0; 32]), &[16]);
        assert_eq!(header(&reply).error, -libc::ENOSYS);
    }
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let (_, reply) = execute(
        &server,
        &request(Opcode::Lookup as u32, root, b"missing\0"),
        &[256],
    );
    assert_eq!(header(&reply).error, -libc::ENOENT);
}

#[test]
fn syncfs_replies_after_syncing_and_validates_its_padding_word() {
    let directory = TempDir::new();
    let server = directory.server();
    init(&server);
    let (result, reply) = execute(
        &server,
        &request(
            Opcode::Syncfs as u32,
            ROOT_ID,
            SyncfsIn::default().as_slice(),
        ),
        &[16],
    );
    assert_eq!(result.unwrap(), 16);
    assert_eq!(header(&reply).error, 0);
    // FUSE_SYNCFS carries exactly one padding word.
    for body in [Vec::new(), vec![0; 4], vec![0; 12]] {
        let (_, reply) = execute(
            &server,
            &request(Opcode::Syncfs as u32, ROOT_ID, &body),
            &[16],
        );
        assert_eq!(header(&reply).error, -libc::EINVAL);
    }
}

#[test]
fn readdirplus_returns_accepted_prefix_before_unlinked_directory_error() {
    let directory = TempDir::new();
    let server = directory.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let (_, opened) = execute(
        &server,
        &request(Opcode::Opendir as u32, root, OpenIn::default().as_slice()),
        &[256],
    );
    assert_eq!(header(&opened).error, 0);
    let fh = object::<OpenOut>(&opened, 16).fh;
    // The export and handle pin the real directory after rmdir. Synthetic
    // dots are accepted first, then Linux getdents64 returns ENOENT for this
    // unlinked directory. No timing, injected fake reply, or thread race.
    fs::remove_dir(&directory.0).unwrap();
    let read = ReadIn {
        fh,
        size: 1024,
        ..Default::default()
    };
    let (result, reply) = execute(
        &server,
        &request(Opcode::Readdirplus as u32, root, read.as_slice()),
        &[9, 1031],
    );
    assert_eq!(header(&reply).error, 0);
    let record_size = size_of::<EntryOut>() + 32;
    let reply_len = 16 + 2 * record_size;
    assert_eq!(result.unwrap(), reply_len);
    assert_eq!(header(&reply).len as usize, reply_len);
    for (index, name, node) in [(0, b".".as_slice(), root), (1, b"..".as_slice(), ROOT_ID)] {
        let start = 16 + index * record_size;
        let entry = object::<EntryOut>(&reply, start);
        let dirent = object::<Dirent>(&reply, start + size_of::<EntryOut>());
        assert_eq!(entry.nodeid, node);
        assert_eq!(dirent.ino, node);
        assert_eq!(dirent.off, index as u64 + 1);
        assert_eq!(dirent.namelen as usize, name.len());
        let name_start = start + size_of::<EntryOut>() + size_of::<Dirent>();
        assert_eq!(&reply[name_start..name_start + name.len()], name);
    }
    // With no accepted entries, retain the backend errno rather than an empty
    // success. Plain READDIR retains its existing error-only behavior too.
    for (opcode, offset) in [(Opcode::Readdirplus, 2), (Opcode::Readdir, 0)] {
        let (result, reply) = execute(
            &server,
            &request(opcode as u32, root, ReadIn { offset, ..read }.as_slice()),
            &[1040],
        );
        assert_eq!(result.unwrap(), 16);
        assert_eq!(header(&reply).error, -libc::ENOENT);
    }
}

#[test]
fn rename2_whiteout_leaves_character_device_placeholder_over_wire() {
    let dir = TempDir::new();
    fs::write(dir.0.join("src"), b"payload").unwrap();
    let server = dir.server();
    init(&server);
    let root = lookup(&server, ROOT_ID, b"shared\0").nodeid;
    let whiteout = named(
        Rename2In {
            newdir: root,
            flags: libc::RENAME_WHITEOUT,
            ..Default::default()
        },
        b"src\0dst\0",
    );
    assert_eq!(wire(&server, Opcode::Rename2, root, &whiteout, 0).len(), 16);
    let placeholder = lookup(&server, root, b"src\0");
    assert_eq!(placeholder.attr.mode & libc::S_IFMT, libc::S_IFCHR);
    assert_eq!(placeholder.attr.rdev, 0);
    assert_eq!(fs::read(dir.0.join("dst")).unwrap(), b"payload");
}
