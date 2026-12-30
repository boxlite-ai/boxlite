// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! These tests operate on real host files, without a guest or /dev/kvm.
use std::ffi::{CStr, CString, OsString};
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use crate::virtio::fs::filesystem::{
    Context, DirEntry, Extensions, FileSystem, FsOptions, SetattrValid, ZeroCopyReader,
    ZeroCopyWriter,
};
use crate::virtio::fs::{
    AggregateFs, RestoreExport, Share, insert_aggregate, lookup_aggregate, remove_aggregate, state,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "boxlite-fs-backend-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn backend(&self) -> AggregateFs {
        AggregateFs::new(vec![
            Share {
                name: "rw".into(),
                path: self.0.clone(),
                read_only: false,
            },
            Share {
                name: "ro".into(),
                path: self.0.clone(),
                read_only: true,
            },
            Share {
                name: "other".into(),
                path: self.0.clone(),
                read_only: false,
            },
        ])
        .unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn ctx() -> Context {
    Context {
        // SAFETY: querying the process identity has no memory effects.
        uid: unsafe { libc::geteuid() },
        // SAFETY: querying the process identity has no memory effects.
        gid: unsafe { libc::getegid() },
        pid: 0,
    }
}
fn c(bytes: &[u8]) -> CString {
    CString::new(bytes).unwrap()
}
fn lookup(fs: &AggregateFs, parent: u64, name: &CStr) -> u64 {
    fs.lookup(ctx(), parent, name).unwrap().inode
}
fn roots(fs: &AggregateFs) -> (u64, u64, u64) {
    (
        lookup(fs, 1, c"rw"),
        lookup(fs, 1, c"ro"),
        lookup(fs, 1, c"other"),
    )
}
fn error<T>(result: io::Result<T>, code: i32) {
    match result {
        Err(error) => assert_eq!(error.raw_os_error(), Some(code)),
        Ok(_) => panic!("expected errno {code}"),
    }
}

struct Input(Cursor<Vec<u8>>);
impl Read for Input {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}
impl ZeroCopyReader for Input {
    fn read_to(&mut self, file: &File, count: usize, off: u64, append: bool) -> io::Result<usize> {
        let start = self.0.position() as usize;
        let bytes = self.0.get_ref();
        let length = count.min(bytes.len().saturating_sub(start));
        let written = if append {
            use std::os::fd::AsRawFd;
            let iovec = libc::iovec {
                iov_base: bytes[start..start + length].as_ptr().cast_mut().cast(),
                iov_len: length,
            };
            // SAFETY: the cursor bytes and descriptor remain alive during append.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_pwritev2,
                    file.as_raw_fd(),
                    &iovec,
                    1,
                    0 as libc::c_long,
                    0 as libc::c_long,
                    libc::RWF_APPEND as libc::c_long,
                )
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            result as usize
        } else {
            file.write_at(&bytes[start..start + length], off)?
        };
        self.0.set_position((start + written) as u64);
        Ok(written)
    }
}
#[derive(Default)]
struct Output(Vec<u8>);
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl ZeroCopyWriter for Output {
    fn write_from(&mut self, file: &File, count: usize, off: u64) -> io::Result<usize> {
        let mut bytes = vec![0; count];
        let read = file.read_at(&mut bytes, off)?;
        self.0.extend_from_slice(&bytes[..read]);
        Ok(read)
    }
}
fn write(fs: &AggregateFs, inode: u64, handle: u64, bytes: &[u8]) -> io::Result<usize> {
    fs.write(
        ctx(),
        inode,
        handle,
        Input(Cursor::new(bytes.to_vec())),
        bytes.len() as u32,
        0,
        None,
        false,
        false,
        0,
    )
}
fn read(fs: &AggregateFs, inode: u64, handle: u64) -> io::Result<Vec<u8>> {
    let mut output = Output::default();
    fs.read(ctx(), inode, handle, &mut output, 4096, 0, None, 0)?;
    Ok(output.0)
}
fn open(fs: &AggregateFs, inode: u64, flags: i32) -> u64 {
    fs.open(ctx(), inode, false, flags as u32)
        .unwrap()
        .0
        .unwrap()
}
fn create(fs: &AggregateFs, parent: u64, name: &CStr) -> (u64, u64) {
    let (entry, handle, _) = fs
        .create(
            ctx(),
            parent,
            name,
            0o600,
            false,
            libc::O_RDWR as u32,
            0,
            Extensions::default(),
        )
        .unwrap();
    (entry.inode, handle.unwrap())
}

#[test]
fn append_handle_rejects_positioned_writes_when_setfl_is_denied() {
    let (done, completion) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let dir = Directory::new();
        let path = dir.0.join("file");
        fs::write(&path, b"before").unwrap();
        let fs = dir.backend();
        let (rw, _, _) = roots(&fs);
        let inode = lookup(&fs, rw, c"file");
        // Only this disposable thread denies fcntl(F_SETFL); all other calls
        // retain their real host behavior. No TSYNC or process-wide filter.
        let mut instructions = [
            libc::sock_filter {
                code: 0x20,
                jt: 0,
                jf: 0,
                k: 0,
            },
            libc::sock_filter {
                code: 0x15,
                jt: 0,
                jf: 3,
                k: libc::SYS_fcntl as u32,
            },
            libc::sock_filter {
                code: 0x20,
                jt: 0,
                jf: 0,
                k: 24,
            },
            libc::sock_filter {
                code: 0x15,
                jt: 0,
                jf: 1,
                k: libc::F_SETFL as u32,
            },
            libc::sock_filter {
                code: 0x06,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
            },
            libc::sock_filter {
                code: 0x06,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ALLOW,
            },
        ];
        let program = libc::sock_fprog {
            len: instructions.len() as u16,
            filter: instructions.as_mut_ptr(),
        };
        // SAFETY: the filter reads syscall number and argument 1 from seccomp_data;
        // its program remains alive through installation and affects this thread.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            assert_eq!(
                libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER,
                    0,
                    &program
                ),
                0
            );
        }
        let handle = open(&fs, inode, libc::O_RDWR | libc::O_APPEND);
        let mut input = Input(Cursor::new(b"!".to_vec()));
        assert_eq!(
            fs.write(
                ctx(),
                inode,
                handle,
                &mut input,
                1,
                0,
                None,
                false,
                false,
                libc::O_APPEND as u32
            )
            .unwrap(),
            1
        );
        assert_eq!(fs::read(&path).unwrap(), b"before!");
        for (delayed, flags) in [(false, 0), (true, libc::O_APPEND as u32)] {
            let mut input = Input(Cursor::new(b"bad".to_vec()));
            error(
                fs.write(
                    ctx(),
                    inode,
                    handle,
                    &mut input,
                    3,
                    0,
                    None,
                    delayed,
                    false,
                    flags,
                ),
                libc::EPERM,
            );
            assert_eq!(
                input.0.position(),
                0,
                "rejection must not consume the reader"
            );
            assert_eq!(fs::read(&path).unwrap(), b"before!");
            assert_eq!(fs::metadata(&path).unwrap().len(), 7);
        }
        fs.release(ctx(), inode, 0, handle, false, false, None)
            .unwrap();
        drop(fs);
        drop(dir);
        done.send(()).unwrap();
    });
    completion
        .recv_timeout(Duration::from_secs(5))
        .expect("filtered thread must finish");
    worker.join().unwrap();
}

#[test]
fn read_write_fsync_and_open_handle_survive_rename_unlink() {
    let dir = Directory::new();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let (inode, handle) = create(&fs, rw, c"file");
    assert_eq!(write(&fs, inode, handle, b"hello").unwrap(), 5);
    fs.fsync(ctx(), inode, false, handle).unwrap();
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"hello");
    fs.rename(ctx(), rw, c"file", rw, c"renamed", 0).unwrap();
    fs.unlink(ctx(), rw, c"renamed").unwrap();
    assert!(!dir.0.join("renamed").exists());
    fs.forget(ctx(), inode, 1);
    assert_eq!(read(&fs, inode, handle).unwrap(), b"hello");
    write(&fs, inode, handle, b"world").unwrap();
    fs.fsync(ctx(), inode, true, handle).unwrap();
    assert_eq!(read(&fs, inode, handle).unwrap(), b"world");
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
    error(fs.getattr(ctx(), inode, None), libc::EBADF);
    error(read(&fs, inode, handle), libc::EBADF);
}

#[test]
fn negative_seek_data_and_hole_offsets_follow_the_host() {
    use std::os::fd::AsRawFd;
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"payload").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let inode = lookup(&fs, rw, c"file");
    let handle = open(&fs, inode, libc::O_RDONLY);
    let host = File::open(dir.0.join("file")).unwrap();
    for whence in [libc::SEEK_DATA, libc::SEEK_HOLE] {
        // SAFETY: the descriptor is owned by this test.
        assert!(unsafe { libc::lseek64(host.as_raw_fd(), -1, whence) } < 0);
        let expected = io::Error::last_os_error().raw_os_error().unwrap();
        error(
            fs.lseek(ctx(), inode, handle, (-1_i64) as u64, whence as u32),
            expected,
        );
    }
    error(fs.lseek(ctx(), inode, handle, 0, u32::MAX), libc::EINVAL);
    assert_eq!(
        fs.lseek(ctx(), inode, handle, 0, libc::SEEK_HOLE as u32)
            .unwrap(),
        7
    );
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
}

#[test]
fn cold_readdir_preserves_hardlink_identity_without_lookup_references() {
    let dir = Directory::new();
    fs::write(dir.0.join("a"), b"same").unwrap();
    fs::hard_link(dir.0.join("a"), dir.0.join("b")).unwrap();
    let fs = dir.backend();
    let (rw, ro, _) = roots(&fs);
    let handle = fs.opendir(ctx(), rw, 0).unwrap().0.unwrap();
    let mut entries = Vec::new();
    fs.readdir(ctx(), rw, handle, 4096, 0, |entry| {
        if entry.name != b"." && entry.name != b".." {
            entries.push(entry.ino);
        }
        Ok(1)
    })
    .unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0], entries[1],
        "cold READDIR must identify hardlinks"
    );
    fs.releasedir(ctx(), rw, 0, handle).unwrap();

    for name in [c"a", c"b"] {
        let entry = fs.lookup(ctx(), rw, name).unwrap();
        assert_eq!(entry.attr.st_ino, entries[0]);
        assert_eq!(
            fs.getattr(ctx(), entry.inode, None).unwrap().0.st_ino,
            entries[0]
        );
        fs.forget(ctx(), entry.inode, 1);
        error(fs.getattr(ctx(), entry.inode, None), libc::EBADF);
    }
    let readonly = fs.lookup(ctx(), ro, c"a").unwrap();
    assert_ne!(readonly.attr.st_ino, entries[0]);
    fs.forget(ctx(), readonly.inode, 1);
}

#[test]
fn syncfs_synchronizes_every_export_and_reports_an_unreadable_export_root() {
    let dir = Directory::new();
    let fs = dir.backend();
    fs.syncfs().unwrap();
    let unreadable_dir = Directory::new();
    let _cleanup = SearchableOnDrop(unreadable_dir.0.clone());
    fs::set_permissions(&unreadable_dir.0, fs::Permissions::from_mode(0o333)).unwrap();
    let unreadable = unreadable_dir.backend();
    error(unreadable.syncfs(), libc::EACCES);
}

#[test]
fn hardlinks_are_stable_and_share_identity_is_not_host_identity() {
    let dir = Directory::new();
    fs::write(dir.0.join("a"), b"same").unwrap();
    fs::hard_link(dir.0.join("a"), dir.0.join("b")).unwrap();
    let fs = dir.backend();
    let (rw, ro, _) = roots(&fs);
    let a = fs.lookup(ctx(), rw, c"a").unwrap();
    let b = fs.lookup(ctx(), rw, c"b").unwrap();
    let read_only = fs.lookup(ctx(), ro, c"a").unwrap();
    assert_eq!(a.inode, b.inode);
    assert_eq!(a.attr.st_ino, b.attr.st_ino);
    assert_ne!(a.inode, read_only.inode);
    assert_ne!(a.attr.st_ino, read_only.attr.st_ino);
    let linked = fs.link(ctx(), a.inode, rw, c"c").unwrap();
    assert_eq!(linked.inode, a.inode);
    assert_eq!(linked.attr.st_ino, a.attr.st_ino);
    let dh = fs.opendir(ctx(), rw, 0).unwrap().0.unwrap();
    let mut names = Vec::new();
    fs.readdir(ctx(), rw, dh, 4096, 0, |entry| {
        if entry.name != b"." && entry.name != b".." {
            names.push((entry.name.to_vec(), entry.ino));
        }
        Ok(1)
    })
    .unwrap();
    assert_eq!(names.len(), 3);
    assert!(names.iter().all(|(_, ino)| *ino == a.attr.st_ino));
    assert_eq!(lookup(&fs, rw, c"a"), a.inode);
    fs.forget(ctx(), a.inode, 4);
    error(fs.getattr(ctx(), a.inode, None), libc::EBADF);
}

