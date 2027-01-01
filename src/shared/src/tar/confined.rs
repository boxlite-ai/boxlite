//! Guest uploads resolve the request from the container rootfs and the
//! archive's names from the selected directory.

use super::{copy_unpack_error, entry_is_directory, Extraction, Landed, Landing, UnpackContext};
use crate::BoxliteResult;
use nix::fcntl::{openat2, AtFlags, OFlag, OpenHow, ResolveFlag};
use nix::sys::stat::{mkdirat, Mode};
use nix::unistd::{fchown, fchownat, linkat, Gid, Uid};
use std::fs::{File, Metadata, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub(super) struct Guest<'a> {
    // Drop the temporary path while its /proc/self/fd parent is still open.
    pending: Option<tempfile::TempPath>,
    base: File,
    resolve: ResolveFlag,
    dest: &'a Path,
    uid: Uid,
    gid: Gid,
    overwrite: bool,
}

impl<'a> Guest<'a> {
    pub(super) fn new(rootfs: &Path, dest: &'a Path, uid: u32, gid: u32) -> io::Result<Self> {
        let dest = dest
            .strip_prefix(rootfs)
            .map_err(|_| io::Error::from_raw_os_error(nix::libc::EXDEV))?;
        let base = File::options()
            .read(true)
            .custom_flags((OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
            .open(rootfs)?;
        Ok(Self {
            base,
            resolve: ResolveFlag::RESOLVE_IN_ROOT,
            dest,
            uid: Uid::from_raw(uid),
            gid: Gid::from_raw(gid),
            overwrite: false,
            pending: None,
        })
    }

    fn path<'p>(&'p self, name: &'p Path) -> &'p Path {
        if name.as_os_str().is_empty() {
            self.dest
        } else {
            name
        }
    }

    fn open(&self, path: &Path, flags: OFlag) -> io::Result<File> {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let how = OpenHow::new()
            .flags(OFlag::O_PATH | OFlag::O_CLOEXEC | flags)
            .resolve(self.resolve | ResolveFlag::RESOLVE_NO_MAGICLINKS);
        let fd = openat2(self.base.as_raw_fd(), path, how)?;
        // SAFETY: openat2 returned a fresh descriptor owned by this scope.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn hand_over(&self, parent: &File, leaf: &Path) -> io::Result<()> {
        fchownat(
            Some(parent.as_raw_fd()),
            leaf,
            Some(self.uid),
            Some(self.gid),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )?;
        Ok(())
    }

    fn mkdir(&self, parent: &File, leaf: &Path) -> io::Result<()> {
        mkdirat(
            Some(parent.as_raw_fd()),
            leaf,
            Mode::from_bits_truncate(0o777),
        )?;
        self.hand_over(parent, leaf)
    }

    /// Start at the nearest existing directory. Resolve each new prefix
    /// from the same base so symlinks retain their root and parent semantics.
    fn directory(&self, mut path: &Path, create: bool) -> io::Result<File> {
        let open = |path: &Path| self.open(path, OFlag::O_DIRECTORY);
        let mut missing = Vec::new();
        let mut dir = loop {
            match open(path) {
                Ok(dir) => break dir,
                Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
                    let (parent, leaf) = split(path)?;
                    missing.push((path, leaf));
                    path = parent;
                }
                Err(err) => return Err(err),
            }
        };
        for (path, leaf) in missing.into_iter().rev() {
            self.mkdir(&dir, leaf)?;
            dir = open(path)?;
        }
        Ok(dir)
    }

    fn open_parent<'p>(&self, path: &'p Path, create: bool) -> io::Result<(File, &'p Path)> {
        let (parent, leaf) = split(path)?;
        Ok((self.directory(parent, create)?, leaf))
    }

    fn hard_link(&self, source: &Path, parent: &File, leaf: &Path) -> io::Result<()> {
        // Validate the target as well as its parent. linkat links the leaf
        // itself and preserves ownership of the existing inode.
        self.open(source, OFlag::empty())?;
        let (dir, name) = self.open_parent(source, false)?;
        linkat(
            Some(dir.as_raw_fd()),
            name,
            Some(parent.as_raw_fd()),
            leaf,
            AtFlags::empty(),
        )?;
        Ok(())
    }

