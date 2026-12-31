// Copyright 2019 The Chromium OS Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// Adapted for BoxLite from boxlite-ai/libkrun commit
// e12b9b3780ffa8df9f3e1797b217d13453479167,
// src/devices/src/virtio/fs/linux/passthrough.rs.
// BoxLite modifications: anchored exports, host-identity creation, separate
// lookup/open/request ownership, direct I/O and synchronous persistence.

//! Per-share Linux backend adapted from libkrun e12b9b3. O_PATH descriptors
//! anchor object identity; data descriptors belong to independently released
//! handles. Requests keep host credentials and umask; flagged writes scope the
//! calling thread's effective CAP_FSETID as in libkrun.
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::super::filesystem::{
    BACKEND_OPTIONS, Context, DirEntry, Entry, Extensions, FileSystem, FsOptions, GetxattrReply,
    ListxattrReply, OpenOptions, SetattrValid, ZeroCopyReader, ZeroCopyWriter,
};
use super::super::multikey::MultikeyBTreeMap;
use super::super::state::{FileHandle, MAX_HANDLE_BYTES, NodeLocation};

use caps::{CapSet, Capability};

const ROOT: u64 = 1;

pub(crate) fn errno(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

fn cvt(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct ScopedFsetid;

impl ScopedFsetid {
    fn new() -> io::Result<Option<Self>> {
        let effective = caps::has_cap(None, CapSet::Effective, Capability::CAP_FSETID)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !effective {
            return Ok(None);
        }
        caps::drop(None, CapSet::Effective, Capability::CAP_FSETID)
            .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Some(Self))
    }
}

impl Drop for ScopedFsetid {
    fn drop(&mut self) {
        if let Err(error) = caps::raise(None, CapSet::Effective, Capability::CAP_FSETID) {
            // The shared worker catches panics and can serve other devices.
            // It must never continue with a changed capability set.
            tracing::error!(%error, "could not restore CAP_FSETID after filesystem write");
            std::process::abort();
        }
    }
}

fn openat(parent: i32, name: &CStr, flags: i32, mode: u32) -> io::Result<File> {
    // SAFETY: name is terminated and a successful descriptor is owned below.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags | libc::O_CLOEXEC, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Resolves `name` strictly beneath `parent`: parent traversal and escape
/// symlinks (absolute targets or `..` hops beyond the parent) fail with
/// `EXDEV`. Guests pass a single validated component, but a hostile host
/// directory may contain symlinks, so every guest-driven walk goes through
/// this range limit.
pub(crate) fn openat_beneath(parent: i32, name: &CStr, flags: i32, mode: u32) -> io::Result<File> {
    // SAFETY: open_how is a plain integer struct and non-exhaustive, so it
    // cannot be built with a struct expression; zeroed padding is the valid
    // initializer the kernel expects.
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.mode = mode as u64;
    how.resolve = libc::RESOLVE_BENEATH;
    // SAFETY: name is terminated and a successful descriptor is owned below.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent,
            name.as_ptr(),
            &how,
            mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn stat(file: &File) -> io::Result<libc::stat64> {
    let mut attr = MaybeUninit::uninit();
    // SAFETY: attr has room for stat64; file owns the descriptor during the call.
    cvt(unsafe { libc::fstat64(file.as_raw_fd(), attr.as_mut_ptr()) })?;
    // SAFETY: fstat64 initialized attr on success.
    Ok(unsafe { attr.assume_init() })
}

// Keep libkrun's mount identity: dev/ino alone can merge distinct bind mounts.
fn statx(file: &File) -> io::Result<(libc::stat64, u64)> {
    let mut stx = MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the empty path addresses the owned O_PATH descriptor.
    cvt(unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BASIC_STATS | libc::STATX_MNT_ID,
            stx.as_mut_ptr(),
        )
    })?;
    // SAFETY: statx initialized stx; stat64 consists of integer POD fields.
    let stx = unsafe { stx.assume_init() };
    if stx.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(errno(libc::EOPNOTSUPP));
    }
    let mut st = unsafe { MaybeUninit::<libc::stat64>::zeroed().assume_init() };
    st.st_dev = libc::makedev(stx.stx_dev_major, stx.stx_dev_minor);
    st.st_ino = stx.stx_ino;
    st.st_mode = stx.stx_mode as _;
    st.st_nlink = stx.stx_nlink as _;
    st.st_uid = stx.stx_uid;
    st.st_gid = stx.stx_gid;
    st.st_rdev = libc::makedev(stx.stx_rdev_major, stx.stx_rdev_minor);
    st.st_size = stx.stx_size as _;
    st.st_blksize = stx.stx_blksize as _;
    st.st_blocks = stx.stx_blocks as _;
    st.st_atime = stx.stx_atime.tv_sec;
    st.st_atime_nsec = stx.stx_atime.tv_nsec as _;
    st.st_mtime = stx.stx_mtime.tv_sec;
    st.st_mtime_nsec = stx.stx_mtime.tv_nsec as _;
    st.st_ctime = stx.stx_ctime.tv_sec;
    st.st_ctime_nsec = stx.stx_ctime.tv_nsec as _;
    Ok((st, stx.stx_mnt_id))
}

/// Where this process sees the `O_PATH` descriptor `file`, as `readlink` on
/// its proc entry reports it.
fn fd_path(proc_self_fd: &File, file: &File) -> io::Result<Vec<u8>> {
    let name = PassthroughFs::proc_name(file)?;
    let mut path = vec![0_u8; libc::PATH_MAX as usize];
    // SAFETY: name is NUL-terminated and the buffer is writable for its whole
    // length; readlinkat writes no more than that and appends no NUL.
    let length = unsafe {
        libc::readlinkat(
            proc_self_fd.as_raw_fd(),
            name.as_ptr(),
            path.as_mut_ptr().cast(),
            path.len(),
        )
    };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    let length = length as usize;
    if length >= path.len() {
        return Err(errno(libc::ENAMETOOLONG));
    }
    path.truncate(length);
    Ok(path)
}

/// The components of `path` below `prefix`, or `None` when `path` lies elsewhere.
/// Both are absolute, resolved paths. An equal path yields no components.
fn path_beneath(prefix: &[u8], path: &[u8]) -> Option<Vec<Vec<u8>>> {
    if path == prefix {
        return Some(Vec::new());
    }
    let root = prefix.strip_suffix(b"/").unwrap_or(prefix);
    let rest = path.strip_prefix(root)?.strip_prefix(b"/")?;
    (!rest.is_empty()).then(|| {
        rest.split(|byte| *byte == b'/')
            .map(<[u8]>::to_vec)
            .collect()
    })
}

/// The file handle of the `O_PATH` descriptor `file`, or `None` on a file
/// system that does not provide one. Every other failure is reported.
pub(crate) fn file_handle(file: &File) -> io::Result<Option<FileHandle>> {
    // Keeping the kernel header and payload in one `repr(C)` struct gives the
    // header its native alignment instead of casting from a byte array.
    #[repr(C)]
    struct FileHandleBuffer {
        header: libc::file_handle,
        bytes: [u8; MAX_HANDLE_BYTES],
    }
    const _: () =
        assert!(mem::size_of::<libc::file_handle>() == mem::offset_of!(FileHandleBuffer, bytes));
    let mut buffer = FileHandleBuffer {
        header: libc::file_handle {
            handle_bytes: MAX_HANDLE_BYTES as libc::c_uint,
            handle_type: 0,
            f_handle: [],
        },
        bytes: [0_u8; MAX_HANDLE_BYTES],
    };
    let mut mount_id: libc::c_int = 0;
    // SAFETY: the empty path addresses the owned descriptor. The pointer to the
    // whole buffer allows the kernel to write both the header and its trailing bytes.
    let result = unsafe {
        libc::name_to_handle_at(
            file.as_raw_fd(),
            c"".as_ptr(),
            (&raw mut buffer).cast::<libc::file_handle>(),
            &mut mount_id,
            libc::AT_EMPTY_PATH,
        )
    };
    match cvt(result) {
        Ok(()) => {}
        // EOPNOTSUPP and ENOSYS: the file system does not export file handles.
        Err(error) if matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS)) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    let len = buffer.header.handle_bytes as usize;
    if len > MAX_HANDLE_BYTES {
        return Err(errno(libc::EIO));
    }
    Ok(Some(FileHandle {
        handle_type: buffer.header.handle_type,
        handle: buffer.bytes[..len].to_vec(),
    }))
}