#[test]
fn readonly_policy_isolated_even_for_identical_host_objects() {
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"original").unwrap();
    let fs = dir.backend();
    let (rw, ro, other) = roots(&fs);
    let writable = lookup(&fs, rw, c"file");
    let readonly = lookup(&fs, ro, c"file");
    for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
        error(fs.open(ctx(), readonly, false, flags as u32), libc::EROFS);
    }
    error(
        fs.create(ctx(), ro, c"new", 0o600, false, 0, 0, Extensions::default()),
        libc::EROFS,
    );
    error(
        fs.mkdir(ctx(), ro, c"directory", 0o700, 0, Extensions::default()),
        libc::EROFS,
    );
    error(
        fs.mknod(
            ctx(),
            ro,
            c"fifo",
            libc::S_IFIFO | 0o600,
            0,
            0,
            Extensions::default(),
        ),
        libc::EROFS,
    );
    error(
        fs.symlink(ctx(), c"target", ro, c"symlink", Extensions::default()),
        libc::EROFS,
    );
    error(fs.unlink(ctx(), ro, c"file"), libc::EROFS);
    error(fs.rmdir(ctx(), ro, c"file"), libc::EROFS);
    error(fs.rename(ctx(), ro, c"file", ro, c"new", 0), libc::EROFS);
    error(fs.link(ctx(), readonly, ro, c"new"), libc::EROFS);
    error(
        fs.setxattr(ctx(), readonly, c"user.test", b"value", 0),
        libc::EROFS,
    );
    error(fs.removexattr(ctx(), readonly, c"user.test"), libc::EROFS);
    let mut attr = fs.getattr(ctx(), readonly, None).unwrap().0;
    attr.st_size = 0;
    error(
        fs.setattr(ctx(), readonly, attr, None, SetattrValid::SIZE),
        libc::EROFS,
    );
    let handle_ro = open(&fs, readonly, libc::O_RDONLY);
    error(write(&fs, readonly, handle_ro, b"bad"), libc::EROFS);
    error(
        fs.fallocate(ctx(), readonly, handle_ro, 0, 0, 4096),
        libc::EROFS,
    );
    error(fs.access(ctx(), readonly, libc::W_OK as u32), libc::EROFS);
    let handle_rw = open(&fs, writable, libc::O_RDWR);
    error(fs.rename(ctx(), rw, c"file", other, c"new", 0), libc::EXDEV);
    error(fs.link(ctx(), writable, ro, c"new"), libc::EXDEV);
    error(
        fs.copyfilerange(ctx(), writable, handle_rw, 0, readonly, handle_ro, 0, 1, 0),
        libc::EXDEV,
    );
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"original");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    write(&fs, writable, handle_rw, b"writable").unwrap();
    assert_eq!(fs::read(dir.0.join("file")).unwrap(), b"writable");
}

#[test]
fn aggregate_tag_root_stays_read_only() {
    let dir = Directory::new();
    let fs = dir.backend();
    let _ = roots(&fs);
    // The mounted tag root lists exports only; writable access goes through one.
    error(
        fs.mkdir(ctx(), 1, c"new", 0o700, 0, Extensions::default()),
        libc::EROFS,
    );
    error(
        fs.create(ctx(), 1, c"new", 0o600, false, 0, 0, Extensions::default()),
        libc::EROFS,
    );
    error(
        fs.mknod(
            ctx(),
            1,
            c"new",
            libc::S_IFIFO | 0o600,
            0,
            0,
            Extensions::default(),
        ),
        libc::EROFS,
    );
    error(
        fs.symlink(ctx(), c"target", 1, c"new", Extensions::default()),
        libc::EROFS,
    );
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn invalid_operands_and_handle_associations_never_mutate_host() {
    let dir = Directory::new();
    fs::write(dir.0.join("a"), b"untouched").unwrap();
    fs::write(dir.0.join("b"), b"second").unwrap();
    let fs = dir.backend();
    let (rw, ro, _) = roots(&fs);
    let a = lookup(&fs, rw, c"a");
    let b = lookup(&fs, rw, c"b");
    let other_a = lookup(&fs, ro, c"a");
    let ha = open(&fs, a, libc::O_RDWR);
    let hb = open(&fs, b, libc::O_RDWR);
    error(fs.getattr(ctx(), a, Some(hb)), libc::EBADF);
    error(fs.getattr(ctx(), 1, Some(ha)), libc::EBADF);
    error(fs.getattr(ctx(), other_a, Some(ha)), libc::EBADF);
    let mut attr = fs.getattr(ctx(), a, None).unwrap().0;
    attr.st_size = 0;
    error(
        fs.setattr(ctx(), a, attr, Some(hb), SetattrValid::SIZE),
        libc::EBADF,
    );
    error(write(&fs, a, hb, b"bad"), libc::EBADF);
    error(fs.release(ctx(), a, 0, hb, false, false, None), libc::EBADF);
    error(
        fs.rename(
            ctx(),
            rw,
            c"a",
            rw,
            c"b",
            libc::RENAME_WHITEOUT | libc::RENAME_EXCHANGE,
        ),
        libc::EINVAL,
    );
    error(
        fs.rename(
            ctx(),
            rw,
            c"a",
            rw,
            c"b",
            libc::RENAME_EXCHANGE | libc::RENAME_NOREPLACE,
        ),
        libc::EINVAL,
    );
    error(fs.open(ctx(), a, false, u32::MAX), libc::EINVAL);
    for name in [c"", c"/absolute", c"nested/name", c"../outside"] {
        error(fs.lookup(ctx(), rw, name), libc::EINVAL);
        error(
            fs.create(ctx(), rw, name, 0o600, false, 0, 0, Extensions::default()),
            libc::EINVAL,
        );
        error(fs.rename(ctx(), rw, c"a", rw, name, 0), libc::EINVAL);
        error(fs.link(ctx(), a, rw, name), libc::EINVAL);
    }
    for name in [c".", c".."] {
        error(fs.unlink(ctx(), rw, name), libc::EINVAL);
    }
    error(fs.lookup(ctx(), rw, c".."), libc::EPERM);
    assert_eq!(fs::read(dir.0.join("a")).unwrap(), b"untouched");
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"second");
    assert_eq!(read(&fs, b, hb).unwrap(), b"second");
}

#[test]
fn reset_invalidates_node_and_handle_ids_but_pins_roots() {
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"data").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let old = lookup(&fs, rw, c"file");
    let old_handle = open(&fs, old, 0);
    let old_dir = fs.opendir(ctx(), rw, 0).unwrap().0.unwrap();
    fs.forget(ctx(), rw, u64::MAX);
    fs.forget(ctx(), 1, u64::MAX);
    assert_eq!(lookup(&fs, 1, c"rw"), rw);
    fs.destroy();
    fs.init(FsOptions::empty()).unwrap();
    assert_eq!(lookup(&fs, 1, c"rw"), rw);
    error(fs.getattr(ctx(), old, None), libc::EBADF);
    error(read(&fs, old, old_handle), libc::EBADF);
    error(
        fs.readdir(ctx(), rw, old_dir, 4096, 0, |_| Ok(1)),
        libc::EBADF,
    );
    let new = lookup(&fs, rw, c"file");
    let new_handle = open(&fs, new, 0);
    assert!(new > old);
    assert!(new_handle > old_handle);
    error(fs.getattr(ctx(), new, Some(old_handle)), libc::EBADF);
    assert_eq!(read(&fs, new, new_handle).unwrap(), b"data");
}

// Run process-wide limits and fd accounting in an isolated test process. The
// parent watchdog kills a stuck child instead of hanging the suite.
pub(super) fn isolated_fd_child(marker: &str) -> bool {
    if std::env::var_os(marker).is_some() {
        return true;
    }
    let name = std::thread::current().name().unwrap().to_owned();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env(marker, "1")
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "isolated fd test failed: {status}");
            return false;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("isolated fd test exceeded its watchdog");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn fd_count() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn populated_sessions_return_to_fd_baseline_after_destroy_and_drop() {
    if !isolated_fd_child("BOXLITE_FS_FD_BASELINE_CHILD") {
        return;
    }
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"retained data").unwrap();
    let before = fd_count();
    for _ in 0..16 {
        let partial = AggregateFs::new(vec![
            Share {
                name: "valid".into(),
                path: dir.0.clone(),
                read_only: false,
            },
            Share {
                name: "missing".into(),
                path: dir.0.join("absent"),
                read_only: false,
            },
        ]);
        error(partial, libc::ENOENT);
        assert_eq!(
            fd_count(),
            before,
            "later export failure leaked earlier backend"
        );
    }
    for _ in 0..16 {
        let fs = dir.backend();
        fs.init(FsOptions::empty()).unwrap();
        let baseline = fd_count();
        for _ in 0..8 {
            let (rw, _, _) = roots(&fs);
            for _ in 0..16 {
                let inode = lookup(&fs, rw, c"file");
                open(&fs, inode, libc::O_RDWR);
                fs.opendir(ctx(), rw, 0).unwrap();
            }
            assert!(fd_count() > baseline + 16, "session was not populated");
            fs.destroy();
            fs.init(FsOptions::empty()).unwrap();
            assert_eq!(fd_count(), baseline, "destroy leaked session descriptors");
        }
        // Drop a populated session as well as repeatedly destroyed sessions.
        let (rw, _, _) = roots(&fs);
        let inode = lookup(&fs, rw, c"file");
        open(&fs, inode, libc::O_RDWR);
        fs.opendir(ctx(), rw, 0).unwrap();
        drop(fs);
        assert_eq!(fd_count(), before, "backend drop leaked descriptors");
    }
}

#[test]
fn emfile_lookup_and_open_fail_cleanly_and_recover_in_isolated_process() {
    if !isolated_fd_child("BOXLITE_FS_EMFILE_CHILD") {
        return;
    }
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"still accessible").unwrap();
    fs::write(dir.0.join("unseen"), b"lookup target").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let inode = lookup(&fs, rw, c"file");
    let baseline = fd_count();
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: getrlimit initializes limit on success.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) },
        0
    );
    // SAFETY: getrlimit succeeded.
    let original = unsafe { limit.assume_init() };
    let limited = libc::rlimit {
        rlim_cur: original.rlim_cur.min(128),
        ..original
    };
    // SAFETY: only the isolated child changes its own soft fd limit.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limited) }, 0);
    let mut held = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                break;
            }
        }
    }
    let failed_open = fs.open(ctx(), inode, false, libc::O_RDWR as u32);
    let failed_lookup = fs.lookup(ctx(), rw, c"unseen");
    let share = || {
        vec![Share {
            name: "init".into(),
            path: dir.0.clone(),
            read_only: false,
        }]
    };
    let failed_root = AggregateFs::new(share());
    // One available descriptor lets construction open the export root, then
    // forces the auxiliary /proc/self/fd open to fail. Its root must be closed.
    drop(held.pop().unwrap());
    let failed_auxiliary = AggregateFs::new(share());
    drop(held);
    // Restore before assertions and fixture teardown.
    // SAFETY: the original soft limit did not exceed the unchanged hard limit.
    assert_eq!(
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
        0
    );
    error(failed_open, libc::EMFILE);
    error(failed_lookup, libc::EMFILE);
    error(failed_root, libc::EMFILE);
    error(failed_auxiliary, libc::EMFILE);
    assert_eq!(fd_count(), baseline, "failed operations leaked descriptors");
    let recovered = AggregateFs::new(share()).unwrap();
    drop(recovered);
    assert_eq!(
        fd_count(),
        baseline,
        "recovered constructor leaked descriptors"
    );
    let handle = open(&fs, inode, libc::O_RDONLY);
    assert_eq!(read(&fs, inode, handle).unwrap(), b"still accessible");
    let unseen = lookup(&fs, rw, c"unseen");
    let handle = open(&fs, unseen, libc::O_RDONLY);
    assert_eq!(read(&fs, unseen, handle).unwrap(), b"lookup target");
}

#[test]
fn duplicate_lookup_references_are_atomic_with_forget() {
    let dir = Directory::new();
    fs::write(dir.0.join("file"), b"data").unwrap();
    let fs = Arc::new(dir.backend());
    let (rw, _, _) = roots(&fs);
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            let fs = fs.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                lookup(&fs, rw, c"file")
            })
        })
        .collect();
    let inodes: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert!(inodes.iter().all(|inode| *inode == inodes[0]));
    let inode = inodes[0];
    for _ in 0..threads - 1 {
        fs.forget(ctx(), inode, 1);
        assert!(fs.getattr(ctx(), inode, None).is_ok());
    }
    fs.forget(ctx(), inode, 1);
    error(fs.getattr(ctx(), inode, None), libc::EBADF);
}

#[test]
fn readdirplus_rejected_entries_rollback_lookup_and_accept_non_utf8_names() {
    let dir = Directory::new();
    let name = vec![b'x', 0xff];
    fs::write(dir.0.join(OsString::from_vec(name.clone())), b"bytes").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let dh = fs.opendir(ctx(), rw, 0).unwrap().0.unwrap();
    let mut rejected = 0;
    fs.readdirplus(ctx(), rw, dh, 4096, 0, |dirent, entry| {
        if dirent.name == b"." || dirent.name == b".." {
            return Ok(1);
        }
        assert_eq!(dirent.name, name);
        assert_eq!(dirent.ino, entry.attr.st_ino);
        rejected = entry.inode;
        Ok(0)
    })
    .unwrap();
    assert_ne!(rejected, 0);
    error(fs.getattr(ctx(), rejected, None), libc::EBADF);
    let mut errored = 0;
    error(
        fs.readdirplus(ctx(), rw, dh, 4096, 0, |dirent, entry| {
            if dirent.name == b"." || dirent.name == b".." {
                return Ok(1);
            }
            errored = entry.inode;
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }),
        libc::ENOSPC,
    );
    error(fs.getattr(ctx(), errored, None), libc::EBADF);
    let inode = lookup(&fs, rw, &c(&name));
    let handle = open(&fs, inode, 0);
    assert_eq!(read(&fs, inode, handle).unwrap(), b"bytes");
}