    fn unpack_dir(&self, name: &Path, header: &tar::Header) -> io::Result<()> {
        let dir = if name.as_os_str().is_empty() {
            &self.base
        } else {
            let (parent, leaf) = self.open_parent(name, true)?;
            let open = || self.open(name, OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW);
            &match self.mkdir(&parent, leaf) {
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => open().map_err(|_| err),
                created => created.and_then(|()| open()),
            }?
        };
        if let Ok(mode) = header.mode() {
            std::fs::set_permissions(fd_path(dir), Permissions::from_mode(mode & 0o777))?;
        }
        Ok(())
    }
}

impl Extraction for Guest<'_> {
    fn metadata(&self, name: &Path, follow: bool) -> io::Result<Metadata> {
        let flags = if follow {
            OFlag::empty()
        } else {
            OFlag::O_NOFOLLOW
        };
        self.open(self.path(name), flags)?.metadata()
    }

    fn prepare(&mut self, landing: &Landing, opts: &UnpackContext) -> BoxliteResult<()> {
        // Resolve the caller's path with container semantics. From here on,
        // archive paths must stay beneath the selected directory.
        let (dir, leaf) = if landing.lands_a_file() {
            split(self.dest).map_err(copy_unpack_error)?
        } else {
            (self.dest, Path::new(""))
        };
        self.base = self
            .directory(dir, opts.mkdir_parents)
            .map_err(copy_unpack_error)?;
        self.dest = leaf;
        self.overwrite = opts.overwrite;
        self.resolve = ResolveFlag::RESOLVE_BENEATH;
        Ok(())
    }

    fn create_dir(&self, name: &Path) -> io::Result<()> {
        let (parent, leaf) = self.open_parent(name, false)?;
        self.mkdir(&parent, leaf)
    }

    fn unpack<R: Read>(
        &mut self,
        entry: &mut tar::Entry<'_, R>,
        landed: &Landed,
    ) -> io::Result<()> {
        let name = self.path(&landed.name);
        if entry_is_directory(entry) {
            return self.unpack_dir(name, entry.header());
        }
        let (parent, leaf) = self.open_parent(name, true)?;
        if entry.header().entry_type().is_hard_link() {
            let source = landed
                .link
                .as_deref()
                .ok_or_else(|| io::Error::other("missing hard link target"))?;
            return self.hard_link(source, &parent, leaf);
        }

        // Keep the pinned parent throughout extraction. tar-rs must create the
        // leaf itself to preserve sparse extents, symlinks and timestamps.
        let dir = fd_path(&parent);
        let staged = tempfile::NamedTempFile::new_in(&dir)?.into_temp_path();
        std::fs::remove_file(&staged)?;
        match entry.unpack(&staged)? {
            tar::Unpacked::File(file) => fchown(file.as_raw_fd(), Some(self.uid), Some(self.gid))?,
            _ => self.hand_over(&parent, Path::new(staged.file_name().unwrap()))?,
        }
        if landed.name.as_os_str().is_empty() {
            // The pending path refers to /proc/self/fd/<parent>, so retain that fd.
            self.base = parent;
            self.pending = Some(staged);
            Ok(())
        } else {
            publish(staged, dir.join(leaf), self.overwrite)
        }
    }

    fn finish(mut self) -> io::Result<()> {
        if let Some(staged) = self.pending.take() {
            publish(staged, fd_path(&self.base).join(self.dest), self.overwrite)?;
        }
        Ok(())
    }
}

fn publish(staged: tempfile::TempPath, dest: PathBuf, overwrite: bool) -> io::Result<()> {
    if overwrite {
        staged.persist(dest)
    } else {
        staged.persist_noclobber(dest)
    }
    .map_err(|err| err.error)
}

fn split(path: &Path) -> io::Result<(&Path, &Path)> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(leaf)) => Ok((parent, Path::new(leaf))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing path component",
        )),
    }
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}