#[derive(Clone, PartialOrd, Ord, PartialEq, Eq)]
pub(crate) struct InodeAltKey {
    ino: u64,
    dev: u64,
    mnt_id: u64,
}

impl InodeAltKey {
    fn new(attr: &libc::stat64, mnt_id: u64) -> Self {
        Self {
            ino: attr.st_ino,
            dev: attr.st_dev,
            mnt_id,
        }
    }

    pub(crate) fn of(file: &File) -> io::Result<Self> {
        let (attr, mount) = statx(file)?;
        Ok(Self::new(&attr, mount))
    }

    /// The identity as a snapshot records it: `(dev, ino, mnt_id)`.
    pub(crate) fn parts(&self) -> (u64, u64, u64) {
        (self.dev, self.ino, self.mnt_id)
    }

    /// The identity a snapshot recorded as `(dev, ino, mnt_id)`.
    pub(crate) fn from_parts((dev, ino, mnt_id): (u64, u64, u64)) -> Self {
        Self { ino, dev, mnt_id }
    }
}

/// One backend inode as a snapshot lists it.
pub(crate) struct ExportedInode {
    pub(crate) location: NodeLocation,
    /// `(dev, ino, mnt_id)` of the host file.
    pub(crate) key: (u64, u64, u64),
    /// The file handle, when the file system provides one.
    pub(crate) handle: io::Result<Option<FileHandle>>,
}

struct InodeData {
    inode: u64,
    identity: InodeAltKey,
    file: File,
}

struct InodeRecord {
    data: Arc<InodeData>,
    lookups: u64,
    opens: u64,
    inflight: u64,
}

struct HandleData {
    node: Arc<InodeData>,
    file: File,
    directory: bool,
    writable: bool,
    append_open: bool,
    forced_append: bool,
    position: Mutex<()>,
}

struct State {
    inodes: MultikeyBTreeMap<u64, InodeAltKey, InodeRecord>,
    handles: BTreeMap<u64, Arc<HandleData>>,
    next_inode: u64,
    next_handle: u64,
}

/// A backend-local namespace; aggregate node IDs and share policy live above it.
pub(crate) struct PassthroughFs {
    root: Arc<InodeData>,
    root_key: InodeAltKey,
    /// Persistent readable descriptor kept across `syncfs(2)` calls so
    /// `errseq_t` writeback errors are sampled from export lifetime rather
    /// than reset by reopening per request; initialized lazily when the root
    /// is readable.
    sync_root: Mutex<Option<File>>,
    proc_self_fd: File,
    my_uid: libc::uid_t,
    my_gid: libc::gid_t,
    state: Mutex<State>,
}

// Acquiring an inode also retains map membership. An OPEN racing with FORGET
// can therefore publish its handle after host I/O without resurrecting an ID.
struct InodeRef<'a> {
    fs: &'a PassthroughFs,
    data: Arc<InodeData>,
}

impl Drop for InodeRef<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.fs.state();
            if let Some(record) = state.inodes.get_mut(&self.data.inode) {
                record.inflight = record.inflight.saturating_sub(1);
            }
            PassthroughFs::collect_zero(&mut state, self.data.inode)
        };
        drop(removed);
    }
}

struct HandleRef<'a> {
    data: Arc<HandleData>,
    _node: InodeRef<'a>,
}

impl std::ops::Deref for HandleRef<'_> {
    type Target = HandleData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

fn next(counter: &mut u64) -> io::Result<u64> {
    let value = *counter;
    *counter = value.checked_add(1).ok_or_else(|| errno(libc::EOVERFLOW))?;
    Ok(value)
}

fn component(name: &CStr, mutation: bool) -> io::Result<()> {
    let bytes = name.to_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') || (mutation && (bytes == b"." || bytes == b".."))
    {
        return Err(errno(libc::EINVAL));
    }
    Ok(())
}

fn flags(value: u32) -> io::Result<i32> {
    let flags = i32::try_from(value).map_err(|_| errno(libc::EINVAL))?;
    if flags & libc::O_ACCMODE == libc::O_ACCMODE
        || flags & libc::O_PATH != 0
        || flags & libc::O_TMPFILE == libc::O_TMPFILE
    {
        return Err(errno(libc::EINVAL));
    }
    // libkrun's nonprivileged branch discards this optional optimization.
    Ok(flags & !libc::O_NOATIME)
}

fn extension(extensions: &Extensions) -> io::Result<()> {
    if extensions.secctx.is_some() || extensions.sup_gid.is_some() {
        Err(errno(libc::EOPNOTSUPP))
    } else {
        Ok(())
    }
}

fn entry(inode: u64, attr: libc::stat64) -> Entry {
    Entry {
        inode,
        generation: 0,
        attr,
        attr_flags: 0,
        attr_timeout: Duration::ZERO,
        entry_timeout: Duration::ZERO,
    }
}

fn checked_range(offset: u64, size: u32) -> io::Result<()> {
    let end = offset
        .checked_add(u64::from(size))
        .ok_or_else(|| errno(libc::EINVAL))?;
    i64::try_from(end).map_err(|_| errno(libc::EINVAL))?;
    Ok(())
}

impl PassthroughFs {
    pub(crate) fn new(root: PathBuf) -> io::Result<Self> {
        Self::from_dir_fd(open_root(&root)?)
    }