#[test]
fn validates_share_names_and_preserves_symlink_contents_without_host_traversal() {
    let dir = Directory::new();
    for name in ["", ".", "..", "a/b", "nul\0name"] {
        error(
            AggregateFs::new(vec![Share {
                name: name.into(),
                path: dir.0.clone(),
                read_only: false,
            }]),
            libc::EINVAL,
        );
    }
    error(
        AggregateFs::new(vec![
            Share {
                name: "same".into(),
                path: dir.0.clone(),
                read_only: false,
            },
            Share {
                name: "same".into(),
                path: dir.0.clone(),
                read_only: true,
            },
        ]),
        libc::EEXIST,
    );
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let link = fs
        .symlink(ctx(), c"/etc/passwd", rw, c"link", Extensions::default())
        .unwrap();
    assert_eq!(fs.readlink(ctx(), link.inode).unwrap(), b"/etc/passwd");
    error(fs.open(ctx(), link.inode, false, 0), libc::ELOOP);
    error(
        fs.access(ctx(), link.inode, libc::R_OK as u32),
        libc::EOPNOTSUPP,
    );
    error(
        fs.link(ctx(), link.inode, rw, c"hardlink"),
        libc::EOPNOTSUPP,
    );
    error(
        fs.getxattr(ctx(), link.inode, c"user.test", 0),
        libc::EOPNOTSUPP,
    );
    assert!(!dir.0.join("hardlink").exists());
    error(fs.lookup(ctx(), link.inode, c"child"), libc::ENOTDIR);
    error(
        fs.create(
            ctx(),
            rw,
            c"link",
            0o600,
            false,
            libc::O_TRUNC as u32,
            0,
            Extensions::default(),
        ),
        libc::ELOOP,
    );
    error(
        fs.mkdir(ctx(), 1, c"new", 0o700, 0, Extensions::default()),
        libc::EROFS,
    );
    let handle = fs.opendir(ctx(), 1, 0).unwrap().0.unwrap();
    let mut names = Vec::new();
    fs.readdir(ctx(), 1, handle, 4096, 0, |entry| {
        names.push(entry.name.to_vec());
        Ok(1)
    })
    .unwrap();
    assert_eq!(
        names,
        vec![
            b".".to_vec(),
            b"..".to_vec(),
            b"rw".to_vec(),
            b"ro".to_vec(),
            b"other".to_vec()
        ]
    );
}

#[test]
fn real_file_metadata_directory_and_copy_operations() {
    let dir = Directory::new();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let subdir = fs
        .mkdir(ctx(), rw, c"subdir", 0o700, 0, Extensions::default())
        .unwrap();
    let (source, source_handle) = create(&fs, subdir.inode, c"source");
    let (target, target_handle) = create(&fs, subdir.inode, c"target");
    write(&fs, source, source_handle, b"payload").unwrap();
    assert_eq!(
        fs.copyfilerange(
            ctx(),
            source,
            source_handle,
            0,
            target,
            target_handle,
            0,
            7,
            0
        )
        .unwrap(),
        7
    );
    assert_eq!(read(&fs, target, target_handle).unwrap(), b"payload");
    assert_eq!(
        fs.lseek(ctx(), target, target_handle, 0, libc::SEEK_END as u32)
            .unwrap(),
        7
    );
    let mut attr = fs.getattr(ctx(), target, Some(target_handle)).unwrap().0;
    attr.st_size = 3;
    attr.st_mode = 0o640;
    let changed = fs
        .setattr(
            ctx(),
            target,
            attr,
            Some(target_handle),
            SetattrValid::SIZE | SetattrValid::MODE,
        )
        .unwrap()
        .0;
    assert_eq!(changed.st_size, 3);
    assert_eq!(changed.st_mode & 0o777, 0o640);
    assert_eq!(read(&fs, target, target_handle).unwrap(), b"pay");
    fs.flush(ctx(), target, target_handle, 0).unwrap();
    fs.access(ctx(), target, libc::R_OK as u32).unwrap();
    assert!(fs.statfs(ctx(), target).unwrap().f_bsize > 0);
    let directory_handle = fs.opendir(ctx(), subdir.inode, 0).unwrap().0.unwrap();
    fs.fsyncdir(ctx(), subdir.inode, false, directory_handle)
        .unwrap();
    fs.releasedir(ctx(), subdir.inode, 0, directory_handle)
        .unwrap();
    fs.unlink(ctx(), subdir.inode, c"source").unwrap();
    fs.unlink(ctx(), subdir.inode, c"target").unwrap();
    fs.rmdir(ctx(), rw, c"subdir").unwrap();
    assert!(!dir.0.join("subdir").exists());
}

#[test]
fn rename_noreplace_and_exchange_preserve_host_semantics() {
    let dir = Directory::new();
    fs::write(dir.0.join("a"), b"a").unwrap();
    fs::write(dir.0.join("b"), b"b").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    error(
        fs.rename(ctx(), rw, c"a", rw, c"b", libc::RENAME_NOREPLACE),
        libc::EEXIST,
    );
    assert_eq!(fs::read(dir.0.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"b");
    fs.rename(ctx(), rw, c"a", rw, c"b", libc::RENAME_EXCHANGE)
        .unwrap();
    assert_eq!(fs::read(dir.0.join("a")).unwrap(), b"b");
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"a");
}

#[test]
fn rename_whiteout_leaves_a_character_device_placeholder() {
    let dir = Directory::new();
    fs::write(dir.0.join("a"), b"payload").unwrap();
    let fs = dir.backend();
    let (rw, ro, _) = roots(&fs);
    fs.rename(ctx(), rw, c"a", rw, c"b", libc::RENAME_WHITEOUT)
        .unwrap();
    assert_eq!(fs::read(dir.0.join("b")).unwrap(), b"payload");
    let placeholder = lookup(&fs, rw, c"a");
    let (mut attr, _) = fs.getattr(ctx(), placeholder, None).unwrap();
    assert_eq!(attr.st_mode & libc::S_IFMT, libc::S_IFCHR);
    assert_eq!(attr.st_rdev, 0);
    // Whiteouts are device nodes, so their metadata still changes.
    attr.st_mode = libc::S_IFCHR | 0o600;
    fs.setattr(ctx(), placeholder, attr, None, SetattrValid::MODE)
        .unwrap();
    // The placeholder is a device node, so its data cannot be opened.
    error(
        fs.open(ctx(), placeholder, false, libc::O_RDONLY as u32),
        libc::EOPNOTSUPP,
    );
    error(
        fs.rename(ctx(), ro, c"b", ro, c"c", libc::RENAME_WHITEOUT),
        libc::EROFS,
    );
}

#[test]
fn create_existing_file_uses_opened_identity_and_rejects_special_files() {
    let dir = Directory::new();
    fs::write(dir.0.join("existing"), b"old").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let original = lookup(&fs, rw, c"existing");
    let (opened, handle) = create(&fs, rw, c"existing");
    assert_eq!(opened, original);
    write(&fs, opened, handle, b"new").unwrap();
    assert_eq!(fs::read(dir.0.join("existing")).unwrap(), b"new");
    error(
        fs.create(
            ctx(),
            rw,
            c"existing",
            0o600,
            false,
            (libc::O_RDWR | libc::O_EXCL) as u32,
            0,
            Extensions::default(),
        ),
        libc::EEXIST,
    );
    // MKNOD reaches the host for FIFOs; data opens stay unsupported.
    let fifo = fs
        .mknod(
            ctx(),
            rw,
            c"fifo",
            libc::S_IFIFO | 0o600,
            0,
            0,
            Extensions::default(),
        )
        .unwrap();
    assert_eq!(fifo.attr.st_mode & libc::S_IFMT, libc::S_IFIFO);
    assert!(dir.0.join("fifo").exists());
    // Opening a FIFO, guest-made or preexisting, must not block the VMM.
    error(
        fs.open(ctx(), fifo.inode, false, libc::O_RDWR as u32),
        libc::EOPNOTSUPP,
    );
    error(
        fs.create(
            ctx(),
            rw,
            c"fifo",
            0o600,
            false,
            libc::O_WRONLY as u32,
            0,
            Extensions::default(),
        ),
        libc::EOPNOTSUPP,
    );
    fs.unlink(ctx(), rw, c"fifo").unwrap();
}

#[test]
fn guest_creation_modes_ignore_host_umask_in_an_isolated_process() {
    const CHILD: &str = "BOXLITE_FS_BACKEND_MODE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = std::thread::current()
            .name()
            .expect("libtest names test threads")
            .to_owned();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    // The child runs only this test. Never change umask in the parallel parent
    // test process; a restrictive mask also proves modes are restored via FDs.
    struct RestoreUmask(libc::mode_t);
    impl Drop for RestoreUmask {
        fn drop(&mut self) {
            // SAFETY: only the isolated child changes its process umask.
            unsafe {
                libc::umask(self.0);
            }
        }
    }
    // Restore before process teardown so coverage output is not created mode 000.
    // SAFETY: the child executes exactly one test, never parallel test threads.
    let _restore_umask = RestoreUmask(unsafe { libc::umask(0o777) });
    let dir = Directory::new();
    // Our fixture directory itself was created under the restrictive mask.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let (regular, handle, _) = fs
        .create(
            ctx(),
            rw,
            c"regular",
            0o666,
            false,
            libc::O_RDWR as u32,
            0o027,
            Extensions::default(),
        )
        .unwrap();
    assert_eq!(regular.attr.st_mode & 0o777, 0o640);
    assert_eq!(
        fs::metadata(dir.0.join("regular"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    let directory = fs
        .mkdir(ctx(), rw, c"directory", 0o777, 0o027, Extensions::default())
        .unwrap();
    assert_eq!(directory.attr.st_mode & 0o777, 0o750);
    let node = fs
        .mknod(
            ctx(),
            rw,
            c"node",
            libc::S_IFREG | 0o666,
            0,
            0o027,
            Extensions::default(),
        )
        .unwrap();
    assert_eq!(node.attr.st_mode & 0o777, 0o640);
    fs::set_permissions(dir.0.join("regular"), fs::Permissions::from_mode(0o604)).unwrap();
    fs.create(
        ctx(),
        rw,
        c"regular",
        0o777,
        false,
        libc::O_RDWR as u32,
        0,
        Extensions::default(),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(dir.0.join("regular"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o604
    );
    fs.release(ctx(), regular.inode, 0, handle.unwrap(), false, false, None)
        .unwrap();
}

#[test]
fn readdirplus_dot_entries_do_not_pin_forgotten_directories() {
    let dir = Directory::new();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let parent = fs
        .mkdir(ctx(), rw, c"parent", 0o700, 0, Extensions::default())
        .unwrap()
        .inode;
    let child = fs
        .mkdir(ctx(), parent, c"child", 0o700, 0, Extensions::default())
        .unwrap()
        .inode;
    let dh = fs.opendir(ctx(), child, 0).unwrap().0.unwrap();
    fs.readdirplus(ctx(), child, dh, 4096, 0, |dirent, _| {
        assert!(dirent.name == b"." || dirent.name == b"..");
        Ok(1)
    })
    .unwrap();
    fs.releasedir(ctx(), child, 0, dh).unwrap();
    fs.rmdir(ctx(), parent, c"child").unwrap();
    fs.forget(ctx(), child, 1);
    error(fs.getattr(ctx(), child, None), libc::EBADF);
    fs.rmdir(ctx(), rw, c"parent").unwrap();
    fs.forget(ctx(), parent, 1);
    error(fs.getattr(ctx(), parent, None), libc::EBADF);
}

fn parity_nested_directory_entries(plus: bool) {
    let dir = Directory::new();
    fs::create_dir_all(dir.0.join("parent/child")).unwrap();
    fs::write(dir.0.join("parent/child/payload"), b"bytes").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let parent = lookup(&fs, rw, c"parent");
    let child = lookup(&fs, parent, c"child");
    let handle = fs.opendir(ctx(), child, 0).unwrap().0.unwrap();
    let list = |offset, limit| {
        let mut entries = Vec::new();
        let mut add = |entry: DirEntry<'_>| {
            if entries.len() == limit {
                return Ok(0);
            }
            entries.push((entry.name.to_vec(), entry.ino, entry.offset));
            Ok(if plus { 160 } else { 32 })
        };
        let size = if plus { 160 } else { 32 } * limit as u32;
        if plus {
            fs.readdirplus(ctx(), child, handle, size, offset, |dirent, entry| {
                assert_eq!(dirent.ino, entry.inode);
                assert_eq!(dirent.ino, entry.attr.st_ino);
                add(dirent)
            })
            .unwrap();
        } else {
            fs.readdir(ctx(), child, handle, size, offset, add).unwrap();
        }
        entries
    };
    let all = list(0, 8);
    let mut names: Vec<_> = all.iter().map(|entry| entry.0.as_slice()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [b".".as_slice(), b"..".as_slice(), b"payload".as_slice()]
    );
    assert_eq!(all[0], (b".".to_vec(), child, 1));
    assert_eq!(all[1], (b"..".to_vec(), parent, 2));
    assert_eq!(list(0, 1), all[..1]);
    assert_eq!(list(1, 1), all[1..2]);
    assert_eq!(list(2, 1), all[2..]);
    assert!(all[2].2 > 2);
    assert!(list(all[2].2, 1).is_empty());
    fs.releasedir(ctx(), child, 0, handle).unwrap();
}

#[test]
fn parity_nested_readdir_includes_guest_parent_and_resumes_after_dot_cookies() {
    parity_nested_directory_entries(false);
}

#[test]
fn parity_nested_readdirplus_includes_guest_parent_and_resumes_after_dot_cookies() {
    parity_nested_directory_entries(true);
}

#[test]
fn parity_nonsearchable_directory_omits_unverifiable_parent_without_failing() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    const CHILD: &str = "BOXLITE_FS_PARITY_NONSEARCH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1");
        if ctx().uid == 0 {
            command.gid(65534).uid(65534);
        }
        assert!(command.status().unwrap().success(), "non-root child failed");
        return;
    }
    assert_ne!(ctx().uid, 0, "permission check requires a non-root process");
    let dir = Directory::new();
    let path = dir.0.join("child");
    fs::create_dir(&path).unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let child = lookup(&fs, rw, c"child");
    let handle = fs.opendir(ctx(), child, 0).unwrap().0.unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let mut plain = Vec::new();
    let result = fs.readdir(ctx(), child, handle, 4096, 0, |entry| {
        plain.push(entry.name.to_vec());
        Ok(1)
    });
    let mut plus = Vec::new();
    let plus_result = fs.readdirplus(ctx(), child, handle, 4096, 0, |entry, _| {
        plus.push(entry.name.to_vec());
        Ok(1)
    });
    // Restore search permission even when the operation under test failed.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
    plus_result.unwrap();
    assert_eq!(plain, [b".".to_vec()]);
    assert_eq!(plus, [b".".to_vec()]);
    fs.releasedir(ctx(), child, 0, handle).unwrap();
}

use std::os::unix::fs::PermissionsExt;

struct SearchableOnDrop(PathBuf);
impl Drop for SearchableOnDrop {
    fn drop(&mut self) {
        fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

fn parity_acl(mask: u16) -> Vec<u8> {
    let mut acl = 2_u32.to_le_bytes().to_vec();
    // Linux POSIX ACL xattr v2: tag:u16, permissions:u16, id:u32.
    for (tag, permissions, id) in [
        (0x01_u16, 7_u16, u32::MAX),
        // The named entry must use a mapped UID even in a single-user namespace.
        (0x02, 5, ctx().uid),
        (0x04, 5, u32::MAX),
        (0x10, mask, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&permissions.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    acl
}

fn parity_inherited_acl(create: impl Fn(&AggregateFs, u64, &CStr, u32) -> libc::stat64) {
    use std::os::unix::ffi::OsStrExt;
    for parent_mode in [0o755, 0o333] {
        let dir = Directory::new();
        let parent_path = dir.0.join("parent");
        fs::create_dir(&parent_path).unwrap();
        let _cleanup = SearchableOnDrop(parent_path.clone());
        let acl = parity_acl(5);
        let path = c(parent_path.as_os_str().as_bytes());
        // SAFETY: both C strings and the ACL bytes remain valid for the syscall.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"system.posix_acl_default".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(
            result,
            0,
            "install default ACL: {}",
            io::Error::last_os_error()
        );
        let fs = dir.backend();
        let (rw, _, _) = roots(&fs);
        let parent = lookup(&fs, rw, c"parent");
        fs::set_permissions(&parent_path, fs::Permissions::from_mode(parent_mode)).unwrap();
        for (name, umask, expected_mode, acl_mask) in
            [(c"mask022", 0o022, 0o750, 5), (c"mask077", 0o077, 0o700, 0)]
        {
            let attr = create(&fs, parent, name, umask);
            assert_eq!(attr.st_mode & 0o777, expected_mode);
            let child_path = parent_path.join(name.to_str().unwrap());
            assert_eq!(
                fs::metadata(&child_path).unwrap().permissions().mode() & 0o777,
                expected_mode
            );
            let child_path = c(child_path.as_os_str().as_bytes());
            let mut inherited = [0_u8; 128];
            // SAFETY: the C strings and writable output buffer outlive the syscall.
            let length = unsafe {
                libc::getxattr(
                    child_path.as_ptr(),
                    c"system.posix_acl_access".as_ptr(),
                    inherited.as_mut_ptr().cast(),
                    inherited.len(),
                )
            };
            assert!(
                length >= 0,
                "read inherited ACL: {}",
                io::Error::last_os_error()
            );
            assert_eq!(&inherited[..length as usize], parity_acl(acl_mask));
        }
    }
}

#[test]
fn parity_create_preserves_default_acl_and_applies_guest_umask() {
    parity_inherited_acl(|fs, parent, name, umask| {
        let (entry, handle, _) = fs
            .create(
                ctx(),
                parent,
                name,
                0o777,
                false,
                libc::O_RDWR as u32,
                umask,
                Extensions::default(),
            )
            .unwrap();
        fs.release(ctx(), entry.inode, 0, handle.unwrap(), false, false, None)
            .unwrap();
        entry.attr
    });
}

#[test]
fn parity_mkdir_preserves_default_acl_and_applies_guest_umask() {
    parity_inherited_acl(|fs, parent, name, umask| {
        fs.mkdir(ctx(), parent, name, 0o777, umask, Extensions::default())
            .unwrap()
            .attr
    });
}

#[test]
fn parity_mknod_preserves_default_acl_and_applies_guest_umask() {
    parity_inherited_acl(|fs, parent, name, umask| {
        fs.mknod(
            ctx(),
            parent,
            name,
            libc::S_IFREG | 0o777,
            0,
            umask,
            Extensions::default(),
        )
        .unwrap()
        .attr
    });
}

#[test]
fn parity_mknod_fifo_preserves_default_acl_and_applies_guest_umask() {
    parity_inherited_acl(|fs, parent, name, umask| {
        fs.mknod(
            ctx(),
            parent,
            name,
            libc::S_IFIFO | 0o777,
            0,
            umask,
            Extensions::default(),
        )
        .unwrap()
        .attr
    });
}

fn parity_thread_caps() -> u64 {
    let status = fs::read_to_string("/proc/thread-self/status").unwrap();
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:\t"))
        .expect("thread status includes CapEff");
    u64::from_str_radix(effective.trim(), 16).unwrap()
}

#[test]
fn parity_privilege_clearing_write_changes_bytes_clears_setuid_and_restores_thread_caps() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Directory::new();
    let path = dir.0.join("file");
    fs::write(&path, b"before").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let inode = lookup(&fs, rw, c"file");
    let handle = open(&fs, inode, libc::O_RDWR);
    let caps = parity_thread_caps();
    // A kernel privilege-clearing flag and a writeback carry the same duty.
    for (delayed_write, kill_priv) in [(false, true), (true, false)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o4755)).unwrap();
        let result = fs.write(
            ctx(),
            inode,
            handle,
            Input(Cursor::new(b"after!".to_vec())),
            6,
            0,
            None,
            delayed_write,
            kill_priv,
            0,
        );
        assert_eq!(parity_thread_caps(), caps);
        assert_eq!(result.unwrap(), 6);
        assert_eq!(fs::read(&path).unwrap(), b"after!");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o4000,
            0
        );
    }
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
}

#[test]
fn parity_privilege_clearing_write_drops_fsetid_through_io_and_restores_on_error_in_user_namespace()
{
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "BOXLITE_FS_PARITY_FSETID_CHILD";
    const CAP_FSETID: u64 = 1 << 4;
    if std::env::var_os(CHILD).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new("unshare")
            .arg("-Ur")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .status()
            .expect("start isolated user namespace");
        assert!(
            status.success(),
            "user namespace setup or test failed: {status}"
        );
        return;
    }
    let caps = parity_thread_caps();
    assert_ne!(
        caps & CAP_FSETID,
        0,
        "namespace must grant actual CAP_FSETID"
    );
    struct RacingInput<'a> {
        input: Input,
        path: &'a std::path::Path,
        readonly: Option<&'a File>,
        entered: &'a mut bool,
    }
    impl Read for RacingInput<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.input.read(bytes)
        }
    }
    impl ZeroCopyReader for RacingInput<'_> {
        fn read_to(
            &mut self,
            file: &File,
            count: usize,
            offset: u64,
            append: bool,
        ) -> io::Result<usize> {
            *self.entered = true;
            assert_eq!(parity_thread_caps() & CAP_FSETID, 0);
            // Reintroduce setuid inside the write interval: pre-write chmod alone
            // cannot clear this bit. The real write must run without CAP_FSETID.
            fs::set_permissions(self.path, fs::Permissions::from_mode(0o4755))?;
            self.input
                .read_to(self.readonly.unwrap_or(file), count, offset, append)
        }
    }
    let dir = Directory::new();
    let path = dir.0.join("file");
    fs::write(&path, b"before").unwrap();
    let readonly = File::open(&path).unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let inode = lookup(&fs, rw, c"file");
    let handle = open(&fs, inode, libc::O_RDWR);
    // A writeback carries no caller credentials, so it clears privileges like
    // a kernel-flagged write does.
    for (delayed_write, kill_priv) in [(false, true), (true, false)] {
        for fail in [false, true] {
            let mut entered = false;
            let result = fs.write(
                ctx(),
                inode,
                handle,
                RacingInput {
                    input: Input(Cursor::new(b"after!".to_vec())),
                    path: &path,
                    readonly: fail.then_some(&readonly),
                    entered: &mut entered,
                },
                6,
                0,
                None,
                delayed_write,
                kill_priv,
                0,
            );
            assert_eq!(
                parity_thread_caps(),
                caps,
                "restore all effective capabilities"
            );
            if fail {
                error(result, libc::EBADF);
            } else {
                assert_eq!(result.unwrap(), 6);
                assert_eq!(fs::read(&path).unwrap(), b"after!");
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o4000,
                    0
                );
            }
            assert!(
                entered,
                "privilege-clearing request must reach actual file I/O"
            );
        }
    }
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
}