    /// Builds a backend over a directory descriptor the runtime already holds.
    /// Symlink and non-directory descriptors are rejected. Host access rights
    /// are enforced by the kernel when each filesystem operation executes.
    pub(crate) fn from_dir_fd(file: File) -> io::Result<Self> {
        let (attr, mount) = statx(&file)?;
        if attr.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(errno(libc::ENOTDIR));
        }
        let proc_self_fd = openat(
            libc::AT_FDCWD,
            c"/proc/self/fd",
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        let sync_root = Self::open_sync_root(&proc_self_fd, &file).ok();
        let fs = Self {
            root: Arc::new(InodeData {
                inode: ROOT,
                identity: InodeAltKey::new(&attr, mount),
                file,
            }),
            root_key: InodeAltKey::new(&attr, mount),
            sync_root: Mutex::new(sync_root),
            proc_self_fd,
            // SAFETY: these syscalls always succeed and change no credentials.
            my_uid: unsafe { libc::getuid() },
            my_gid: unsafe { libc::getgid() },
            state: Mutex::new(State {
                inodes: MultikeyBTreeMap::new(),
                handles: BTreeMap::new(),
                next_inode: ROOT + 1,
                next_handle: 1,
            }),
        };
        fs.install_root();
        Ok(fs)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn open_sync_root(proc_self_fd: &File, root: &File) -> io::Result<File> {
        let name = Self::proc_name(root)?;
        openat(
            proc_self_fd.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )
    }

    fn install_root(&self) {
        let mut state = self.state();
        if state.inodes.get(&ROOT).is_none() {
            state.inodes.insert(
                ROOT,
                self.root_key.clone(),
                InodeRecord {
                    data: self.root.clone(),
                    lookups: 0,
                    opens: 0,
                    inflight: 0,
                },
            );
        }
    }

    /// Return host identity independently of the reclaimable local node number.
    pub(crate) fn identity(&self, inode: u64) -> io::Result<InodeAltKey> {
        self.state()
            .inodes
            .get(&inode)
            .map(|record| record.data.identity.clone())
            .ok_or_else(|| errno(libc::EBADF))
    }

    /// Retain a local lookup for an aggregate Node Arc, without performing I/O.
    pub(crate) fn retain(&self, inode: u64) -> io::Result<()> {
        let mut state = self.state();
        let record = state
            .inodes
            .get_mut(&inode)
            .ok_or_else(|| errno(libc::EBADF))?;
        if inode != ROOT {
            record.lookups = record
                .lookups
                .checked_add(1)
                .ok_or_else(|| errno(libc::EOVERFLOW))?;
        }
        Ok(())
    }

    /// Captures a pinned inode using its cached identity. The path is resolved
    /// before asking for a file handle, since an unreachable file cannot be reopened.
    pub(crate) fn export_inode(&self, inode: u64, root_path: &[u8]) -> io::Result<ExportedInode> {
        let data = self
            .state()
            .inodes
            .get(&inode)
            .map(|record| record.data.clone())
            .ok_or_else(|| errno(libc::EBADF))?;
        let path = fd_path(&self.proc_self_fd, &data.file)
            .ok()
            .and_then(|path| path_beneath(root_path, &path))
            .filter(|components| !self.looks_deleted(components, &data));
        let (location, handle) = match path {
            Some(path) => (NodeLocation::Path(path), file_handle(&data.file)),
            None => (NodeLocation::Invalid, Ok(None)),
        };
        Ok(ExportedInode {
            location,
            key: data.identity.parts(),
            handle,
        })
    }

    /// Distinguishes the kernel's ` (deleted)` procfs marker from a live host
    /// file whose real name ends with ` (deleted)`. Only probes when the final
    /// component carries that suffix.
    fn looks_deleted(&self, components: &[Vec<u8>], data: &InodeData) -> bool {
        let Some(last) = components.last() else {
            return false;
        };
        if !last.ends_with(b" (deleted)") {
            return false;
        }
        let Ok(reopened) = self.open_beneath(components) else {
            return true;
        };
        let Ok(key) = InodeAltKey::of(&reopened) else {
            return true;
        };
        key != data.identity
    }

    /// Where this process sees the export root.
    pub(crate) fn root_path(&self) -> io::Result<Vec<u8>> {
        fd_path(&self.proc_self_fd, &self.root.file)
    }

    /// The export root's identity as a snapshot records it: `(dev, ino, mnt_id)`.
    pub(crate) fn root_key(&self) -> (u64, u64, u64) {
        self.root_key.parts()
    }

    /// The export root's file handle, when the file system provides one.
    pub(crate) fn root_handle(&self) -> io::Result<Option<FileHandle>> {
        file_handle(&self.root.file)
    }

    /// The inode and handle allocators, to be restored as they were.
    pub(crate) fn allocators(&self) -> (u64, u64) {
        let state = self.state();
        (state.next_inode, state.next_handle)
    }

    /// Opens `path` strictly below the export root in one `openat2` call with
    /// `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`. The kernel confines the entire
    /// walk to `self.root` even if the host renames an intermediate directory
    /// concurrently, while `O_PATH | O_NOFOLLOW` still opens a trailing symlink.
    pub(crate) fn open_beneath(&self, path: &[Vec<u8>]) -> io::Result<File> {
        if path.is_empty() {
            return Err(errno(libc::EINVAL));
        }
        let mut joined = Vec::new();
        for (index, bytes) in path.iter().enumerate() {
            if bytes.is_empty()
                || bytes.contains(&b'/')
                || bytes.contains(&0)
                || matches!(bytes.as_slice(), b"." | b"..")
            {
                return Err(errno(libc::EINVAL));
            }
            if index > 0 {
                joined.push(b'/');
            }
            joined.extend_from_slice(bytes);
        }
        let name = CString::new(joined).map_err(|_| errno(libc::EINVAL))?;
        // SAFETY: open_how is a plain integer struct and non-exhaustive; zeroed
        // padding is the valid initializer the kernel expects.
        let mut how: libc::open_how = unsafe { mem::zeroed() };
        how.flags = (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: name is NUL-terminated and root owns the directory FD during the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.root.file.as_raw_fd(),
                name.as_ptr(),
                &how,
                mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat2 returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }

    /// Registers the verified descriptor under its saved number and lookup count.
    pub(crate) fn restore_inode(
        &self,
        inode: u64,
        file: File,
        key: InodeAltKey,
        lookups: u64,
    ) -> io::Result<()> {
        let data = Arc::new(InodeData {
            inode,
            identity: key.clone(),
            file,
        });
        let mut state = self.state();
        // insert refuses a repeated inode number and a repeated host identity alike.
        if !state.inodes.insert(
            inode,
            key,
            InodeRecord {
                data,
                lookups,
                opens: 0,
                inflight: 0,
            },
        ) {
            return Err(errno(libc::EEXIST));
        }
        Ok(())
    }

    /// Restores the allocators as saved. The state's reader has checked that
    /// they exceed every number in use.
    pub(crate) fn restore_allocators(&self, next_inode: u64, next_handle: u64) {
        let mut state = self.state();
        state.next_inode = next_inode;
        state.next_handle = next_handle;
    }

    /// Reopens a handle on backend inode `inode` under the number `handle` it
    /// had when its state was saved. `open_flags` are the saved POSIX flags.
    pub(crate) fn restore_handle(
        &self,
        inode: u64,
        handle: u64,
        open_flags: u32,
        directory: bool,
    ) -> io::Result<()> {
        // The file is the one that was verified: reopening neither creates nor truncates it.
        const CREATING: i32 = libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC;
        self.open_handle(
            inode,
            flags(open_flags)? & !CREATING,
            directory,
            Some(handle),
        )?;
        Ok(())
    }

    fn inode(&self, inode: u64) -> io::Result<InodeRef<'_>> {
        let data = {
            let mut state = self.state();
            let record = state
                .inodes
                .get_mut(&inode)
                .ok_or_else(|| errno(libc::EBADF))?;
            record.inflight = record
                .inflight
                .checked_add(1)
                .ok_or_else(|| errno(libc::EOVERFLOW))?;
            record.data.clone()
        };
        Ok(InodeRef { fs: self, data })
    }

    fn handle(
        &self,
        inode: u64,
        handle: u64,
        directory: Option<bool>,
    ) -> io::Result<HandleRef<'_>> {
        let (data, node) = {
            let mut state = self.state();
            let data = state
                .handles
                .get(&handle)
                .filter(|data| {
                    data.node.inode == inode && directory.is_none_or(|dir| data.directory == dir)
                })
                .cloned()
                .ok_or_else(|| errno(libc::EBADF))?;
            let record = state
                .inodes
                .get_mut(&inode)
                .ok_or_else(|| errno(libc::EBADF))?;
            record.inflight = record
                .inflight
                .checked_add(1)
                .ok_or_else(|| errno(libc::EOVERFLOW))?;
            let node = record.data.clone();
            (data, node)
        };
        Ok(HandleRef {
            data,
            _node: InodeRef {
                fs: self,
                data: node,
            },
        })
    }

    fn collect_zero(state: &mut State, inode: u64) -> Option<InodeRecord> {
        if inode != ROOT
            && state.inodes.get(&inode).is_some_and(|record| {
                record.lookups == 0 && record.opens == 0 && record.inflight == 0
            })
        {
            state.inodes.remove(&inode)
        } else {
            None
        }
    }

    fn forget_one(&self, inode: u64, count: u64) {
        let removed = {
            let mut state = self.state();
            if inode != ROOT
                && let Some(record) = state.inodes.get_mut(&inode)
            {
                record.lookups = record.lookups.saturating_sub(count);
            }
            Self::collect_zero(&mut state, inode)
        };
        drop(removed);
    }

    fn register(&self, file: File) -> io::Result<(Entry, InodeRef<'_>)> {
        let (attr, mount) = statx(&file)?;
        let key = InodeAltKey::new(&attr, mount);
        let data = {
            let mut state = self.state();
            if let Some(inode) = state.inodes.get_alt_key(&key) {
                let record = state
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| errno(libc::EIO))?;
                let lookups = if inode == ROOT {
                    record.lookups
                } else {
                    record
                        .lookups
                        .checked_add(1)
                        .ok_or_else(|| errno(libc::EOVERFLOW))?
                };
                let inflight = record
                    .inflight
                    .checked_add(1)
                    .ok_or_else(|| errno(libc::EOVERFLOW))?;
                record.lookups = lookups;
                record.inflight = inflight;
                record.data.clone()
            } else {
                let inode = next(&mut state.next_inode)?;
                let data = Arc::new(InodeData {
                    inode,
                    identity: key.clone(),
                    file,
                });
                state.inodes.insert(
                    inode,
                    key,
                    InodeRecord {
                        data: data.clone(),
                        lookups: 1,
                        opens: 0,
                        inflight: 1,
                    },
                );
                data
            }
        };
        Ok((entry(data.inode, attr), InodeRef { fs: self, data }))
    }

    fn lookup_at(&self, parent: &InodeData, name: &CStr) -> io::Result<Entry> {
        component(name, false)?;
        // Never follow the exported root's host parent.
        let name = if parent.inode == ROOT && name == c".." {
            c"."
        } else {
            name
        };
        let file = openat_beneath(
            parent.file.as_raw_fd(),
            name,
            libc::O_PATH | libc::O_NOFOLLOW,
            0,
        )?;
        let (found, _held) = self.register(file)?;
        Ok(found)
    }

    /// Resolves a directory's parent only while it belongs to this export.
    pub(crate) fn parent_entry(&self, inode: u64) -> io::Result<Entry> {
        let node = self.inode(inode)?;
        let parent = openat(
            node.data.file.as_raw_fd(),
            c"..",
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        let mut ancestor = parent.try_clone()?;
        // Bound work even if concurrent host renames keep changing the walk.
        for _ in 0..256 {
            let (attr, mount) = statx(&ancestor)?;
            let key = InodeAltKey::new(&attr, mount);
            if key == self.root_key {
                return self.register(parent).map(|(found, _held)| found);
            }
            let upper = openat(
                ancestor.as_raw_fd(),
                c"..",
                libc::O_PATH | libc::O_DIRECTORY,
                0,
            )?;
            let (attr, mount) = statx(&upper)?;
            if InodeAltKey::new(&attr, mount) == key {
                return Err(errno(libc::EPERM));
            }
            ancestor = upper;
        }
        Err(errno(libc::ELOOP))
    }

    fn proc_name(file: &File) -> io::Result<CString> {
        CString::new(file.as_raw_fd().to_string()).map_err(|_| errno(libc::EINVAL))
    }

    fn reopen(&self, file: &File, flags: i32) -> io::Result<File> {
        match stat(file)?.st_mode & libc::S_IFMT {
            libc::S_IFREG | libc::S_IFDIR => {}
            libc::S_IFLNK => return Err(errno(libc::ELOOP)),
            _ => return Err(errno(libc::EOPNOTSUPP)),
        }
        let name = Self::proc_name(file)?;
        openat(
            self.proc_self_fd.as_raw_fd(),
            &name,
            flags & !libc::O_NOFOLLOW,
            0,
        )
    }

    /// Reopens the `O_PATH` descriptor `file` for `flags`, after checking
    /// that it is the regular file or directory the handle kind requires.
    fn reopen_as(&self, file: &File, flags: i32, directory: bool) -> io::Result<File> {
        match stat(file)?.st_mode & libc::S_IFMT {
            libc::S_IFREG if !directory => {}
            libc::S_IFDIR if directory => {}
            libc::S_IFREG => return Err(errno(libc::ENOTDIR)),
            libc::S_IFDIR => return Err(errno(libc::EISDIR)),
            libc::S_IFLNK => return Err(errno(libc::ELOOP)),
            _ => return Err(errno(libc::EOPNOTSUPP)),
        }
        self.reopen(file, flags | if directory { libc::O_DIRECTORY } else { 0 })
    }

    fn xattr_file(&self, inode: u64) -> io::Result<(File, InodeRef<'_>)> {
        let node = self.inode(inode)?;
        // l*xattr on a proc-FD symlink would address the proc entry, not the
        // guest symlink. Do not follow its target in the host namespace.
        let file = self
            .reopen(&node.data.file, libc::O_RDONLY | libc::O_NONBLOCK)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    errno(libc::EOPNOTSUPP)
                } else {
                    error
                }
            })?;
        Ok((file, node))
    }

    fn xattr_path(&self, inode: u64) -> io::Result<(CString, InodeRef<'_>)> {
        let node = self.inode(inode)?;
        match stat(&node.data.file)?.st_mode & libc::S_IFMT {
            libc::S_IFREG | libc::S_IFDIR => {}
            _ => return Err(errno(libc::EOPNOTSUPP)),
        }
        // No data open: xattr namespace policy, not read access, authorizes
        // mutations. Both descriptors stay pinned through path resolution.
        // Never follow an actual guest symlink through its proc-FD entry.
        let path = CString::new(format!(
            "/proc/self/fd/{}/{}",
            self.proc_self_fd.as_raw_fd(),
            node.data.file.as_raw_fd(),
        ))
        .map_err(|_| errno(libc::EINVAL))?;
        Ok((path, node))
    }

    fn has_default_acl(&self, parent: &File) -> io::Result<bool> {
        if stat(parent)?.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(errno(libc::ENOTDIR));
        }
        let path = CString::new(format!(
            "/proc/self/fd/{}/{}",
            self.proc_self_fd.as_raw_fd(),
            parent.as_raw_fd(),
        ))
        .map_err(|_| errno(libc::EINVAL))?;
        // No data-open permission is needed to query the parent's system ACL.
        // SAFETY: the pinned path and NUL-terminated xattr name outlive the call.
        let size = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"system.posix_acl_default".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if size >= 0 {
            return Ok(size > 0);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP | libc::ENOSYS) => Ok(false),
            _ => Err(error),
        }
    }

    fn creation_credentials(&self, ctx: Context) -> io::Result<()> {
        // Port only libkrun's nonprivileged set_creds branch: each ID is
        // independently root or the host ID; no guest impersonation is allowed.
        if (ctx.uid != 0 && ctx.uid != self.my_uid) || (ctx.gid != 0 && ctx.gid != self.my_gid) {
            return Err(errno(libc::EPERM));
        }
        Ok(())
    }

    fn chmod(&self, file: &File, mode: u32) -> io::Result<()> {
        let path = Self::proc_name(file)?;
        // SAFETY: the caller pins a non-symlink object while proc resolves its FD.
        cvt(unsafe {
            libc::fchmodat(
                self.proc_self_fd.as_raw_fd(),
                path.as_ptr(),
                mode & 0o7777,
                0,
            )
        })
    }

    /// Reopens backend inode `inode` for the validated `flags` and registers
    /// the handle: under `restored`, or under the next number.
    fn open_handle(
        &self,
        inode: u64,
        flags: i32,
        directory: bool,
        restored: Option<u64>,
    ) -> io::Result<u64> {
        let node = self.inode(inode)?;
        let file = self.reopen_as(&node.data.file, flags, directory)?;
        self.add_handle(
            &node,
            file,
            directory,
            flags & libc::O_ACCMODE != libc::O_RDONLY,
            restored,
        )
    }

    /// Registers `file` as a handle on `node`. A new handle takes the next
    /// number; a restored one keeps `restored`.
    fn add_handle(
        &self,
        node: &InodeRef<'_>,
        file: File,
        directory: bool,
        writable: bool,
        restored: Option<u64>,
    ) -> io::Result<u64> {
        // Each handle owns an independently opened description. Normalize it once
        // before publication so cached writes can use their file offsets.
        // SAFETY: file owns this descriptor throughout both fcntl calls.
        let open_flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if open_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let append_open = open_flags & libc::O_APPEND != 0;
        let mut forced_append = false;
        if append_open {
            // SAFETY: preserve every status flag except O_APPEND on this private FD.
            if unsafe {
                libc::fcntl(
                    file.as_raw_fd(),
                    libc::F_SETFL,
                    open_flags & !libc::O_APPEND,
                )
            } < 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EPERM) {
                    return Err(error);
                }
                forced_append = true;
            }
        }
        let mut state = self.state();
        let handle = match restored {
            Some(handle) => {
                if state.handles.contains_key(&handle) {
                    return Err(errno(libc::EEXIST));
                }
                handle
            }
            None => next(&mut state.next_handle)?,
        };
        let record = state
            .inodes
            .get_mut(&node.data.inode)
            .ok_or_else(|| errno(libc::EBADF))?;
        record.opens = record
            .opens
            .checked_add(1)
            .ok_or_else(|| errno(libc::EOVERFLOW))?;
        state.handles.insert(
            handle,
            Arc::new(HandleData {
                node: node.data.clone(),
                file,
                directory,
                writable,
                append_open,
                forced_append,
                position: Mutex::new(()),
            }),
        );
        Ok(handle)
    }

    fn do_open(
        &self,
        inode: u64,
        kill_priv: bool,
        open_flags: u32,
        directory: bool,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        if kill_priv {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let flags = flags(open_flags)?;
        if flags & (libc::O_CREAT | libc::O_EXCL) != 0 {
            return Err(errno(libc::EINVAL));
        }
        let handle = self.open_handle(inode, flags, directory, None)?;
        Ok((
            Some(handle),
            if directory {
                OpenOptions::empty()
            } else {
                OpenOptions::DIRECT_IO
            },
        ))
    }

    fn do_release(&self, inode: u64, handle: u64, directory: bool) -> io::Result<()> {
        let removed = {
            let mut state = self.state();
            if !state
                .handles
                .get(&handle)
                .is_some_and(|data| data.node.inode == inode && data.directory == directory)
            {
                return Err(errno(libc::EBADF));
            }
            let handle = state.handles.remove(&handle);
            if let Some(record) = state.inodes.get_mut(&inode) {
                record.opens = record.opens.saturating_sub(1);
            }
            (handle, Self::collect_zero(&mut state, inode))
        };
        drop(removed);
        Ok(())
    }

    fn do_unlink(&self, parent: u64, name: &CStr, flags: i32) -> io::Result<()> {
        component(name, true)?;
        let parent = self.inode(parent)?;
        // SAFETY: the parent descriptor and validated name remain alive.
        cvt(unsafe { libc::unlinkat(parent.data.file.as_raw_fd(), name.as_ptr(), flags) })
    }

    fn do_readdir<F>(
        &self,
        inode: u64,
        handle: u64,
        size: u32,
        offset: u64,
        mut add: F,
    ) -> io::Result<()>
    where
        F: FnMut(&InodeData, DirEntry<'_>, &CStr) -> io::Result<usize>,
    {
        let data = self.handle(inode, handle, Some(true))?;
        let offset = i64::try_from(offset).map_err(|_| errno(libc::EINVAL))?;
        if size == 0 {
            return Ok(());
        }
        // As in libkrun, serialize kernel offset changes, then release the
        // position lock before invoking callbacks or doing PLUS lookups.
        let mut buffer = [0_u8; 32768];
        let count = {
            let _position = data
                .position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: data pins the directory descriptor; lseek changes no Rust memory.
            if unsafe { libc::lseek64(data.file.as_raw_fd(), offset, libc::SEEK_SET) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: buffer is writable for its advertised length.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    data.file.as_raw_fd(),
                    buffer.as_mut_ptr(),
                    buffer.len(),
                )
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            result as usize
        };
        let mut remaining = &buffer[..count];
        while !remaining.is_empty() {
            // Linux dirent64 has a 19-byte fixed prefix, including unaligned fields.
            if remaining.len() < 20 {
                return Err(errno(libc::EIO));
            }
            let ino = u64::from_ne_bytes(remaining[..8].try_into().map_err(|_| errno(libc::EIO))?);
            let cookie =
                i64::from_ne_bytes(remaining[8..16].try_into().map_err(|_| errno(libc::EIO))?);
            let length = u16::from_ne_bytes([remaining[16], remaining[17]]) as usize;
            if length < 20 || length > remaining.len() || cookie < 0 {
                return Err(errno(libc::EIO));
            }
            let name =
                CStr::from_bytes_until_nul(&remaining[19..length]).map_err(|_| errno(libc::EIO))?;
            // AggregateFs emits dot entries after checking the export boundary.
            if name != c"."
                && name != c".."
                && add(
                    &data.node,
                    DirEntry {
                        ino,
                        offset: cookie as u64,
                        type_: u32::from(remaining[18]),
                        name: name.to_bytes(),
                    },
                    name,
                )? == 0
            {
                break;
            }
            remaining = &remaining[length..];
        }
        Ok(())
    }
}

/// Opens the export root `path` as an `O_PATH` directory descriptor. The
/// descriptor anchors every lookup and reopen beneath the export; a symlink
/// at the root or a non-directory is refused.
pub(crate) fn open_root(path: &std::path::Path) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| errno(libc::EINVAL))?;
    openat(
        libc::AT_FDCWD,
        &path,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )
}