#[test]
#[ignore = "requires root or subordinate UID/GID ranges and newuidmap/newgidmap"]
fn parity_foreign_owned_setuid_write_without_fowner() {
    use caps::{CapSet, Capability};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    if ctx().uid != 0 {
        let name = std::thread::current().name().unwrap().to_owned();
        let status = std::process::Command::new("unshare")
            .args(["--map-auto", "--map-root-user"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture"])
            .status()
            .expect("start a user namespace with multiple mapped owners");
        assert!(status.success(), "foreign-owner test failed: {status}");
        return;
    }

    let dir = Directory::new();
    let path = dir.0.join("foreign");
    fs::write(&path, b"before").unwrap();
    let file = File::options().read(true).write(true).open(&path).unwrap();
    // Both identities are mapped, so ownership and capability checks exercise
    // a foreign inode rather than the unmapped overflow identity.
    // SAFETY: file owns a valid descriptor, and uid/gid 1 are mapped by unshare.
    assert_eq!(unsafe { libc::fchown(file.as_raw_fd(), 1, 1) }, 0);
    assert_eq!(fs::metadata(&path).unwrap().uid(), 1);
    assert_eq!(ctx().uid, 0);
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let inode = lookup(&fs, rw, c"foreign");
    let original = caps::read(None, CapSet::Effective).unwrap();
    let writer_caps = std::collections::HashSet::from([Capability::CAP_FSETID]);

    for (delayed_write, kill_priv) in [(false, true), (true, false)] {
        // Setup retains CAP_FOWNER; the backend gets only CAP_FSETID and must
        // let the host write clear setuid without a chmod of the foreign file.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o4777)).unwrap();
        caps::set(None, CapSet::Effective, &writer_caps).unwrap();
        let handle = open(&fs, inode, libc::O_RDWR);
        assert_eq!(caps::read(None, CapSet::Effective).unwrap(), writer_caps);
        assert_eq!(
            fs::set_permissions(&path, fs::Permissions::from_mode(0o4777))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        let result = fs.write(
            ctx(),
            inode,
            handle,
            Input(Cursor::new(b"after!".to_vec())),
            6,
            0,
            None,
            delayed_write,
            kill_priv,
            0,
        );
        let restored = caps::read(None, CapSet::Effective).unwrap();
        caps::set(None, CapSet::Effective, &original).unwrap();
        assert_eq!(restored, writer_caps);
        assert_eq!(result.unwrap(), 6);
        assert_eq!(fs::read(&path).unwrap(), b"after!");
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.uid(), 1);
        assert_eq!(metadata.mode() & 0o4000, 0);
        fs.release(ctx(), inode, 0, handle, false, false, None)
            .unwrap();
    }
}

#[test]
fn setattr_metadata_and_truncate_do_not_require_read_permission() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Directory::new();
    fs::write(dir.0.join("owned"), b"truncate this").unwrap();
    let fs = dir.backend();
    let (rw, _, _) = roots(&fs);
    let node = lookup(&fs, rw, c"owned");
    let mut attr = fs.getattr(ctx(), node, None).unwrap().0;
    attr.st_mode = 0;
    fs.setattr(ctx(), node, attr, None, SetattrValid::MODE)
        .unwrap();
    attr.st_mode = 0o200;
    let restore = fs.setattr(ctx(), node, attr, None, SetattrValid::MODE);
    // Always leave cleanup possible, including when the pre-fix request failed.
    fs::set_permissions(dir.0.join("owned"), fs::Permissions::from_mode(0o200)).unwrap();
    restore.unwrap();
    attr.st_size = 3;
    fs.setattr(ctx(), node, attr, None, SetattrValid::SIZE)
        .unwrap();
    assert_eq!(fs::metadata(dir.0.join("owned")).unwrap().len(), 3);
    attr.st_mode = 0o600;
    fs.setattr(ctx(), node, attr, None, SetattrValid::MODE)
        .unwrap();
    assert_eq!(fs::read(dir.0.join("owned")).unwrap(), b"tru");
}

#[test]
fn fsync_propagates_host_sync_failure_instead_of_reporting_durability() {
    // procfs supplies a real regular file whose synchronization is unsupported.
    // This exercises the syscall error path without replacing the backend.
    let fs = AggregateFs::new(vec![Share {
        name: "proc".into(),
        path: "/proc".into(),
        read_only: true,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"proc");
    let inode = lookup(&fs, root, c"version");
    let handle = open(&fs, inode, libc::O_RDONLY);
    error(fs.fsync(ctx(), inode, false, handle), libc::EINVAL);
    error(fs.fsync(ctx(), inode, true, handle), libc::EINVAL);
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
}

#[test]
fn forgotten_file_churn_reclaims_export_file_descriptors() {
    let directory = Directory::new();
    let fs = directory.backend();
    let (root, _, _) = roots(&fs);
    let owned_fds = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target.starts_with(&directory.0))
            .count()
    };
    let pinned_roots = owned_fds();
    for index in 0..300 {
        let name = CString::new(format!("transient-{index}")).unwrap();
        let (inode, handle) = create(&fs, root, &name);
        write(&fs, inode, handle, b"retained until release").unwrap();
        fs.unlink(ctx(), root, &name).unwrap();
        fs.forget(ctx(), inode, u64::MAX);
        assert_eq!(read(&fs, inode, handle).unwrap(), b"retained until release");
        fs.release(ctx(), inode, 0, handle, false, false, None)
            .unwrap();
        error(fs.getattr(ctx(), inode, None), libc::EBADF);
    }
    assert_eq!(owned_fds(), pinned_roots);
}

#[test]
fn plain_readdir_skips_an_entry_removed_after_getdents() {
    let directory = Directory::new();
    fs::write(directory.0.join("first"), b"one").unwrap();
    fs::write(directory.0.join("second"), b"two").unwrap();
    let fs = directory.backend();
    let (root, _, _) = roots(&fs);
    let handle = fs.opendir(ctx(), root, 0).unwrap().0.unwrap();
    let mut observed = Vec::new();
    let result = fs.readdir(ctx(), root, handle, 4096, 0, |entry| {
        if entry.name == b"." || entry.name == b".." {
            return Ok(1);
        }
        // Both records are already in the backend's getdents buffer. Delete
        // the other name before the aggregate resolves that buffered record.
        if observed.is_empty() {
            let other = if entry.name == b"first" {
                "second"
            } else {
                "first"
            };
            fs::remove_file(directory.0.join(other)).unwrap();
        }
        observed.push(OsString::from_vec(entry.name.to_vec()));
        Ok(1)
    });
    result.unwrap();
    let surviving: Vec<_> = fs::read_dir(&directory.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(observed, surviving);
    assert_eq!(observed.len(), 1);
    fs.releasedir(ctx(), root, 0, handle).unwrap();
}

#[test]
fn renamed_export_directory_never_exposes_its_new_host_parent() {
    let directory = Directory::new();
    let outside = Directory::new();
    fs::create_dir(directory.0.join("child")).unwrap();
    fs::write(directory.0.join("child/retained"), b"authorized object").unwrap();
    fs::write(outside.0.join("secret"), b"not exported").unwrap();
    let fs = directory.backend();
    let (root, _, _) = roots(&fs);
    let child = lookup(&fs, root, c"child");
    let retained = lookup(&fs, child, c"retained");
    let handle = open(&fs, retained, libc::O_RDONLY);
    fs::rename(directory.0.join("child"), outside.0.join("moved")).unwrap();
    assert_eq!(read(&fs, retained, handle).unwrap(), b"authorized object");
    error(fs.lookup(ctx(), child, c".."), libc::EPERM);
    let dh = fs.opendir(ctx(), child, 0).unwrap().0.unwrap();
    fs.readdirplus(ctx(), child, dh, 4096, 0, |entry, _| {
        assert_ne!(
            entry.name, b"..",
            "listing must not resolve the new host parent"
        );
        assert_ne!(entry.name, b"secret");
        Ok(1)
    })
    .unwrap();
    fs.releasedir(ctx(), child, 0, dh).unwrap();
    fs.release(ctx(), retained, 0, handle, false, false, None)
        .unwrap();
}

#[test]
fn synthetic_root_xattr_queries_report_unsupported_not_invalid_inode() {
    let directory = Directory::new();
    let fs = directory.backend();
    error(fs.getxattr(ctx(), 1, c"user.absent", 0), libc::EOPNOTSUPP);
    error(fs.listxattr(ctx(), 1, 0), libc::EOPNOTSUPP);
    assert_eq!(
        fs.getattr(ctx(), 1, None).unwrap().0.st_mode & libc::S_IFMT,
        libc::S_IFDIR
    );
}

#[test]
fn registers_and_removes_exports_at_runtime() {
    let dir = Directory::new();
    let fs = dir.backend();

    // A directory no guest has seen becomes resolvable without a reset, and
    // its own read-only policy applies to it.
    let late = fs
        .register(Share {
            name: "late".into(),
            path: dir.0.clone(),
            read_only: true,
        })
        .unwrap();
    let found = fs.lookup(ctx(), 1, c"late").unwrap();
    assert_eq!(found.inode, late);
    error(
        fs.mkdir(ctx(), late, c"sub", 0o755, 0, Extensions::default()),
        libc::EROFS,
    );

    // Removal retires the name only: the seeded shares still resolve.
    fs.remove("late").unwrap();
    error(fs.lookup(ctx(), 1, c"late"), libc::ENOENT);
    error(fs.remove("late"), libc::ENOENT);
    fs.lookup(ctx(), 1, c"rw").unwrap();

    // The name is free again; the new export is a distinct identity with its
    // own policy.
    let again = fs
        .register(Share {
            name: "late".into(),
            path: dir.0.clone(),
            read_only: false,
        })
        .unwrap();
    assert_ne!(again, late);
    fs.mkdir(ctx(), again, c"sub", 0o755, 0, Extensions::default())
        .unwrap();
}

#[test]
fn rejects_duplicate_names_and_mutations_after_close() {
    let dir = Directory::new();
    let fs = dir.backend();
    error(
        fs.register(Share {
            name: "rw".into(),
            path: dir.0.clone(),
            read_only: false,
        }),
        libc::EEXIST,
    );
    fs.destroy();
    fs.register(Share {
        name: "fresh".into(),
        path: dir.0.clone(),
        read_only: false,
    })
    .unwrap();
    fs.remove("fresh").unwrap();
    fs.close();
    error(
        fs.register(Share {
            name: "after-close".into(),
            path: dir.0.clone(),
            read_only: false,
        }),
        libc::ENODEV,
    );
    error(fs.remove("rw"), libc::ENODEV);
    fs.init(FsOptions::empty()).unwrap();
    error(
        fs.register(Share {
            name: "after-reinit".into(),
            path: dir.0.clone(),
            read_only: false,
        }),
        libc::ENODEV,
    );
    error(fs.remove("rw"), libc::ENODEV);
}

#[test]
fn entries_expire_immediately_so_guest_caches_never_mask_deletions() {
    let dir = Directory::new();
    let fs = dir.backend();
    // Zero entry and attribute timeouts keep the guest kernel from caching
    // lookups: a removed export name resolves to ENOENT on the next lookup
    // instead of a stale dentry, and a re-registered name resolves to its
    // new identity. Verified against removal in
    // registers_and_removes_exports_at_runtime.
    let root = fs.lookup(ctx(), 1, c"rw").unwrap();
    assert_eq!(root.entry_timeout, std::time::Duration::ZERO);
    assert_eq!(root.attr_timeout, std::time::Duration::ZERO);
    let entry = fs.lookup(ctx(), root.inode, c"agents").unwrap_or_else(|_| {
        fs.create(
            ctx(),
            root.inode,
            c"agents",
            0o600,
            false,
            libc::O_RDWR as u32,
            0,
            Extensions::default(),
        )
        .unwrap()
        .0
    });
    assert_eq!(entry.entry_timeout, std::time::Duration::ZERO);
    assert_eq!(entry.attr_timeout, std::time::Duration::ZERO);
}

#[test]
fn removed_export_keeps_open_references_until_released() {
    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: dir.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = fs.lookup(ctx(), 1, c"share").unwrap().inode;
    let entry = fs.lookup(ctx(), root, c"data").unwrap();
    let handle = open(&fs, entry.inode, libc::O_RDWR);
    let (dir_handle, _) = fs.opendir(ctx(), root, 0).unwrap();
    let dir_handle = dir_handle.unwrap();

    // The name stops resolving, while the open file and directory handles
    // keep serving their backend.
    fs.remove("share").unwrap();
    error(fs.lookup(ctx(), 1, c"share"), libc::ENOENT);
    assert_eq!(read(&fs, entry.inode, handle).unwrap(), b"payload");
    // The helper writes at offset 0: the byte lands in front of the payload,
    // proving the write reached the host file through the old handle.
    write(&fs, entry.inode, handle, b"!").unwrap();
    assert_eq!(fs::read(dir.0.join("data")).unwrap(), b"!ayload");
    super::linux_tests::reset_syncfs_calls();
    fs.syncfs().unwrap();
    assert_eq!(
        super::linux_tests::syncfs_calls(),
        1,
        "retired export with live handles must still be synced"
    );
    let mut names = Vec::new();
    fs.readdir(ctx(), root, dir_handle, 4096, 0, |dirent| {
        names.push(dirent.name.to_vec());
        Ok(1)
    })
    .unwrap();
    assert!(names.contains(&b"data".to_vec()));

    // Releasing every reference reclaims the export: the inodes are no
    // longer addressable.
    fs.release(ctx(), entry.inode, 0, handle, false, false, None)
        .unwrap();
    fs.releasedir(ctx(), root, 0, dir_handle).unwrap();
    fs.forget(ctx(), entry.inode, 1);
    fs.forget(ctx(), root, 1);
    error(fs.getattr(ctx(), root, None), libc::EBADF);
    error(fs.getattr(ctx(), entry.inode, None), libc::EBADF);
}

#[test]
fn removed_export_keeps_root_lookups_without_open_handles() {
    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: dir.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = fs.lookup(ctx(), 1, c"share").unwrap().inode;
    fs.lookup(ctx(), 1, c"share").unwrap();
    fs.forget(ctx(), root, 1);
    fs.remove("share").unwrap();
    error(fs.lookup(ctx(), 1, c"share"), libc::ENOENT);
    fs.getattr(ctx(), root, None).unwrap();
    let child = fs.lookup(ctx(), root, c"data").unwrap();
    fs.forget(ctx(), child.inode, 1);
    fs.forget(ctx(), root, 1);
    error(fs.getattr(ctx(), root, None), libc::EBADF);
}

#[test]
fn root_lookup_racing_removal_preserves_the_export_identity() {
    let dir = Directory::new();
    let fs = Arc::new(AggregateFs::new(Vec::new()).unwrap());
    let root = fs
        .register_fd("share".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    let expected = fs.getattr(ctx(), root, None).unwrap().0.st_ino;
    let removing = fs.clone();
    super::linux_tests::before_next_statx(move || removing.remove("share").unwrap());
    let found = fs.lookup(ctx(), 1, c"share").unwrap();
    assert_eq!(found.inode, root);
    assert_eq!(found.attr.st_ino, expected);
    fs.getattr(ctx(), root, None).unwrap();
    fs.forget(ctx(), root, 1);
    error(fs.getattr(ctx(), root, None), libc::EBADF);
}

#[test]
fn root_directory_entries_retain_only_accepted_readdirplus_lookups() {
    for mode in 0..4 {
        let dir = Directory::new();
        let fs = AggregateFs::new(vec![Share {
            name: "share".into(),
            path: dir.0.clone(),
            read_only: false,
        }])
        .unwrap();
        let (handle, _) = fs.opendir(ctx(), 1, 0).unwrap();
        let mut root = 2;
        if mode == 0 {
            fs.readdir(ctx(), 1, handle.unwrap(), 4096, 2, |_| Ok(1))
                .unwrap();
        } else {
            let result = fs.readdirplus(ctx(), 1, handle.unwrap(), 4096, 2, |_, entry| {
                root = entry.inode;
                match mode {
                    1 => Ok(1),
                    2 => Ok(0),
                    _ => Err(io::Error::from_raw_os_error(libc::EIO)),
                }
            });
            if mode == 3 {
                error(result, libc::EIO);
            } else {
                result.unwrap();
            }
        }
        fs.releasedir(ctx(), 1, 0, handle.unwrap()).unwrap();
        if mode == 0 {
            root = fs.lookup(ctx(), 1, c"share").unwrap().inode;
            fs.forget(ctx(), root, 1);
        }
        fs.remove("share").unwrap();
        if mode == 1 {
            fs.getattr(ctx(), root, None).unwrap();
            fs.forget(ctx(), root, 1);
        }
        error(fs.getattr(ctx(), root, None), libc::EBADF);
    }
}

#[test]
fn remount_replaces_identity_and_content_for_old_references() {
    let old_dir = Directory::new();
    let new_dir = Directory::new();
    fs::write(old_dir.0.join("marker"), b"old").unwrap();
    fs::write(new_dir.0.join("marker"), b"new").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "vol".into(),
        path: old_dir.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = fs.lookup(ctx(), 1, c"vol").unwrap().inode;
    let file = fs.lookup(ctx(), root, c"marker").unwrap();
    let handle = open(&fs, file.inode, libc::O_RDONLY);

    fs.remove("vol").unwrap();
    fs.register(Share {
        name: "vol".into(),
        path: new_dir.0.clone(),
        read_only: false,
    })
    .unwrap();

    // The surviving old reference still reads the old backend.
    assert_eq!(read(&fs, file.inode, handle).unwrap(), b"old");
    // The name now resolves to a new identity whose content differs.
    let fresh_root = fs.lookup(ctx(), 1, c"vol").unwrap().inode;
    assert_ne!(fresh_root, root);
    let fresh = fs.lookup(ctx(), fresh_root, c"marker").unwrap();
    assert_ne!(fresh.inode, file.inode);
    let fresh_handle = open(&fs, fresh.inode, libc::O_RDONLY);
    assert_eq!(read(&fs, fresh.inode, fresh_handle).unwrap(), b"new");
}

#[test]
fn register_fd_publishes_a_delivered_directory_descriptor() {
    if !super::linux_tests::in_unprivileged_child() {
        return;
    }
    let dir = Directory::new();
    fs::write(dir.0.join("note"), b"fd").unwrap();
    let fs = dir.backend();

    let delivered = File::open(&dir.0).unwrap();
    let root = fs.register_fd("late".into(), delivered, false).unwrap();
    let entry = fs.lookup(ctx(), root, c"note").unwrap();
    let handle = open(&fs, entry.inode, libc::O_RDONLY);
    assert_eq!(read(&fs, entry.inode, handle).unwrap(), b"fd");

    // A descriptor that is not a directory never becomes an export.
    let regular = File::create(dir.0.join("plain")).unwrap();
    error(fs.register_fd("bad".into(), regular, false), libc::ENOTDIR);
    error(fs.lookup(ctx(), 1, c"bad"), libc::ENOENT);

    // Directory mutation rights and existing-file write rights are independent.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir.0.join("note"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o555)).unwrap();
    let root = fs
        .register_fd("strict".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    let entry = fs.lookup(ctx(), root, c"note").unwrap();
    let handle = open(&fs, entry.inode, libc::O_RDWR);
    write(&fs, entry.inode, handle, b"ok").unwrap();
    assert_eq!(fs::read(dir.0.join("note")).unwrap(), b"ok");
    error(
        fs.create(
            ctx(),
            root,
            c"denied",
            0o600,
            false,
            libc::O_RDWR as u32,
            0,
            Extensions::default(),
        ),
        libc::EACCES,
    );
    fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn snapshot_skips_the_identities_of_a_removed_export() {
    if !super::linux_tests::in_unprivileged_child() {
        return;
    }
    let dir = Directory::new();
    fs::write(dir.0.join("note"), b"fd").unwrap();
    let fs = dir.backend();
    fs.register_fd("late".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    let root = lookup(&fs, 1, c"late");
    fs.forget(ctx(), lookup(&fs, root, c"note"), 1);
    fs.forget(ctx(), root, 1);
    fs.remove("late").unwrap();
    fs.freeze();
    let session = fs
        .export_state("snapshot", (true, FsOptions::DO_READDIRPLUS.bits()))
        .unwrap();
    state::encode(&session).unwrap();
    assert!(
        session
            .identities
            .iter()
            .all(|identity| identity.export_root != root)
    );
}

#[test]
fn snapshot_accepts_a_new_mount_identity_after_cold_restore() {
    let dir = Directory::new();
    fs::write(dir.0.join("child"), b"data").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: dir.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let child = fs.lookup(ctx(), root, c"child").unwrap();
    fs.forget(ctx(), child.inode, 1);
    fs.freeze();
    let mut saved = fs.export_state("snapshot", (true, 0)).unwrap();
    let remembered = &mut saved.identities[0];
    assert_eq!(remembered.identity, child.attr.st_ino);
    // Model a snapshot from another mount without requiring mount privileges.
    remembered.mount_id += 1;
    let first = state::encode(&saved).unwrap();
    let saved = state::decode(&first, "snapshot").unwrap();
    let restored = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dir.0).unwrap(),
            read_only: false,
        }],
        false,
    )
    .unwrap();
    let reopened = restored.lookup(ctx(), root, c"child").unwrap();
    assert_ne!(reopened.attr.st_ino, child.attr.st_ino);
    restored.freeze();
    let session = restored.export_state("snapshot", (true, 0)).unwrap();
    state::encode(&session).unwrap();
}

#[test]
fn second_snapshot_preserves_stale_and_live_nodes_for_a_renamed_file() {
    let dir = Directory::new();
    fs::write(dir.0.join("old"), b"data").unwrap();
    let fs = AggregateFs::new(teardown_share(&dir.0)).unwrap();
    let root = lookup(&fs, 1, c"seed");
    let old = fs.lookup(ctx(), root, c"old").unwrap();
    let handle = open(&fs, old.inode, libc::O_RDONLY);
    fs.freeze();
    let first = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();

    fs::rename(dir.0.join("old"), dir.0.join("new")).unwrap();
    let saved = state::decode(&first, "snapshot").unwrap();
    let restored = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "seed".into(),
            directory: File::open(&dir.0).unwrap(),
            read_only: false,
        }],
        false,
    )
    .unwrap();
    error(read(&restored, old.inode, handle), libc::ESTALE);
    let new = restored.lookup(ctx(), root, c"new").unwrap();
    assert_ne!(new.inode, old.inode);
    assert_eq!(new.attr.st_ino, old.attr.st_ino);

    restored.freeze();
    let session = restored.export_state("snapshot", (true, 0)).unwrap();
    state::encode(&session).unwrap();
}