impl FileSystem for PassthroughFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        self.install_root();
        // No writeback, security contexts, negotiated killpriv, locks, or DAX.
        Ok(capable & BACKEND_OPTIONS)
    }

    fn destroy(&self) {
        let removed = {
            let mut state = self.state();
            let handles = mem::take(&mut state.handles);
            let inodes = mem::replace(&mut state.inodes, MultikeyBTreeMap::new());
            (handles, inodes)
        };
        // Keep root and counters, but close released objects outside map locks.
        drop(removed);
    }

    fn lookup(&self, _ctx: Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        component(name, false)?;
        let parent = self.inode(parent)?;
        self.lookup_at(&parent.data, name)
    }

    fn forget(&self, _ctx: Context, inode: u64, count: u64) {
        self.forget_one(inode, count);
    }

    fn getattr(
        &self,
        _ctx: Context,
        inode: u64,
        handle: Option<u64>,
    ) -> io::Result<(libc::stat64, Duration)> {
        let attr = if let Some(handle) = handle {
            let data = self.handle(inode, handle, None)?;
            stat(&data.node.file)?
        } else {
            let node = self.inode(inode)?;
            stat(&node.data.file)?
        };
        Ok((attr, Duration::ZERO))
    }

    fn open(
        &self,
        _ctx: Context,
        inode: u64,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        self.do_open(inode, kill_priv, flags, false)
    }

    fn opendir(
        &self,
        _ctx: Context,
        inode: u64,
        flags: u32,
    ) -> io::Result<(Option<u64>, OpenOptions)> {
        self.do_open(inode, false, flags, true)
    }

    fn release(
        &self,
        _ctx: Context,
        inode: u64,
        _flags: u32,
        handle: u64,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        self.do_release(inode, handle, false)
    }

    fn releasedir(&self, _ctx: Context, inode: u64, _flags: u32, handle: u64) -> io::Result<()> {
        self.do_release(inode, handle, true)
    }

    fn create(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        kill_priv: bool,
        open_flags: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions)> {
        component(name, true)?;
        extension(&extensions)?;
        self.creation_credentials(ctx)?;
        if kill_priv {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let flags = flags(open_flags)?;
        if flags & libc::O_DIRECTORY != 0 {
            return Err(errno(libc::EINVAL));
        }
        if !matches!(mode & libc::S_IFMT, 0 | libc::S_IFREG) {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let parent = self.inode(parent)?;
        let mode = mode & !umask & 0o7777;
        let inherit_acl = self.has_default_acl(&parent.data.file)?;
        // O_EXCL pins a new regular file. Existing names are first opened with
        // O_PATH so CREATE cannot block on a FIFO or open a device or symlink.
        let file = match openat_beneath(
            parent.data.file.as_raw_fd(),
            name,
            flags | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            mode,
        ) {
            Ok(file) => {
                if !inherit_acl {
                    // Restore guest mode without changing the process-wide umask.
                    // SAFETY: this is the new regular file returned by O_EXCL.
                    cvt(unsafe { libc::fchmod(file.as_raw_fd(), mode) })?;
                }
                file
            }
            Err(error)
                if error.raw_os_error() == Some(libc::EEXIST) && flags & libc::O_EXCL == 0 =>
            {
                let existing = openat_beneath(
                    parent.data.file.as_raw_fd(),
                    name,
                    libc::O_PATH | libc::O_NOFOLLOW,
                    0,
                )?;
                match stat(&existing)?.st_mode & libc::S_IFMT {
                    libc::S_IFREG => {}
                    libc::S_IFDIR => return Err(errno(libc::EISDIR)),
                    libc::S_IFLNK => return Err(errno(libc::ELOOP)),
                    _ => return Err(errno(libc::EOPNOTSUPP)),
                }
                self.reopen(&existing, flags & !(libc::O_CREAT | libc::O_EXCL))?
            }
            Err(error) => return Err(error),
        };
        // Register the opened object, not a second lookup of a replaceable name.
        let path_file = self.reopen(&file, libc::O_PATH)?;
        let (found, node) = self.register(path_file)?;
        let handle = match self.add_handle(
            &node,
            file,
            false,
            flags & libc::O_ACCMODE != libc::O_RDONLY,
            None,
        ) {
            Ok(handle) => handle,
            Err(error) => {
                self.forget_one(found.inode, 1);
                return Err(error);
            }
        };
        Ok((found, Some(handle), OpenOptions::DIRECT_IO))
    }

    fn mkdir(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        component(name, true)?;
        extension(&extensions)?;
        self.creation_credentials(ctx)?;
        let parent = self.inode(parent)?;
        let mode = mode & !umask & 0o7777;
        let inherit_acl = self.has_default_acl(&parent.data.file)?;
        // SAFETY: the parent descriptor and component remain alive.
        cvt(unsafe { libc::mkdirat(parent.data.file.as_raw_fd(), name.as_ptr(), mode) })?;
        let file = openat_beneath(
            parent.data.file.as_raw_fd(),
            name,
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY,
            0,
        )?;
        if !inherit_acl {
            self.chmod(&file, mode)?;
        }
        // Failed post-create work leaves the host object in place; deleting by
        // name could remove a concurrent replacement. No lookup was published.
        self.register(file).map(|(found, _held)| found)
    }

    fn mknod(
        &self,
        ctx: Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        component(name, true)?;
        extension(&extensions)?;
        self.creation_credentials(ctx)?;
        let kind = mode & libc::S_IFMT;
        // The guest kernel sends rdev 0 for a regular file, FIFO or socket;
        // any other value would name a host device.
        if rdev != 0 || !matches!(kind, libc::S_IFREG | libc::S_IFIFO | libc::S_IFSOCK) {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let parent = self.inode(parent)?;
        let mode = mode & !umask & 0o7777;
        let inherit_acl = self.has_default_acl(&parent.data.file)?;
        // SAFETY: this creates only a regular file, FIFO or socket, never a
        // device node, so the device number stays zero.
        cvt(unsafe { libc::mknodat(parent.data.file.as_raw_fd(), name.as_ptr(), kind | mode, 0) })?;
        let file = openat_beneath(
            parent.data.file.as_raw_fd(),
            name,
            libc::O_PATH | libc::O_NOFOLLOW,
            0,
        )?;
        if stat(&file)?.st_mode & libc::S_IFMT != kind {
            return Err(errno(libc::EOPNOTSUPP));
        }
        if !inherit_acl {
            self.chmod(&file, mode)?;
        }
        self.register(file).map(|(found, _held)| found)
    }

    fn symlink(
        &self,
        ctx: Context,
        linkname: &CStr,
        parent: u64,
        name: &CStr,
        extensions: Extensions,
    ) -> io::Result<Entry> {
        component(name, true)?;
        extension(&extensions)?;
        self.creation_credentials(ctx)?;
        let parent = self.inode(parent)?;
        // SAFETY: both strings and the owned directory descriptor remain alive.
        cvt(unsafe {
            libc::symlinkat(
                linkname.as_ptr(),
                parent.data.file.as_raw_fd(),
                name.as_ptr(),
            )
        })?;
        self.lookup_at(&parent.data, name)
    }

    fn readlink(&self, _ctx: Context, inode: u64) -> io::Result<Vec<u8>> {
        let node = self.inode(inode)?;
        let mut bytes = vec![0; libc::PATH_MAX as usize];
        // SAFETY: node pins the symlink itself; bytes has its advertised capacity.
        let result = unsafe {
            libc::readlinkat(
                node.data.file.as_raw_fd(),
                c"".as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        bytes.truncate(result as usize);
        Ok(bytes)
    }

    fn link(&self, _ctx: Context, inode: u64, newparent: u64, newname: &CStr) -> io::Result<Entry> {
        component(newname, true)?;
        let source = self.inode(inode)?;
        let parent = self.inode(newparent)?;
        // The proc-FD workaround must not resolve guest symlink targets in the
        // host namespace. Symlink hardlinks need a separate no-follow API.
        if stat(&source.data.file)?.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(errno(libc::EOPNOTSUPP));
        }
        let name = Self::proc_name(&source.data.file)?;
        // SAFETY: the proc name targets the pinned source descriptor.
        cvt(unsafe {
            libc::linkat(
                self.proc_self_fd.as_raw_fd(),
                name.as_ptr(),
                parent.data.file.as_raw_fd(),
                newname.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        })?;
        let attr = stat(&source.data.file)?;
        self.retain(inode)?;
        Ok(entry(inode, attr))
    }

    fn unlink(&self, _ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        self.do_unlink(parent, name, 0)
    }
    fn rmdir(&self, _ctx: Context, parent: u64, name: &CStr) -> io::Result<()> {
        self.do_unlink(parent, name, libc::AT_REMOVEDIR)
    }

    fn rename(
        &self,
        ctx: Context,
        olddir: u64,
        oldname: &CStr,
        newdir: u64,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        component(oldname, true)?;
        component(newname, true)?;
        // Mirror the guest VFS: RENAME_EXCHANGE combines with no other flag.
        let allowed = libc::RENAME_EXCHANGE | libc::RENAME_NOREPLACE | libc::RENAME_WHITEOUT;
        if flags & !allowed != 0
            || (flags & libc::RENAME_EXCHANGE != 0 && flags != libc::RENAME_EXCHANGE)
        {
            return Err(errno(libc::EINVAL));
        }
        if flags & libc::RENAME_WHITEOUT != 0 {
            self.creation_credentials(ctx)?;
        }
        let old = self.inode(olddir)?;
        let new = self.inode(newdir)?;
        // SAFETY: both directory descriptors and component names remain alive.
        cvt(unsafe {
            libc::renameat2(
                old.data.file.as_raw_fd(),
                oldname.as_ptr(),
                new.data.file.as_raw_fd(),
                newname.as_ptr(),
                flags,
            )
        })
    }

    fn read<W: io::Write + ZeroCopyWriter>(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        mut writer: W,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        checked_range(offset, size)?;
        let data = self.handle(inode, handle, Some(false))?;
        writer.write_from(&data.file, size as usize, offset)
    }

    fn write<R: io::Read + ZeroCopyReader>(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        mut reader: R,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        delayed_write: bool,
        kill_priv: bool,
        flags: u32,
    ) -> io::Result<usize> {
        checked_range(offset, size)?;
        // Writeback arrives without the faulting process's credentials, so it
        // clears privileges exactly like a kernel-flagged write.
        let _killpriv_guard = if kill_priv || delayed_write {
            ScopedFsetid::new()?
        } else {
            None
        };
        let data = self.handle(inode, handle, Some(false))?;
        let append = flags & libc::O_APPEND as u32 != 0 && !delayed_write;
        if data.forced_append && !append && size != 0 {
            return Err(errno(libc::EPERM));
        }
        reader.read_to(&data.file, size as usize, offset, append)
    }

    fn readdir<F>(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        size: u32,
        offset: u64,
        mut add: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry) -> io::Result<usize>,
    {
        self.do_readdir(inode, handle, size, offset, |_, dirent, _| add(dirent))
    }

    fn readdirplus<F>(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        size: u32,
        offset: u64,
        mut add: F,
    ) -> io::Result<()>
    where
        F: FnMut(DirEntry, Entry) -> io::Result<usize>,
    {
        self.do_readdir(inode, handle, size, offset, |parent, mut dirent, name| {
            let found = match self.lookup_at(parent, name) {
                Ok(found) => found,
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(1),
                Err(error) => return Err(error),
            };
            dirent.ino = found.attr.st_ino;
            let inode = found.inode;
            let result = add(dirent, found);
            if !matches!(result, Ok(count) if count > 0) {
                self.forget_one(inode, 1);
            }
            result
        })
    }

    fn flush(&self, _ctx: Context, inode: u64, handle: u64, _lock_owner: u64) -> io::Result<()> {
        let data = self.handle(inode, handle, Some(false))?;
        // As in libkrun, duplicate and close without releasing the guest handle.
        // FLUSH is not an fsync guarantee.
        // SAFETY: data pins the original; successful duplicate is closed once.
        let fd = unsafe { libc::fcntl(data.file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        cvt(unsafe { libc::close(fd) })
    }

    fn fsync(&self, _ctx: Context, inode: u64, datasync: bool, handle: u64) -> io::Result<()> {
        let data = self.handle(inode, handle, Some(false))?;
        if datasync {
            data.file.sync_data()
        } else {
            data.file.sync_all()
        }
    }

    fn fsyncdir(&self, _ctx: Context, inode: u64, datasync: bool, handle: u64) -> io::Result<()> {
        let data = self.handle(inode, handle, Some(true))?;
        if datasync {
            data.file.sync_data()
        } else {
            data.file.sync_all()
        }
    }

    fn syncfs(&self) -> io::Result<()> {
        // Keep one readable descriptor across calls so errseq_t writeback
        // errors remain observable to the guest even after another process
        // syncs the same host filesystem.
        let mut guard = self
            .sync_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(Self::open_sync_root(&self.proc_self_fd, &self.root.file)?);
        }
        let fd = guard.as_ref().expect("sync_root populated").as_raw_fd();
        // SAFETY: the guard holds the readable root descriptor open for the call.
        cvt(unsafe { libc::syncfs(fd) })
    }

    fn setattr(
        &self,
        _ctx: Context,
        inode: u64,
        attr: libc::stat64,
        handle: Option<u64>,
        valid: SetattrValid,
    ) -> io::Result<(libc::stat64, Duration)> {
        let held = handle
            .map(|handle| self.handle(inode, handle, None))
            .transpose()?;
        let node = self.inode(inode)?;
        // FIFO, socket and whiteout nodes take metadata changes only; symlinks
        // and other device nodes stay unsupported. A whiteout is the character
        // device with device number 0:0 that RENAME_WHITEOUT leaves behind.
        let metadata = stat(&node.data.file)?;
        let kind = metadata.st_mode & libc::S_IFMT;
        let whiteout = kind == libc::S_IFCHR && metadata.st_rdev == 0;
        let supported = whiteout
            || matches!(
                kind,
                libc::S_IFREG | libc::S_IFDIR | libc::S_IFIFO | libc::S_IFSOCK
            );
        if !supported
            || valid.intersects(SetattrValid::CTIME | SetattrValid::KILL_SUIDGID)
            || valid.bits() & !SetattrValid::all().bits() != 0
        {
            return Err(errno(libc::EOPNOTSUPP));
        }
        // Only a regular file resizes; a FIFO would block on the reopen.
        if valid.contains(SetattrValid::SIZE) && (attr.st_size < 0 || kind != libc::S_IFREG) {
            return Err(errno(libc::EINVAL));
        }
        for (set, now, nanos) in [
            (
                SetattrValid::ATIME,
                SetattrValid::ATIME_NOW,
                attr.st_atime_nsec,
            ),
            (
                SetattrValid::MTIME,
                SetattrValid::MTIME_NOW,
                attr.st_mtime_nsec,
            ),
        ] {
            if valid.contains(set) && !valid.contains(now) && !(0..1_000_000_000).contains(&nanos) {
                return Err(errno(libc::EINVAL));
            }
        }
        // Only truncation needs a data FD. Metadata calls continue to work on
        // owned mode-000 files; keep the handle Arc alive through every syscall.
        let reopened = if valid.contains(SetattrValid::SIZE) && held.is_none() {
            Some(self.reopen(&node.data.file, libc::O_WRONLY | libc::O_NONBLOCK)?)
        } else {
            None
        };
        let resize_file = if valid.contains(SetattrValid::SIZE) {
            Some(if let Some(data) = held.as_ref() {
                if !data.writable {
                    return Err(errno(libc::EBADF));
                }
                &data.file
            } else {
                reopened.as_ref().ok_or_else(|| errno(libc::EBADF))?
            })
        } else {
            None
        };
        if valid.contains(SetattrValid::MODE) {
            self.chmod(&node.data.file, attr.st_mode)?;
        }
        if valid.intersects(SetattrValid::UID | SetattrValid::GID) {
            let uid = if valid.contains(SetattrValid::UID) {
                attr.st_uid
            } else {
                u32::MAX
            };
            let gid = if valid.contains(SetattrValid::GID) {
                attr.st_gid
            } else {
                u32::MAX
            };
            // SAFETY: O_PATH pins this object; chown never changes serving credentials.
            cvt(unsafe {
                libc::fchownat(
                    node.data.file.as_raw_fd(),
                    c"".as_ptr(),
                    uid,
                    gid,
                    libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                )
            })?;
        }
        if let Some(file) = resize_file {
            // SAFETY: held/reopened owns this descriptor throughout truncation.
            cvt(unsafe { libc::ftruncate64(file.as_raw_fd(), attr.st_size) })?;
        }
        if valid.intersects(
            SetattrValid::ATIME
                | SetattrValid::MTIME
                | SetattrValid::ATIME_NOW
                | SetattrValid::MTIME_NOW,
        ) {
            let times = [
                libc::timespec {
                    tv_sec: attr.st_atime,
                    tv_nsec: if valid.contains(SetattrValid::ATIME_NOW) {
                        libc::UTIME_NOW
                    } else if valid.contains(SetattrValid::ATIME) {
                        attr.st_atime_nsec
                    } else {
                        libc::UTIME_OMIT
                    },
                },
                libc::timespec {
                    tv_sec: attr.st_mtime,
                    tv_nsec: if valid.contains(SetattrValid::MTIME_NOW) {
                        libc::UTIME_NOW
                    } else if valid.contains(SetattrValid::MTIME) {
                        attr.st_mtime_nsec
                    } else {
                        libc::UTIME_OMIT
                    },
                },
            ];
            let path = Self::proc_name(&node.data.file)?;
            // SAFETY: the pinned non-symlink target and both times remain alive.
            cvt(unsafe {
                libc::utimensat(
                    self.proc_self_fd.as_raw_fd(),
                    path.as_ptr(),
                    times.as_ptr(),
                    0,
                )
            })?;
        }
        Ok((stat(&node.data.file)?, Duration::ZERO))
    }

    fn access(&self, ctx: Context, inode: u64, mask: u32) -> io::Result<()> {
        if mask & !((libc::R_OK | libc::W_OK | libc::X_OK) as u32) != 0 {
            return Err(errno(libc::EINVAL));
        }
        let node = self.inode(inode)?;
        let st = stat(&node.data.file)?;
        if mask == libc::F_OK as u32 {
            return Ok(());
        }
        if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(errno(libc::EOPNOTSUPP));
        }
        // POSIX selects exactly one class: owner, else group, else other. Root
        // bypasses the read and write bits and needs one execute bit for X_OK.
        if ctx.uid == 0 {
            if mask & libc::X_OK as u32 != 0 && st.st_mode & 0o111 == 0 {
                return Err(errno(libc::EACCES));
            }
        } else {
            let granted = if st.st_uid == ctx.uid {
                (st.st_mode >> 6) & 0o7
            } else if st.st_gid == ctx.gid {
                (st.st_mode >> 3) & 0o7
            } else {
                st.st_mode & 0o7
            };
            if mask & !granted != 0 {
                return Err(errno(libc::EACCES));
            }
        }
        // Bound success by what the host effective identity can actually access.
        let path = Self::proc_name(&node.data.file)?;
        // SAFETY: this internal path addresses the pinned object, not a guest path.
        cvt(unsafe {
            libc::syscall(
                libc::SYS_faccessat2,
                self.proc_self_fd.as_raw_fd(),
                path.as_ptr(),
                mask as libc::c_int,
                libc::AT_EACCESS,
            ) as libc::c_int
        })
    }

    fn statfs(&self, _ctx: Context, inode: u64) -> io::Result<libc::statvfs64> {
        let node = self.inode(inode)?;
        let mut out = MaybeUninit::uninit();
        // SAFETY: out has room for statvfs64 and node pins the descriptor.
        cvt(unsafe { libc::fstatvfs64(node.data.file.as_raw_fd(), out.as_mut_ptr()) })?;
        // SAFETY: fstatvfs64 initialized out on success.
        Ok(unsafe { out.assume_init() })
    }

    fn fallocate(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        mode: u32,
        offset: u64,
        length: u64,
    ) -> io::Result<()> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| errno(libc::EINVAL))?;
        i64::try_from(end).map_err(|_| errno(libc::EINVAL))?;
        let mode = i32::try_from(mode).map_err(|_| errno(libc::EINVAL))?;
        let data = self.handle(inode, handle, Some(false))?;
        // SAFETY: data owns the descriptor and the signed range was checked.
        cvt(unsafe { libc::fallocate64(data.file.as_raw_fd(), mode, offset as i64, length as i64) })
    }

    fn lseek(
        &self,
        _ctx: Context,
        inode: u64,
        handle: u64,
        offset: u64,
        whence: u32,
    ) -> io::Result<u64> {
        // The wire offset is a signed off_t: SEEK_DATA and SEEK_HOLE hand
        // negative values to the host and report its errno.
        let offset = offset as i64;
        let whence = i32::try_from(whence).map_err(|_| errno(libc::EINVAL))?;
        if !matches!(
            whence,
            libc::SEEK_SET | libc::SEEK_CUR | libc::SEEK_END | libc::SEEK_DATA | libc::SEEK_HOLE
        ) {
            return Err(errno(libc::EINVAL));
        }
        let data = self.handle(inode, handle, Some(false))?;
        let _position = data
            .position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: the descriptor is owned and position changes are serialized.
        let result = unsafe { libc::lseek64(data.file.as_raw_fd(), offset, whence) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result as u64)
        }
    }

    fn copyfilerange(
        &self,
        _ctx: Context,
        inode_in: u64,
        handle_in: u64,
        offset_in: u64,
        inode_out: u64,
        handle_out: u64,
        offset_out: u64,
        len: u64,
        flags: u64,
    ) -> io::Result<usize> {
        if flags != 0 {
            return Err(errno(libc::EINVAL));
        }
        for offset in [offset_in, offset_out] {
            let end = offset.checked_add(len).ok_or_else(|| errno(libc::EINVAL))?;
            i64::try_from(end).map_err(|_| errno(libc::EINVAL))?;
        }
        let length = usize::try_from(len).map_err(|_| errno(libc::EINVAL))?;
        let source = self.handle(inode_in, handle_in, Some(false))?;
        let target = self.handle(inode_out, handle_out, Some(false))?;
        if target.append_open {
            return Err(errno(libc::EBADF));
        }
        let mut input = offset_in as i64;
        let mut output = offset_out as i64;
        // SAFETY: both descriptors and initialized offset pointers remain alive.
        let result = unsafe {
            libc::copy_file_range(
                source.file.as_raw_fd(),
                &mut input,
                target.file.as_raw_fd(),
                &mut output,
                length,
                0,
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result as usize)
        }
    }

    fn setxattr(
        &self,
        _ctx: Context,
        inode: u64,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> io::Result<()> {
        if flags & !((libc::XATTR_CREATE | libc::XATTR_REPLACE) as u32) != 0 {
            return Err(errno(libc::EINVAL));
        }
        let (path, _node) = self.xattr_path(inode)?;
        // SAFETY: path addresses a pinned non-symlink; name and value are valid.
        cvt(unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                flags as i32,
            )
        })
    }

    fn getxattr(
        &self,
        _ctx: Context,
        inode: u64,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        if size > 65536 {
            return Err(errno(libc::E2BIG));
        }
        let (file, _node) = self.xattr_file(inode)?;
        let mut bytes = vec![0; size as usize];
        // SAFETY: the buffer has its advertised capacity and the descriptor is owned.
        let result = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            Ok(GetxattrReply::Count(result as u32))
        } else {
            bytes.truncate(result as usize);
            Ok(GetxattrReply::Value(bytes))
        }
    }

    fn listxattr(&self, _ctx: Context, inode: u64, size: u32) -> io::Result<ListxattrReply> {
        if size > 65536 {
            return Err(errno(libc::E2BIG));
        }
        let (file, _node) = self.xattr_file(inode)?;
        let mut bytes = vec![0; size as usize];
        // SAFETY: the buffer has its advertised capacity and the descriptor is owned.
        let result =
            unsafe { libc::flistxattr(file.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            Ok(ListxattrReply::Count(result as u32))
        } else {
            bytes.truncate(result as usize);
            Ok(ListxattrReply::Names(bytes))
        }
    }

    fn removexattr(&self, _ctx: Context, inode: u64, name: &CStr) -> io::Result<()> {
        let (path, _node) = self.xattr_path(inode)?;
        // SAFETY: path addresses a pinned non-symlink and name is terminated.
        cvt(unsafe { libc::removexattr(path.as_ptr(), name.as_ptr()) })
    }
}