#[test]
fn second_snapshot_preserves_live_aliases_after_mount_ids_change() {
    let dir = Directory::new();
    fs::write(dir.0.join("mount-a"), b"data").unwrap();
    fs::hard_link(dir.0.join("mount-a"), dir.0.join("mount-b")).unwrap();
    super::linux_tests::set_mount_ids([("mount-a", 100), ("mount-b", 101)]);
    let fs = AggregateFs::new(teardown_share(&dir.0)).unwrap();
    let root = lookup(&fs, 1, c"seed");
    let a = fs.lookup(ctx(), root, c"mount-a").unwrap();
    let b = fs.lookup(ctx(), root, c"mount-b").unwrap();
    assert_ne!(a.attr.st_ino, b.attr.st_ino);
    fs.freeze();
    let first = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&first, "snapshot").unwrap();

    for mount_b in [102, 100] {
        super::linux_tests::set_mount_ids([("mount-a", 101), ("mount-b", mount_b)]);
        let restored = AggregateFs::restore(
            &saved,
            vec![RestoreExport {
                name: "seed".into(),
                directory: File::open(&dir.0).unwrap(),
                read_only: false,
            }],
            false,
        )
        .unwrap();
        assert_eq!(
            restored.getattr(ctx(), a.inode, None).unwrap().0.st_ino,
            a.attr.st_ino
        );
        assert_eq!(
            restored.getattr(ctx(), b.inode, None).unwrap().0.st_ino,
            b.attr.st_ino
        );
        restored.freeze();
        let session = restored.export_state("snapshot", (true, 0)).unwrap();
        state::encode(&session).unwrap();
    }
}

#[test]
fn snapshot_rejects_duplicate_visible_inodes_without_identity_rows() {
    let dir = Directory::new();
    fs::write(dir.0.join("first"), b"first").unwrap();
    fs::write(dir.0.join("second"), b"second").unwrap();
    let fs = dir.backend();
    let (root, other, _) = roots(&fs);
    let first = fs.lookup(ctx(), root, c"first").unwrap();
    let second = fs.lookup(ctx(), root, c"second").unwrap();
    fs.freeze();
    let mut valid = fs.export_state("snapshot", (true, 0)).unwrap();
    valid.identities.clear();
    let envelope = state::encode(&valid).unwrap();
    let root_identity = fs.getattr(ctx(), root, None).unwrap().0.st_ino;
    let mut accepted = Vec::new();
    for (node_number, duplicate, export_root, case) in [
        (second.inode, first.attr.st_ino, false, "two files"),
        (second.inode, root_identity, false, "a file and an export"),
        (other, root_identity, true, "two exports"),
    ] {
        let mut invalid = valid.clone();
        invalid
            .nodes
            .iter_mut()
            .find(|node| node.node == node_number)
            .unwrap()
            .identity = duplicate;
        if export_root {
            invalid
                .exports
                .iter_mut()
                .find(|export| export.root == node_number)
                .unwrap()
                .identity = duplicate;
        }
        let snapshot = crate::virtio::DeviceSnapshot {
            payload: postcard::to_allocvec(&invalid).unwrap(),
            ..envelope.clone()
        };
        if state::decode(&snapshot, "snapshot").is_ok() {
            accepted.push(case);
        }
    }
    assert!(
        accepted.is_empty(),
        "duplicate identities accepted for {accepted:?}"
    );
}

#[test]
fn snapshot_restore_replaces_a_saved_identity_key_with_the_reopened_one() {
    if !super::linux_tests::in_unprivileged_child() {
        return;
    }
    let dir = Directory::new();
    fs::write(dir.0.join("child"), b"data").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: dir.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let child = fs.lookup(ctx(), root, c"child").unwrap();
    let handshake = (true, FsOptions::DO_READDIRPLUS.bits());
    fs.freeze();
    let mut saved = fs.export_state("snapshot", handshake).unwrap();
    saved
        .identities
        .iter_mut()
        .find(|identity| identity.identity == child.attr.st_ino)
        .unwrap()
        .mount_id += 1;
    let directories = vec![RestoreExport {
        name: "share".into(),
        directory: File::open(&dir.0).unwrap(),
        read_only: false,
    }];
    let restored = AggregateFs::restore(&saved, directories, false).unwrap();
    restored.freeze();
    let session = restored.export_state("snapshot", handshake).unwrap();
    state::encode(&session).unwrap();
    assert_eq!(
        session
            .identities
            .iter()
            .filter(|identity| identity.identity == child.attr.st_ino)
            .count(),
        1
    );
}

#[test]
fn runtime_export_roots_and_children_have_distinct_inode_identities() {
    let dir = Directory::new();
    fs::write(dir.0.join("child"), b"data").unwrap();
    let fs = AggregateFs::new(Vec::new()).unwrap();
    let first = fs
        .register_fd("first".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    let root = fs.lookup(ctx(), 1, c"first").unwrap();
    let child = fs.lookup(ctx(), first, c"child").unwrap();
    let second = fs
        .register_fd("second".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    let other = fs.getattr(ctx(), second, None).unwrap().0;
    assert_ne!(root.attr.st_ino, child.attr.st_ino);
    assert_ne!(root.attr.st_ino, other.st_ino);
    assert_ne!(child.attr.st_ino, other.st_ino);
}

/// Fds this process holds that resolve into `dir`.
fn fds_into(dir: &std::path::Path) -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.starts_with(dir))
        .count()
}

fn teardown_share(path: &std::path::Path) -> Vec<Share> {
    vec![Share {
        name: "seed".into(),
        path: path.to_path_buf(),
        read_only: false,
    }]
}

#[test]
fn dropping_the_fs_device_unregisters_the_aggregate_and_closes_its_exports() {
    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let tag = "aggregate-device-teardown";
    let device = crate::virtio::fs::device::Fs::new(tag, teardown_share(&dir.0)).unwrap();
    insert_aggregate(tag, device.filesystem());
    lookup_aggregate(tag).unwrap();
    assert!(fds_into(&dir.0) >= 1);

    drop(device);
    error(lookup_aggregate(tag), libc::ENODEV);
    assert_eq!(fds_into(&dir.0), 0);
}

#[test]
fn cached_aggregate_handle_rejects_registration_after_device_drop() {
    let dir = Directory::new();
    let tag = "aggregate-cached-teardown";
    let device = crate::virtio::fs::device::Fs::new(tag, teardown_share(&dir.0)).unwrap();
    insert_aggregate(tag, device.filesystem());
    let cached = lookup_aggregate(tag).unwrap();
    drop(device);
    error(
        cached.register_fd("late".into(), File::open(&dir.0).unwrap(), false),
        libc::ENODEV,
    );
    error(cached.remove("seed"), libc::ENODEV);
    drop(cached);
    assert_eq!(fds_into(&dir.0), 0);
}

#[test]
fn aggregate_registry_teardown_is_scoped_to_the_registered_filesystem() {
    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let tag = "aggregate-registry-scoped-teardown";
    let filesystem = Arc::new(AggregateFs::new(teardown_share(&dir.0)).unwrap());
    insert_aggregate(tag, filesystem.clone());
    lookup_aggregate(tag).unwrap();
    assert!(fds_into(&dir.0) >= 1);

    // A foreign aggregate must not unregister the live entry, and the live
    // entry keeps answering until its own teardown removes it.
    let outsider = Arc::new(AggregateFs::new(teardown_share(&dir.0)).unwrap());
    assert!(!remove_aggregate(tag, &outsider));
    lookup_aggregate(tag).unwrap();
    drop(outsider);
    lookup_aggregate(tag).unwrap();

    assert!(remove_aggregate(tag, &filesystem));
    drop(filesystem);
    error(lookup_aggregate(tag), libc::ENODEV);
    assert_eq!(fds_into(&dir.0), 0);
}

#[test]
fn fs_device_reset_keeps_aggregate_accepting_register_fd_before_init() {
    use crate::virtio::VirtioDevice;

    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let tag = "aggregate-reset-before-init";
    let mut device = crate::virtio::fs::device::Fs::new(tag, Vec::new()).unwrap();
    insert_aggregate(tag, device.filesystem());
    let cached = lookup_aggregate(tag).unwrap();

    // Guest kernel probe resets the virtio-fs device before FUSE_INIT.
    device.reset().unwrap();

    let root = cached
        .register_fd("shared".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    cached.init(FsOptions::empty()).unwrap();
    assert_eq!(lookup(&cached, 1, c"shared"), root);
    let entry = cached.lookup(ctx(), root, c"data").unwrap();
    let handle = open(&cached, entry.inode, libc::O_RDONLY);
    assert_eq!(read(&cached, entry.inode, handle).unwrap(), b"payload");
    cached
        .release(ctx(), entry.inode, 0, handle, false, false, None)
        .unwrap();
    cached.remove("shared").unwrap();

    drop(device);
    error(lookup_aggregate(tag), libc::ENODEV);
    error(
        cached.register_fd("after-drop".into(), File::open(&dir.0).unwrap(), false),
        libc::ENODEV,
    );
    error(cached.remove("after-drop"), libc::ENODEV);
}

#[test]
fn server_reset_keeps_aggregate_accepting_register_fd_before_reinit() {
    let dir = Directory::new();
    fs::write(dir.0.join("data"), b"payload").unwrap();
    let server =
        crate::virtio::fs::server::Server::new(AggregateFs::new(teardown_share(&dir.0)).unwrap());
    let fs = server.filesystem();

    server.reset();

    let late = fs
        .register_fd("late".into(), File::open(&dir.0).unwrap(), false)
        .unwrap();
    fs.init(FsOptions::empty()).unwrap();
    assert_eq!(lookup(&fs, 1, c"late"), late);
    let seed = lookup(&fs, 1, c"seed");
    let entry = fs.lookup(ctx(), seed, c"data").unwrap();
    let handle = open(&fs, entry.inode, libc::O_RDONLY);
    assert_eq!(read(&fs, entry.inode, handle).unwrap(), b"payload");
    fs.release(ctx(), entry.inode, 0, handle, false, false, None)
        .unwrap();
    fs.remove("late").unwrap();
}

#[test]
fn snapshot_rejects_rebound_root_when_rebind_root_is_false() {
    let src = Directory::new();
    fs::write(src.0.join("child"), b"hello").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let child = fs.lookup(ctx(), root, c"child").unwrap();
    assert_eq!(child.attr.st_size, 5);
    fs.freeze();
    let encoded = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    let dst = Directory::new();
    fs::copy(src.0.join("child"), dst.0.join("child")).unwrap();
    let err = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        false,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn snapshot_rebind_root_reopens_copied_tree_and_refreshes_identities() {
    use std::os::unix::fs::MetadataExt;

    let src = Directory::new();
    fs::create_dir(src.0.join("sub")).unwrap();
    fs::write(src.0.join("child"), b"child-data").unwrap();
    fs::write(src.0.join("sub/nested"), b"nested-data").unwrap();
    fs::write(src.0.join("forgotten"), b"gone").unwrap();
    let src_root_meta = fs::metadata(&src.0).unwrap();
    let src_child_meta = fs::metadata(src.0.join("child")).unwrap();
    let src_nested_meta = fs::metadata(src.0.join("sub/nested")).unwrap();
    let src_forgotten_meta = fs::metadata(src.0.join("forgotten")).unwrap();

    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let child = fs.lookup(ctx(), root, c"child").unwrap();
    let sub = fs.lookup(ctx(), root, c"sub").unwrap();
    let nested = fs.lookup(ctx(), sub.inode, c"nested").unwrap();
    let forgotten = fs.lookup(ctx(), root, c"forgotten").unwrap();
    fs.forget(ctx(), forgotten.inode, 1);
    let child_fh = open(&fs, child.inode, libc::O_RDWR);
    let nested_fh = open(&fs, nested.inode, libc::O_RDONLY);
    let sub_dh = fs.opendir(ctx(), sub.inode, 0).unwrap().0.unwrap();
    fs.freeze();
    let encoded = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    let dst = Directory::new();
    fs::create_dir(dst.0.join("sub")).unwrap();
    fs::copy(src.0.join("child"), dst.0.join("child")).unwrap();
    fs::copy(src.0.join("sub/nested"), dst.0.join("sub/nested")).unwrap();
    fs::copy(src.0.join("forgotten"), dst.0.join("forgotten")).unwrap();
    let dst_root_meta = fs::metadata(&dst.0).unwrap();
    let dst_child_meta = fs::metadata(dst.0.join("child")).unwrap();
    let dst_nested_meta = fs::metadata(dst.0.join("sub/nested")).unwrap();
    assert_ne!(
        (src_root_meta.dev(), src_root_meta.ino()),
        (dst_root_meta.dev(), dst_root_meta.ino())
    );

    let restored = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .unwrap();

    assert_eq!(
        restored.getattr(ctx(), child.inode, None).unwrap().0.st_ino,
        child.attr.st_ino
    );
    assert_eq!(
        restored
            .getattr(ctx(), nested.inode, None)
            .unwrap()
            .0
            .st_ino,
        nested.attr.st_ino
    );
    assert_eq!(
        read(&restored, child.inode, child_fh).unwrap(),
        b"child-data"
    );
    assert_eq!(
        write(&restored, child.inode, child_fh, b"CHILD-DATA").unwrap(),
        10
    );
    assert_eq!(fs::read(dst.0.join("child")).unwrap(), b"CHILD-DATA");
    assert_eq!(fs::read(src.0.join("child")).unwrap(), b"child-data");
    assert_eq!(
        read(&restored, nested.inode, nested_fh).unwrap(),
        b"nested-data"
    );
    let mut entries = Vec::new();
    restored
        .readdir(ctx(), sub.inode, sub_dh, 4096, 0, |entry| {
            entries.push(entry.name.to_vec());
            Ok(1)
        })
        .unwrap();
    assert!(entries.iter().any(|name| name == b"nested"));
    restored
        .mkdir(ctx(), root, c"created", 0o755, 0, Extensions::default())
        .unwrap();
    assert!(dst.0.join("created").is_dir());

    restored.freeze();
    let resaved = restored.export_state("snapshot", (true, 0)).unwrap();
    state::encode(&resaved).unwrap();
    let node_key = |id: u64| {
        let n = resaved.nodes.iter().find(|n| n.node == id).unwrap();
        (n.dev, n.ino)
    };
    assert_eq!(node_key(root), (dst_root_meta.dev(), dst_root_meta.ino()));
    assert_eq!(
        node_key(child.inode),
        (dst_child_meta.dev(), dst_child_meta.ino())
    );
    assert_eq!(
        node_key(nested.inode),
        (dst_nested_meta.dev(), dst_nested_meta.ino())
    );
    let has_identity = |dev: u64, ino: u64| {
        resaved
            .identities
            .iter()
            .any(|id| id.dev == dev && id.ino == ino)
    };
    let dst_child_key = crate::virtio::fs::linux::passthrough::InodeAltKey::of(
        &File::open(dst.0.join("child")).unwrap(),
    )
    .unwrap()
    .parts();
    let dst_nested_key = crate::virtio::fs::linux::passthrough::InodeAltKey::of(
        &File::open(dst.0.join("sub/nested")).unwrap(),
    )
    .unwrap()
    .parts();
    assert!(resaved.identities.iter().any(|id| {
        (id.export_root, id.dev, id.ino, id.mount_id, id.identity)
            == (
                root,
                dst_child_key.0,
                dst_child_key.1,
                dst_child_key.2,
                child.attr.st_ino,
            )
    }));
    assert!(resaved.identities.iter().any(|id| {
        (id.export_root, id.dev, id.ino, id.mount_id, id.identity)
            == (
                root,
                dst_nested_key.0,
                dst_nested_key.1,
                dst_nested_key.2,
                nested.attr.st_ino,
            )
    }));
    assert!(!has_identity(src_child_meta.dev(), src_child_meta.ino()));
    assert!(!has_identity(src_nested_meta.dev(), src_nested_meta.ino()));
    assert!(!has_identity(
        src_forgotten_meta.dev(),
        src_forgotten_meta.ino()
    ));
}

#[test]
fn snapshot_rebind_root_marks_missing_and_invalid_nodes_stale() {
    let src = Directory::new();
    fs::write(src.0.join("keep"), b"keep").unwrap();
    fs::write(src.0.join("missing"), b"missing").unwrap();
    fs::write(src.0.join("invalid"), b"invalid").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let keep = fs.lookup(ctx(), root, c"keep").unwrap();
    let missing = fs.lookup(ctx(), root, c"missing").unwrap();
    let invalid = fs.lookup(ctx(), root, c"invalid").unwrap();
    let keep_fh = open(&fs, keep.inode, libc::O_RDONLY);
    let missing_fh = open(&fs, missing.inode, libc::O_RDONLY);
    let invalid_fh = open(&fs, invalid.inode, libc::O_RDONLY);
    fs.freeze();
    let mut saved = fs.export_state("snapshot", (true, 0)).unwrap();
    let invalid_node = saved
        .nodes
        .iter_mut()
        .find(|node| node.node == invalid.inode)
        .unwrap();
    invalid_node.location = state::NodeLocation::Invalid;
    invalid_node.handle = None;
    let encoded = state::encode(&saved).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    let dst = Directory::new();
    fs::copy(src.0.join("keep"), dst.0.join("keep")).unwrap();
    fs::copy(src.0.join("invalid"), dst.0.join("invalid")).unwrap();
    let restored = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .unwrap();

    assert_eq!(read(&restored, keep.inode, keep_fh).unwrap(), b"keep");
    error(restored.getattr(ctx(), missing.inode, None), libc::ESTALE);
    error(read(&restored, missing.inode, missing_fh), libc::ESTALE);
    error(restored.getattr(ctx(), invalid.inode, None), libc::ESTALE);
    error(read(&restored, invalid.inode, invalid_fh), libc::ESTALE);
}

#[test]
fn snapshot_rebind_root_enforces_symlink_traversal_and_export_boundaries() {
    use std::os::unix::fs::symlink;

    let outside = Directory::new();
    fs::create_dir(outside.0.join("outside_sub")).unwrap();
    fs::write(outside.0.join("secret"), b"TOP-SECRET").unwrap();
    fs::write(outside.0.join("outside_sub/inside"), b"HIDDEN").unwrap();

    let src = Directory::new();
    fs::create_dir(src.0.join("sub")).unwrap();
    fs::write(src.0.join("sub/inside"), b"inside").unwrap();
    fs::write(src.0.join("file"), b"original").unwrap();
    fs::write(src.0.join("dotdot"), b"ok").unwrap();
    fs::write(src.0.join("dot"), b"ok").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let sub = fs.lookup(ctx(), root, c"sub").unwrap();
    let inside = fs.lookup(ctx(), sub.inode, c"inside").unwrap();
    let file = fs.lookup(ctx(), root, c"file").unwrap();
    let dotdot = fs.lookup(ctx(), root, c"dotdot").unwrap();
    let dot = fs.lookup(ctx(), root, c"dot").unwrap();
    let inside_fh = open(&fs, inside.inode, libc::O_RDONLY);
    let file_fh = open(&fs, file.inode, libc::O_RDONLY);
    fs.freeze();
    let mut saved = fs.export_state("snapshot", (true, 0)).unwrap();
    // Bypass state::decode to verify open_beneath rejects "." and ".." itself.
    saved
        .nodes
        .iter_mut()
        .find(|node| node.node == dotdot.inode)
        .unwrap()
        .location = state::NodeLocation::Path(vec![b"..".to_vec(), b"secret".to_vec()]);
    saved
        .nodes
        .iter_mut()
        .find(|node| node.node == dot.inode)
        .unwrap()
        .location = state::NodeLocation::Path(vec![b".".to_vec(), b"dot".to_vec()]);

    let dst = Directory::new();
    symlink(outside.0.join("outside_sub"), dst.0.join("sub")).unwrap();
    symlink(outside.0.join("secret"), dst.0.join("file")).unwrap();
    fs::copy(src.0.join("dot"), dst.0.join("dot")).unwrap();
    fs::write(dst.0.join("regular"), b"not-a-dir").unwrap();

    let restored = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .unwrap();
    error(restored.getattr(ctx(), inside.inode, None), libc::ESTALE);
    error(read(&restored, inside.inode, inside_fh), libc::ESTALE);
    error(read(&restored, file.inode, file_fh), libc::ESTALE);
    error(
        restored.open(ctx(), file.inode, false, libc::O_RDONLY as u32),
        libc::ELOOP,
    );
    error(restored.getattr(ctx(), dotdot.inode, None), libc::ESTALE);
    error(restored.getattr(ctx(), dot.inode, None), libc::ESTALE);

    // Export-level validation stays strict even when rebind_root is true.
    let link_path = c(dst.0.join("file").as_os_str().as_encoded_bytes());
    // SAFETY: valid NUL-terminated path; owned fd is wrapped immediately below.
    let raw_link = unsafe {
        libc::open(
            link_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    assert!(raw_link >= 0);
    // SAFETY: raw_link is a newly opened owned descriptor.
    let link_fd = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(raw_link) };

    for bad_exports in [
        vec![],
        vec![RestoreExport {
            name: "wrong".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: true,
        }],
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(dst.0.join("regular")).unwrap(),
            read_only: false,
        }],
        vec![RestoreExport {
            name: "share".into(),
            directory: link_fd,
            read_only: false,
        }],
    ] {
        let err = AggregateFs::restore(&saved, bad_exports, true)
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // Reverse read-only mismatch (saved read-only, restored read-write) is also refused.
    let mut saved_ro = saved.clone();
    saved_ro.exports[0].read_only = true;
    let err = AggregateFs::restore(
        &saved_ro,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn snapshot_rebind_root_syncs_stale_node_sharing_rebound_identity() {
    let src = Directory::new();
    fs::write(src.0.join("old"), b"renamed-data").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let old = fs.lookup(ctx(), root, c"old").unwrap();
    let old_fh = open(&fs, old.inode, libc::O_RDONLY);
    fs.freeze();
    let first = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();

    fs::rename(src.0.join("old"), src.0.join("new")).unwrap();
    let restored_src = AggregateFs::restore(
        &state::decode(&first, "snapshot").unwrap(),
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&src.0).unwrap(),
            read_only: false,
        }],
        false,
    )
    .unwrap();
    let new = restored_src.lookup(ctx(), root, c"new").unwrap();
    assert_ne!(new.inode, old.inode);
    assert_eq!(new.attr.st_ino, old.attr.st_ino);
    let new_fh = open(&restored_src, new.inode, libc::O_RDONLY);
    restored_src.freeze();
    let second = state::encode(&restored_src.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&second, "snapshot").unwrap();

    let dst = Directory::new();
    fs::write(dst.0.join("new"), b"copied-data").unwrap();
    let rebound = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .unwrap();
    error(rebound.getattr(ctx(), old.inode, None), libc::ESTALE);
    error(read(&rebound, old.inode, old_fh), libc::ESTALE);
    assert_eq!(
        rebound.getattr(ctx(), new.inode, None).unwrap().0.st_ino,
        old.attr.st_ino
    );
    assert_eq!(read(&rebound, new.inode, new_fh).unwrap(), b"copied-data");

    rebound.freeze();
    let resaved = rebound.export_state("snapshot", (true, 0)).unwrap();
    let encoded = state::encode(&resaved).unwrap();
    state::decode(&encoded, "snapshot").unwrap();
}

#[test]
fn snapshot_rebind_root_handles_hardlink_collision_and_resaves() {
    let src = Directory::new();
    fs::write(src.0.join("first"), b"one").unwrap();
    fs::write(src.0.join("second"), b"two").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "share".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let root = lookup(&fs, 1, c"share");
    let first = fs.lookup(ctx(), root, c"first").unwrap();
    let second = fs.lookup(ctx(), root, c"second").unwrap();
    let first_fh = open(&fs, first.inode, libc::O_RDONLY);
    let second_fh = open(&fs, second.inode, libc::O_RDONLY);
    fs.freeze();
    let encoded = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    // Hardlink both paths to the same new inode so restoring the second hits EEXIST.
    let dst = Directory::new();
    fs::write(dst.0.join("first"), b"shared").unwrap();
    fs::hard_link(dst.0.join("first"), dst.0.join("second")).unwrap();
    let rebound = AggregateFs::restore(
        &saved,
        vec![RestoreExport {
            name: "share".into(),
            directory: File::open(&dst.0).unwrap(),
            read_only: false,
        }],
        true,
    )
    .unwrap();
    assert_eq!(read(&rebound, first.inode, first_fh).unwrap(), b"shared");
    error(rebound.getattr(ctx(), second.inode, None), libc::ESTALE);
    error(read(&rebound, second.inode, second_fh), libc::ESTALE);

    rebound.freeze();
    let resaved = rebound.export_state("snapshot", (true, 0)).unwrap();
    let encoded = state::encode(&resaved).unwrap();
    state::decode(&encoded, "snapshot").unwrap();
}

#[test]
fn snapshot_rebind_root_appends_extra_exports_and_resaves() {
    let src = Directory::new();
    fs::write(src.0.join("item"), b"template").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "shared".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    let shared_root = lookup(&fs, 1, c"shared");
    let item = fs.lookup(ctx(), shared_root, c"item").unwrap();
    let item_fh = open(&fs, item.inode, libc::O_RDONLY);
    fs.freeze();
    let encoded = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    let dst_shared = Directory::new();
    fs::write(dst_shared.0.join("item"), b"rebound").unwrap();
    let vol_ro = Directory::new();
    fs::write(vol_ro.0.join("ro_file"), b"readonly-data").unwrap();
    let vol_rw = Directory::new();
    fs::write(vol_rw.0.join("rw_file"), b"writable-data").unwrap();

    // Pass extra exports out of order to verify deterministic name ordering.
    let restored = AggregateFs::restore(
        &saved,
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&dst_shared.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol1".into(),
                directory: File::open(&vol_rw.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol_ro.0).unwrap(),
                read_only: true,
            },
        ],
        true,
    )
    .unwrap();

    // Original export keeps its saved node and inode identity.
    assert_eq!(
        restored.getattr(ctx(), item.inode, None).unwrap().0.st_ino,
        item.attr.st_ino
    );
    assert_eq!(read(&restored, item.inode, item_fh).unwrap(), b"rebound");

    // Newly appended exports allocate strictly after saved counters in name order.
    let vol0_root = restored.lookup(ctx(), 1, c"uservol0").unwrap();
    let vol1_root = restored.lookup(ctx(), 1, c"uservol1").unwrap();
    assert_eq!(vol0_root.inode, saved.next_node);
    assert_eq!(vol1_root.inode, saved.next_node + 1);
    assert_eq!(vol0_root.attr.st_ino, saved.next_identity);
    assert_eq!(vol1_root.attr.st_ino, saved.next_identity + 1);

    // Aggregate root readdir lists all three exports with strictly increasing unique cookies.
    let root_dh = restored.opendir(ctx(), 1, 0).unwrap().0.unwrap();
    let mut entries = Vec::new();
    restored
        .readdir(ctx(), 1, root_dh, 4096, 0, |entry| {
            entries.push((entry.name.to_vec(), entry.offset, entry.ino));
            Ok(1)
        })
        .unwrap();
    let export_entries: Vec<_> = entries
        .iter()
        .filter(|(name, _, _)| name != b"." && name != b"..")
        .cloned()
        .collect();
    assert_eq!(
        export_entries
            .iter()
            .map(|(name, _, _)| name.as_slice())
            .collect::<Vec<_>>(),
        vec![b"shared".as_slice(), b"uservol0", b"uservol1"]
    );
    assert_eq!(
        export_entries
            .iter()
            .map(|(_, offset, _)| *offset)
            .collect::<Vec<_>>(),
        vec![shared_root + 1, vol0_root.inode + 1, vol1_root.inode + 1]
    );
    assert!(export_entries.windows(2).all(|pair| pair[0].1 < pair[1].1));
    assert_ne!(export_entries[0].2, export_entries[1].2);
    assert_ne!(export_entries[1].2, export_entries[2].2);
    assert_ne!(export_entries[0].2, export_entries[2].2);

    // Paginating from shared's cookie yields only the newly appended exports.
    let mut tail = Vec::new();
    restored
        .readdir(ctx(), 1, root_dh, 4096, shared_root + 1, |entry| {
            tail.push(entry.name.to_vec());
            Ok(1)
        })
        .unwrap();
    assert_eq!(tail, vec![b"uservol0".to_vec(), b"uservol1".to_vec()]);
    restored.releasedir(ctx(), 1, 0, root_dh).unwrap();

    // Read-only extra export allows reads and refuses mutations with EROFS.
    let ro_file = restored.lookup(ctx(), vol0_root.inode, c"ro_file").unwrap();
    let ro_fh = open(&restored, ro_file.inode, libc::O_RDONLY);
    assert_eq!(
        read(&restored, ro_file.inode, ro_fh).unwrap(),
        b"readonly-data"
    );
    error(write(&restored, ro_file.inode, ro_fh, b"nope"), libc::EROFS);
    error(
        restored.open(ctx(), ro_file.inode, false, libc::O_WRONLY as u32),
        libc::EROFS,
    );
    error(
        restored.open(ctx(), ro_file.inode, false, libc::O_RDWR as u32),
        libc::EROFS,
    );
    error(
        restored.open(ctx(), ro_file.inode, false, libc::O_TRUNC as u32),
        libc::EROFS,
    );
    error(
        restored.mkdir(
            ctx(),
            vol0_root.inode,
            c"blocked",
            0o755,
            0,
            Extensions::default(),
        ),
        libc::EROFS,
    );

    // Read-write extra export supports read, create, and write.
    let rw_file = restored.lookup(ctx(), vol1_root.inode, c"rw_file").unwrap();
    let rw_fh = open(&restored, rw_file.inode, libc::O_RDWR);
    assert_eq!(
        read(&restored, rw_file.inode, rw_fh).unwrap(),
        b"writable-data"
    );
    let (created, created_fh, _) = restored
        .create(
            ctx(),
            vol1_root.inode,
            c"added",
            0o644,
            false,
            libc::O_RDWR as u32,
            0,
            Extensions::default(),
        )
        .unwrap();
    let created_fh = created_fh.unwrap();
    assert_eq!(
        write(&restored, created.inode, created_fh, b"new-content").unwrap(),
        11
    );
    assert_eq!(fs::read(vol_rw.0.join("added")).unwrap(), b"new-content");

    // Export, validate, and restore a second time with all three exports.
    restored.freeze();
    let resaved = restored.export_state("snapshot", (true, 0)).unwrap();
    let encoded2 = state::encode(&resaved).unwrap();
    let decoded2 = state::decode(&encoded2, "snapshot").unwrap();
    assert_eq!(decoded2.exports.len(), 3);
    assert_eq!(
        decoded2
            .exports
            .iter()
            .map(|e| (e.name.as_str(), e.read_only))
            .collect::<Vec<_>>(),
        vec![("shared", false), ("uservol0", true), ("uservol1", false)]
    );

    let restored2 = AggregateFs::restore(
        &decoded2,
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&dst_shared.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol_ro.0).unwrap(),
                read_only: true,
            },
            RestoreExport {
                name: "uservol1".into(),
                directory: File::open(&vol_rw.0).unwrap(),
                read_only: false,
            },
        ],
        false,
    )
    .unwrap();
    assert_eq!(read(&restored2, item.inode, item_fh).unwrap(), b"rebound");
    assert_eq!(
        read(&restored2, ro_file.inode, ro_fh).unwrap(),
        b"readonly-data"
    );
    error(
        restored2.open(ctx(), ro_file.inode, false, libc::O_WRONLY as u32),
        libc::EROFS,
    );
    assert_eq!(
        read(&restored2, created.inode, created_fh).unwrap(),
        b"new-content"
    );
}

#[test]
fn snapshot_rejects_extra_exports_when_rebind_root_is_false_and_invalid_supersets_when_true() {
    let src = Directory::new();
    fs::write(src.0.join("item"), b"template").unwrap();
    let fs = AggregateFs::new(vec![Share {
        name: "shared".into(),
        path: src.0.clone(),
        read_only: false,
    }])
    .unwrap();
    fs.freeze();
    let encoded = state::encode(&fs.export_state("snapshot", (true, 0)).unwrap()).unwrap();
    let saved = state::decode(&encoded, "snapshot").unwrap();

    let vol0 = Directory::new();
    let vol1 = Directory::new();
    fs::write(vol0.0.join("regular"), b"not-a-dir").unwrap();

    // rebind_root == false keeps strict equality check and rejects extra exports.
    let err = AggregateFs::restore(
        &saved,
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&src.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol0.0).unwrap(),
                read_only: false,
            },
        ],
        false,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // rebind_root == true still rejects missing saved exports, duplicates,
    // read_only mismatches, non-directory extra exports, and invalid names.
    for bad in [
        vec![RestoreExport {
            name: "uservol0".into(),
            directory: File::open(&vol0.0).unwrap(),
            read_only: false,
        }],
        vec![
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol0.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol1".into(),
                directory: File::open(&vol1.0).unwrap(),
                read_only: false,
            },
        ],
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&src.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&vol0.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol1.0).unwrap(),
                read_only: false,
            },
        ],
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&src.0).unwrap(),
                read_only: true,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(&vol0.0).unwrap(),
                read_only: false,
            },
        ],
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&src.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "uservol0".into(),
                directory: File::open(vol0.0.join("regular")).unwrap(),
                read_only: false,
            },
        ],
        vec![
            RestoreExport {
                name: "shared".into(),
                directory: File::open(&src.0).unwrap(),
                read_only: false,
            },
            RestoreExport {
                name: "a/b".into(),
                directory: File::open(&vol0.0).unwrap(),
                read_only: false,
            },
        ],
    ] {
        let err = AggregateFs::restore(&saved, bad, true).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
