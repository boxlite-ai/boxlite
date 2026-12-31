//! File-based lock manager for cross-process locking.
//!
//! This implementation uses flock(2) for actual locking and file existence
//! for allocation tracking. It is multiprocess-safe and suitable for production use.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{LockGates, LockId, LockManager, Locker};
use super::{lock_already_allocated, lock_not_allocated, lock_not_found};
use crate::net::socket_path::ensure_owned_private_dir;

/// File-based lock manager for cross-process locking.
///
/// Locks are represented as files in a directory. File existence indicates
/// allocation state, and flock(2) is used for actual locking.
///
/// # Directory Structure
///
/// ```text
/// lock_dir/
/// ├── 0     # Lock file for ID 0
/// ├── 1     # Lock file for ID 1
/// └── ...
/// ```
///
/// # Example
///
/// ```ignore
/// let manager = FileLockManager::new("/var/run/boxlite/locks")?;
/// let lock_id = manager.allocate()?;
/// let lock = manager.retrieve(lock_id)?;
///
/// lock.lock();  // Uses flock(LOCK_EX)
/// // ... critical section ...
/// lock.unlock();  // Uses flock(LOCK_UN)
/// ```
pub struct FileLockManager {
    lock_dir: PathBuf,
    allocated: RwLock<HashSet<LockId>>,
    // All IDs below this bound are allocated. Access only while holding
    // `allocated`; an atomic lets the disk allocator retain its read guard.
    // The existing locks supply ordering, so relaxed loads/stores suffice.
    scan_start: AtomicU32,
    alloc_lock: Mutex<()>,
    gates: LockGates,
    #[cfg(test)]
    scan_steps: std::sync::atomic::AtomicUsize,
}

impl FileLockManager {
    /// Create a new file lock manager at the given directory.
    ///
    /// The directory will be created if it doesn't exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created.
    pub fn new<P: AsRef<Path>>(lock_dir: P) -> BoxliteResult<Self> {
        let lock_dir = lock_dir.as_ref().to_path_buf();

        // Create directory if it doesn't exist
        fs::create_dir_all(&lock_dir).map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to create lock directory {}: {}",
                lock_dir.display(),
                e
            ))
        })?;

        // Scan existing lock files to build allocated set
        let mut allocated = HashSet::new();
        if let Ok(entries) = fs::read_dir(&lock_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Ok(id) = name.parse::<u32>()
                {
                    allocated.insert(LockId(id));
                }
            }
        }

        Ok(Self {
            lock_dir,
            allocated: RwLock::new(allocated),
            scan_start: AtomicU32::new(0),
            alloc_lock: Mutex::new(()),
            gates: LockGates::default(),
            #[cfg(test)]
            scan_steps: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Open an existing lock manager directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory doesn't exist.
    pub fn open<P: AsRef<Path>>(lock_dir: P) -> BoxliteResult<Self> {
        let lock_dir = lock_dir.as_ref().to_path_buf();

        if !lock_dir.exists() {
            return Err(BoxliteError::NotFound(format!(
                "lock directory {}",
                lock_dir.display()
            )));
        }

        Self::new(lock_dir)
    }

    /// Get the path to a lock file.
    fn lock_path(&self, id: LockId) -> PathBuf {
        self.lock_dir.join(id.0.to_string())
    }

    /// Find the next available lock ID.
    fn next_available_id(&self) -> LockId {
        let allocated = self.allocated.read().unwrap();
        self.next_available_in(&allocated)
    }

    /// Caller holds `allocated` and serializes searches with `alloc_lock`.
    fn next_available_in(&self, allocated: &HashSet<LockId>) -> LockId {
        let mut id = self.scan_start.load(Ordering::Relaxed);
        while allocated.contains(&LockId(id)) {
            #[cfg(test)]
            self.scan_steps.fetch_add(1, Ordering::Relaxed);
            id = id.checked_add(1).expect("lock ID overflow");
        }
        // Cache the candidate, not its successor: disk file creation can fail
        // before this ID is inserted, and explicit reservations may leave holes.
        self.scan_start.store(id, Ordering::Relaxed);
        LockId(id)
    }

    fn release_id(&self, id: LockId) -> bool {
        let mut allocated = self.allocated.write().unwrap();
        if !allocated.remove(&id) {
            return false;
        }
        let start = self.scan_start.load(Ordering::Relaxed);
        self.scan_start.store(start.min(id.0), Ordering::Relaxed);
        true
    }
}

impl LockManager for FileLockManager {
    fn allocate(&self) -> BoxliteResult<LockId> {
        let _guard = self.alloc_lock.lock().unwrap();

        // Find next available ID
        let id = self.next_available_id();
        let path = self.lock_path(id);

        // Create lock file with O_EXCL to atomically check and create
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    // Race condition - try again
                    BoxliteError::Internal(format!("lock file already exists: {}", path.display()))
                } else {
                    BoxliteError::Storage(format!(
                        "failed to create lock file {}: {}",
                        path.display(),
                        e
                    ))
                }
            })?;

        drop(file);

        // Track allocation
        self.allocated.write().unwrap().insert(id);
        self.gates.get(id);

        Ok(id)
    }

    fn retrieve(&self, id: LockId) -> BoxliteResult<Arc<dyn Locker>> {
        let path = self.lock_path(id);

        // Open the lock file
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    lock_not_found(id)
                } else {
                    BoxliteError::Storage(format!(
                        "failed to open lock file {}: {}",
                        path.display(),
                        e
                    ))
                }
            })?;

        Ok(Arc::new(FileLock {
            id,
            file,
            gate: self.gates.get(id),
        }))
    }

    fn allocate_and_retrieve(&self, id: LockId) -> BoxliteResult<Arc<dyn Locker>> {
        let _guard = self.alloc_lock.lock().unwrap();

        // Check if already allocated
        {
            let allocated = self.allocated.read().unwrap();
            if allocated.contains(&id) {
                return Err(lock_already_allocated(id));
            }
        }

        let path = self.lock_path(id);

        // Create lock file with O_EXCL
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    lock_already_allocated(id)
                } else {
                    BoxliteError::Storage(format!(
                        "failed to create lock file {}: {}",
                        path.display(),
                        e
                    ))
                }
            })?;

        // Track allocation
        self.allocated.write().unwrap().insert(id);

        Ok(Arc::new(FileLock {
            id,
            file,
            gate: self.gates.get(id),
        }))
    }

    fn free(&self, id: LockId) -> BoxliteResult<()> {
        let path = self.lock_path(id);

        // Remove from tracking
        if !self.release_id(id) {
            return Err(lock_not_allocated(id));
        }

        // Delete lock file
        fs::remove_file(&path).map_err(|e| {
            // If file doesn't exist, that's okay
            if e.kind() != std::io::ErrorKind::NotFound {
                return BoxliteError::Storage(format!(
                    "failed to remove lock file {}: {}",
                    path.display(),
                    e
                ));
            }
            BoxliteError::Storage(format!("lock file not found: {}", path.display()))
        })?;

        self.gates.remove(id);
        Ok(())
    }

    fn free_all(&self) -> BoxliteResult<()> {
        let mut allocated = self.allocated.write().unwrap();

        // Remove all lock files
        if let Ok(entries) = fs::read_dir(&self.lock_dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }

        allocated.clear();
        self.scan_start.store(0, Ordering::Relaxed);
        self.gates.clear();
        Ok(())
    }

    fn available(&self) -> BoxliteResult<Option<u32>> {
        // File-based locks have no inherent limit
        Ok(None)
    }

    fn allocated_count(&self) -> BoxliteResult<u32> {
        Ok(self.allocated.read().unwrap().len() as u32)
    }

    fn clear_all_locks(&self) -> BoxliteResult<()> {
        let _guard = self.alloc_lock.lock().unwrap();

        // Clear the allocated set
        {
            let mut allocated = self.allocated.write().unwrap();
            allocated.clear();
            self.scan_start.store(0, Ordering::Relaxed);
        }

        // Remove all lock files (only numeric IDs)
        if let Ok(entries) = fs::read_dir(&self.lock_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && name.parse::<u32>().is_ok()
                {
                    let path = entry.path();
                    let _ = fs::remove_file(&path); // Ignore errors for missing files
                }
            }
        }

        self.gates.clear();
        Ok(())
    }
}

/// A file-based lock using flock(2).
struct FileLock {
    id: LockId,
    file: File,
    gate: Arc<tokio::sync::RwLock<()>>,
}

impl FileLock {
    fn flock(&self, operation: libc::c_int) -> bool {
        loop {
            // SAFETY: File owns a live descriptor; callers supply flock flags.
            let result = unsafe { libc::flock(self.file.as_raw_fd(), operation) };
            if result == 0 {
                return true;
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::WouldBlock if operation & libc::LOCK_NB != 0 => return false,
                std::io::ErrorKind::Interrupted => continue,
                _ => panic!("flock({operation:#x}) failed: {error}"),
            }
        }
    }
}

impl Locker for FileLock {
    fn id(&self) -> LockId {
        self.id
    }

    fn gate(&self) -> Option<&Arc<tokio::sync::RwLock<()>>> {
        Some(&self.gate)
    }

    fn lock(&self) {
        self.flock(libc::LOCK_EX);
    }

    fn unlock(&self) {
        let fd = self.file.as_raw_fd();
        let result = unsafe { libc::flock(fd, libc::LOCK_UN) };
        if result != 0 {
            panic!("flock(LOCK_UN) failed: {}", std::io::Error::last_os_error());
        }
    }

    fn try_lock(&self) -> bool {
        self.flock(libc::LOCK_EX | libc::LOCK_NB)
    }

    fn read_lock(&self) {
        self.flock(libc::LOCK_SH);
    }

    fn try_read_lock(&self) -> bool {
        self.flock(libc::LOCK_SH | libc::LOCK_NB)
    }
}

// SAFETY: File handles are thread-safe for flock operations
unsafe impl Send for FileLock {}
unsafe impl Sync for FileLock {}

/// Lock manager whose lock files live in memory and whose allocation keeps the
/// file creation out of the allocation lock.
///
/// A lock file is only a flock carrier: it is empty, the kernel keeps the lock
/// state, and nothing is read back from it. The runtime's lifecycle and disk
/// locks need not survive the process either, because startup recovery clears
/// every lock file and rebuilds both sets from the database. Their files can
/// therefore sit on a tmpfs instead of the home's disk.
///
/// Allocation also must not serialize on that file creation. [`FileLockManager`]
/// creates the file while holding its process-wide allocation lock, which is
/// fine for a ~50 µs metadata operation but lets a slow disk turn every
/// concurrent create into a queue behind it. Here the lock only reserves the
/// lowest free ID in the set; the file is created afterwards, and [`Reservation`]
/// removes the reservation again when creation fails or panics. Two allocators
/// still never share an ID because the reservation is one critical section.
/// Startup recovery's `clear_all_locks` runs before the runtime allocates, so
/// it never interleaves with a reservation whose file does not exist yet.
///
/// [`TmpFileLockManager::tmpfs_locks_dir`] names the in-memory directory for
/// a home: `/dev/shm/boxlite-<uid>/<sha256 of the home path>/locks`, used when
/// `/dev/shm` is a tmpfs this user can write into, in which this user can
/// create a verified private directory chain. Each level is checked to be a
/// real directory owned by this user, so a squatted path is refused rather
/// than used, and the `locks` level must take this user's entries, which a
/// read-only mount fails. Where `/dev/shm`
/// does not qualify, or this manager cannot be built there, the runtime keeps
/// a [`FileLockManager`] under `<home>/locks` with its original allocation
/// order instead. Everything but allocation is the wrapped
/// [`FileLockManager`]'s; this type reaches into its private state because
/// both live in this module.
pub struct TmpFileLockManager {
    inner: FileLockManager,
    /// Test seam run before a lock file is created, outside every lock.
    #[cfg(test)]
    create_hook: Option<CreateHook>,
}

#[cfg(test)]
type CreateHook = Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

impl TmpFileLockManager {
    /// Open the lock directory `lock_dir`, creating it private to this user.
    pub fn new<P: AsRef<Path>>(lock_dir: P) -> BoxliteResult<Self> {
        let lock_dir = lock_dir.as_ref().to_path_buf();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        // The tmpfs is shared by every user on the host; keep lock files private.
        builder.mode(0o700);
        builder.create(&lock_dir).map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to create lock directory {}: {}",
                lock_dir.display(),
                e
            ))
        })?;
        Ok(Self {
            inner: FileLockManager::new(&lock_dir)?,
            #[cfg(test)]
            create_hook: None,
        })
    }

    /// Run `hook` before every lock file creation, after the ID is reserved.
    #[cfg(test)]
    fn with_create_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn() -> std::io::Result<()> + Send + Sync + 'static,
    {
        self.create_hook = Some(Arc::new(hook));
        self
    }

    /// Reserve the lowest free ID in one allocation-lock critical section. The
    /// caller creates the lock file afterwards, outside the lock, and undoes
    /// the reservation if that fails.
    fn reserve_next_id(&self) -> LockId {
        let inner = &self.inner;
        let _guard = inner.alloc_lock.lock().unwrap();
        let mut allocated = inner.allocated.write().unwrap();
        let id = inner.next_available_in(&allocated);
        allocated.insert(id);
        id
    }

    /// Create the lock file at `path` outside the allocation lock, so that one
    /// allocator's I/O latency cannot serialize the others.
    fn create_lock_file(&self, path: &Path) -> std::io::Result<File> {
        #[cfg(test)]
        if let Some(hook) = &self.create_hook {
            hook()?;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    }

    /// The in-memory lock directory for `home_dir`: `/dev/shm` when `statfs`
    /// confirms it is a tmpfs and this user can create a verified private
    /// directory in it. Callers without one keep `<home_dir>/locks`.
    ///
    /// `/dev/shm` is the only in-memory root: it is a tmpfs on every mainstream
    /// Linux and systemd-tmpfiles never ages it, whereas it ages `/tmp`, which
    /// hosts without systemd often use as `XDG_RUNTIME_DIR`, so that could
    /// delete the lock files of an idle box while the runtime is up.
    pub(crate) fn tmpfs_locks_dir(home_dir: &Path) -> Option<PathBuf> {
        locks_dir_under(home_dir, Path::new("/dev/shm"))
    }
}

/// `locks` for `home_dir` under `root`, when `root` is a tmpfs this user can
/// write into and the private directory chain can be created and verified.
/// Any failure yields `None`, so the caller keeps the home.
fn locks_dir_under(home_dir: &Path, root: &Path) -> Option<PathBuf> {
    if !is_writable_tmpfs(root) {
        return None;
    }
    prepare_locks_dir_under(home_dir, root)
}

/// Create `<root>/boxlite-<uid>/<home digest>/locks`, every level a 0700 real
/// directory owned by this user, and refuse a squatted path.
fn prepare_locks_dir_under(home_dir: &Path, root: &Path) -> Option<PathBuf> {
    let uid_dir = root.join(format!("boxlite-{}", current_uid()));
    let home_key = home_digest(home_dir);
    let locks = uid_dir.join(&home_key).join("locks");
    ensure_owned_private_dir(&uid_dir).ok()?;
    ensure_owned_private_dir(&uid_dir.join(&home_key)).ok()?;
    ensure_owned_private_dir(&locks).ok()?;
    // The check above repairs only group/other bits; a directory this user
    // cannot write, a read-only mount or missing owner bits, could not take
    // lock files, so the home gets a turn.
    takes_entries(&locks).then_some(locks)
}

/// Whether this user can create entries in `path`: `access(W_OK | X_OK)` fails
/// for a read-only mount as well as for missing mode bits.
fn takes_entries(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid C string and `access` only reads it.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// First 32 hex characters of the SHA-256 of the home path's bytes: a fixed
/// length directory name that two different homes never share.
fn home_digest(home_dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(home_dir.as_os_str().as_encoded_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Removes a reserved ID from a manager's `allocated` set when dropped before
/// [`Self::disarm`], so a failed or panicking lock-file creation leaves no ID
/// without a file behind.
struct Reservation<'a> {
    manager: &'a FileLockManager,
    id: LockId,
    armed: bool,
}

impl Reservation<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.manager.release_id(self.id);
        }
    }
}

impl LockManager for TmpFileLockManager {
    fn allocate(&self) -> BoxliteResult<LockId> {
        let id = self.reserve_next_id();
        let mut reservation = Reservation {
            manager: &self.inner,
            id,
            armed: true,
        };
        let path = self.inner.lock_path(id);
        let file = self.create_lock_file(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                // The ID is free in the set but its file lingers: a concurrent
                // `free` removes the set entry before the file.
                BoxliteError::Internal(format!("lock file already exists: {}", path.display()))
            } else {
                BoxliteError::Storage(format!(
                    "failed to create lock file {}: {}",
                    path.display(),
                    e
                ))
            }
        })?;
        reservation.disarm();

        drop(file);

        self.inner.gates.get(id);

        Ok(id)
    }

    fn retrieve(&self, id: LockId) -> BoxliteResult<Arc<dyn Locker>> {
        self.inner.retrieve(id)
    }

    fn allocate_and_retrieve(&self, id: LockId) -> BoxliteResult<Arc<dyn Locker>> {
        // Atomic check-and-reserve: the ID is given, so only the set decides.
        {
            let _guard = self.inner.alloc_lock.lock().unwrap();
            let mut allocated = self.inner.allocated.write().unwrap();
            if !allocated.insert(id) {
                return Err(lock_already_allocated(id));
            }
        }

        let mut reservation = Reservation {
            manager: &self.inner,
            id,
            armed: true,
        };
        let path = self.inner.lock_path(id);
        let file = self.create_lock_file(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                lock_already_allocated(id)
            } else {
                BoxliteError::Storage(format!(
                    "failed to create lock file {}: {}",
                    path.display(),
                    e
                ))
            }
        })?;
        reservation.disarm();

        Ok(Arc::new(FileLock {
            id,
            file,
            gate: self.inner.gates.get(id),
        }))
    }

    fn clear_all_locks(&self) -> BoxliteResult<()> {
        self.inner.clear_all_locks()
    }

    fn free(&self, id: LockId) -> BoxliteResult<()> {
        self.inner.free(id)
    }

    fn free_all(&self) -> BoxliteResult<()> {
        self.inner.free_all()
    }

    fn available(&self) -> BoxliteResult<Option<u32>> {
        self.inner.available()
    }

    fn allocated_count(&self) -> BoxliteResult<u32> {
        self.inner.allocated_count()
    }

    #[cfg(test)]
    fn is_tmp_file_manager(&self) -> bool {
        true
    }
}

/// The lock manager for a home's lock directory: try a [`TmpFileLockManager`]
/// in `in_memory` first; when that directory cannot take lock files, keep a
/// [`FileLockManager`] in `on_disk` under the home with its original
/// allocation order.
pub fn lock_manager_for(
    in_memory: Option<PathBuf>,
    on_disk: impl AsRef<Path>,
) -> BoxliteResult<Arc<dyn LockManager>> {
    if let Some(dir) = in_memory {
        match TmpFileLockManager::new(dir) {
            Ok(manager) => return Ok(Arc::new(manager)),
            Err(error) => {
                tracing::debug!(%error, "in-memory lock directory unusable; lock files stay on disk");
            }
        }
    }
    Ok(Arc::new(FileLockManager::new(on_disk)?))
}

/// Whether `path` is on a tmpfs this user can write into: `statfs` confirms the
/// filesystem and `access` confirms the mount is not read-only and the mode
/// bits allow entries. Checked, never assumed, so neither a read-only tmpfs
/// nor one this user cannot write to becomes the lock root.
#[cfg(target_os = "linux")]
fn is_writable_tmpfs(path: &Path) -> bool {
    // `f_type` is `c_ulong` on musl and a signed `__fsword_t` on glibc.
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `statfs` is a plain C struct for which all-zero bytes are valid.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid C string and `stat` is writable for the call.
    let tmpfs = unsafe {
        libc::statfs(c_path.as_ptr(), &mut stat) == 0 && stat.f_type as u64 == TMPFS_MAGIC
    };
    tmpfs && takes_entries(path)
}

#[cfg(not(target_os = "linux"))]
fn is_writable_tmpfs(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn create_test_manager() -> (FileLockManager, TempDir) {
        let temp_dir = TempDir::new().expect("create temp dir");
        let lock_dir = temp_dir.path().join("locks");
        let manager = FileLockManager::new(&lock_dir).expect("create manager");
        (manager, temp_dir)
    }

    fn create_tmp_manager() -> (TmpFileLockManager, TempDir) {
        let temp_dir = TempDir::new().expect("create temp dir");
        let lock_dir = temp_dir.path().join("locks");
        let manager = TmpFileLockManager::new(&lock_dir).expect("create manager");
        (manager, temp_dir)
    }

    #[test]
    fn test_allocate_creates_file() {
        let (manager, _temp) = create_test_manager();

        let id = manager.allocate().unwrap();
        let path = manager.lock_path(id);

        assert!(path.exists(), "lock file should exist");
    }

    #[test]
    fn test_free_removes_file() {
        let (manager, _temp) = create_test_manager();

        let id = manager.allocate().unwrap();
        let path = manager.lock_path(id);

        assert!(path.exists());

        manager.free(id).unwrap();

        assert!(!path.exists(), "lock file should be removed");
    }

    #[test]
    fn test_retrieve_opens_file() {
        let (manager, _temp) = create_test_manager();

        let id = manager.allocate().unwrap();
        let lock = manager.retrieve(id).unwrap();

        assert_eq!(lock.id(), id);
    }

    #[test]
    fn test_lock_unlock() {
        let (manager, _temp) = create_test_manager();

        let id = manager.allocate().unwrap();
        let lock = manager.retrieve(id).unwrap();

        lock.lock();
        lock.unlock();

        // Should be able to lock again
        assert!(lock.try_lock());
        lock.unlock();
    }

    #[test]
    fn test_try_lock_fails_when_held() {
        let (manager, _temp) = create_test_manager();

        let id = manager.allocate().unwrap();
        let lock1 = manager.retrieve(id).unwrap();
        let lock2 = manager.retrieve(id).unwrap();

        lock1.lock();
        assert!(!lock2.try_lock(), "should fail when lock is held");
        lock1.unlock();

        assert!(lock2.try_lock(), "should succeed after unlock");
        lock2.unlock();
    }

    #[test]
    fn test_reopen_manager() {
        let temp_dir = TempDir::new().expect("create temp dir");
        let lock_dir = temp_dir.path().join("locks");

        // Create manager and allocate some locks
        let id1;
        let id2;
        {
            let manager = FileLockManager::new(&lock_dir).unwrap();
            id1 = manager.allocate().unwrap();
            id2 = manager.allocate().unwrap();
        }

        // Reopen manager - should see existing locks
        {
            let manager = FileLockManager::open(&lock_dir).unwrap();
            assert_eq!(manager.allocated_count().unwrap(), 2);

            // Should be able to retrieve
            let lock1 = manager.retrieve(id1).unwrap();
            let lock2 = manager.retrieve(id2).unwrap();
            assert_eq!(lock1.id(), id1);
            assert_eq!(lock2.id(), id2);
        }
    }

    #[test]
    fn test_cross_process_locking() {
        // This test simulates cross-process locking by using threads
        // with separate lock handles (which is how it works with flock)

        let (manager, _temp) = create_test_manager();
        let manager = Arc::new(manager);

        let id = manager.allocate().unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let mut handles = vec![];

        for _ in 0..4 {
            let mgr = manager.clone();
            let ctr = counter.clone();
            handles.push(thread::spawn(move || {
                // Each thread gets its own file handle (simulating separate processes)
                let lock = mgr.retrieve(id).unwrap();
                for _ in 0..100 {
                    lock.lock();
                    let val = ctr.load(std::sync::atomic::Ordering::SeqCst);
                    // Small yield to increase chance of race condition if locking is broken
                    thread::yield_now();
                    ctr.store(val + 1, std::sync::atomic::Ordering::SeqCst);
                    lock.unlock();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            400,
            "all increments should complete without races"
        );
    }

    #[test]
    fn test_allocate_and_retrieve() {
        let (manager, _temp) = create_test_manager();

        // Allocate specific ID
        let lock = manager.allocate_and_retrieve(LockId(42)).unwrap();
        assert_eq!(lock.id(), LockId(42));

        // Should fail if already allocated
        assert!(manager.allocate_and_retrieve(LockId(42)).is_err());

        // Normal allocate should skip the used ID
        let id = manager.allocate().unwrap();
        assert_ne!(id, LockId(42));
    }

    #[test]
    fn test_free_all() {
        let (manager, _temp) = create_test_manager();

        let _id1 = manager.allocate().unwrap();
        let _id2 = manager.allocate().unwrap();
        let _id3 = manager.allocate().unwrap();

        assert_eq!(manager.allocated_count().unwrap(), 3);

        manager.free_all().unwrap();

        assert_eq!(manager.allocated_count().unwrap(), 0);
    }

    #[test]
    fn tmpfs_locks_dir_is_private_per_user_and_per_home() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new().unwrap();
        let home = Path::new("/var/lib/boxlite");
        let locks = prepare_locks_dir_under(home, root.path()).unwrap();
        let uid_dir = root.path().join(format!("boxlite-{}", current_uid()));
        assert_eq!(locks, uid_dir.join(home_digest(home)).join("locks"));
        assert_eq!(home_digest(home).len(), 32);
        assert!(home_digest(home).chars().all(|c| c.is_ascii_hexdigit()));
        for dir in [&uid_dir, &uid_dir.join(home_digest(home)), &locks] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        // Two homes of one user never share a directory, whatever separates
        // their components: `clear_all_locks` of one would wipe the other's files.
        let other = Path::new("/tmp/team_a");
        assert_ne!(home_digest(other), home_digest(Path::new("/tmp/team-a")));
        assert_ne!(home_digest(other), home_digest(Path::new("/tmp/team/a")));
        assert_eq!(
            prepare_locks_dir_under(other, root.path()),
            Some(uid_dir.join(home_digest(other)).join("locks"))
        );

        // A long home keeps a short, fixed-size component.
        let long = Path::new("/tmp").join("x".repeat(300));
        assert_eq!(home_digest(&long).len(), 32);
        assert!(prepare_locks_dir_under(&long, root.path()).is_some());
    }

    #[test]
    fn tmpfs_locks_dir_refuses_an_unwritable_or_squatted_root() {
        use std::os::unix::fs::PermissionsExt;
        if current_uid() == 0 {
            // root writes through 0o555, so the permission probe cannot fail.
            return;
        }
        let home = Path::new("/var/lib/boxlite");

        let readonly = TempDir::new().unwrap();
        fs::set_permissions(readonly.path(), fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(prepare_locks_dir_under(home, readonly.path()), None);
        fs::set_permissions(readonly.path(), fs::Permissions::from_mode(0o755)).unwrap();

        // An entry at our uid directory that is not ours: refuse it.
        let squatted = TempDir::new().unwrap();
        let squat = squatted.path().join(format!("boxlite-{}", current_uid()));
        fs::write(&squat, b"").unwrap();
        assert_eq!(prepare_locks_dir_under(home, squatted.path()), None);
        assert_eq!(fs::read_dir(squatted.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_root_that_is_not_a_tmpfs_is_never_assumed_to_be_in_memory() {
        let root = TempDir::new().unwrap();
        if is_writable_tmpfs(root.path()) {
            // The temp dir itself is a tmpfs here; nothing non-tmpfs to probe.
            return;
        }
        assert_eq!(
            locks_dir_under(Path::new("/var/lib/boxlite"), root.path()),
            None
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tmpfs_locks_dir_uses_dev_shm_only_when_it_is_a_writable_tmpfs() {
        let home = Path::new("/var/lib/boxlite");
        let used = locks_dir_under(home, Path::new("/dev/shm")).is_some();
        assert!(
            !used || is_writable_tmpfs(Path::new("/dev/shm")),
            "a /dev/shm that is not a writable tmpfs must never be used"
        );
        // A directory on a disk filesystem is never a candidate, whatever its
        // permissions; systemd-tmpfiles also ages /tmp.
        let disk = std::env::current_dir().unwrap();
        assert!(!is_writable_tmpfs(&disk));
        assert_eq!(locks_dir_under(home, &disk), None);
        assert!(!disk.join(format!("boxlite-{}", current_uid())).exists());
    }

    #[test]
    fn tmp_file_manager_creates_a_private_lock_dir_and_allocates() {
        let temp = TempDir::new().unwrap();
        let lock_dir = temp.path().join("boxlite-0/home/locks");
        let manager = TmpFileLockManager::new(&lock_dir).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&lock_dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "the shared tmpfs must not expose lock files to other users"
        );

        let id = manager.allocate().unwrap();
        assert!(lock_dir.join(id.to_string()).is_file());
        assert_eq!(manager.allocated_count().unwrap(), 1);
        assert_eq!(manager.retrieve(id).unwrap().id(), id);
        manager.free(id).unwrap();
        assert!(!lock_dir.join(id.to_string()).exists());
    }

    #[test]
    fn tmpfs_locks_dir_skips_a_root_whose_locks_dir_the_owner_cannot_write() {
        use std::os::unix::fs::PermissionsExt;
        let home = Path::new("/var/lib/boxlite");
        let root = TempDir::new().unwrap();
        let locks =
            prepare_locks_dir_under(home, root.path()).expect("a fresh root is a candidate");
        // Readable and owned by this user, yet unable to take a lock file.
        for mode in [0o500, 0o600, 0o400] {
            fs::set_permissions(&locks, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                prepare_locks_dir_under(home, root.path()),
                None,
                "mode {mode:o} must move on to the next root"
            );
        }
        fs::set_permissions(&locks, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(prepare_locks_dir_under(home, root.path()), Some(locks));
    }

    #[test]
    fn lock_manager_for_keeps_files_in_memory_only_when_a_tmpfs_dir_is_offered() {
        let temp = TempDir::new().unwrap();
        let in_memory = temp.path().join("shm/locks");
        let on_disk = temp.path().join("home/locks");

        let manager = lock_manager_for(Some(in_memory.clone()), &on_disk).unwrap();
        assert!(manager.is_tmp_file_manager());
        let id = manager.allocate().unwrap();
        assert!(in_memory.join(id.to_string()).is_file());
        assert!(
            !on_disk.exists(),
            "an in-memory manager must not touch the home"
        );

        let manager = lock_manager_for(None, &on_disk).unwrap();
        assert!(!manager.is_tmp_file_manager());
        let id = manager.allocate().unwrap();
        assert!(on_disk.join(id.to_string()).is_file());
    }

    #[test]
    fn lock_manager_for_falls_back_when_the_in_memory_manager_cannot_be_built() {
        let temp = TempDir::new().unwrap();
        let not_a_dir = temp.path().join("locks");
        fs::write(&not_a_dir, b"").unwrap();
        let on_disk = temp.path().join("home/locks");
        let manager = lock_manager_for(Some(not_a_dir), &on_disk).unwrap();
        assert!(
            !manager.is_tmp_file_manager(),
            "a failed in-memory construction must fall back, not fail the runtime"
        );
        let id = manager.allocate().unwrap();
        assert!(on_disk.join(id.to_string()).is_file());
    }

    /// One lock file creation under an I/O storm.
    const CREATE_LATENCY: Duration = Duration::from_millis(200);
    /// The concurrent creates that queued on one runner in the field report.
    const CONCURRENT_CREATORS: usize = 14;

    fn slow_tmp_manager() -> (TmpFileLockManager, TempDir) {
        let (manager, temp) = create_tmp_manager();
        let manager = manager.with_create_hook(|| {
            thread::sleep(CREATE_LATENCY);
            Ok(())
        });
        (manager, temp)
    }

    /// Run `op` per thread, released together by a barrier. Returns the wall
    /// time and each thread's result in thread order.
    fn concurrent_run<T: Send>(
        threads: usize,
        op: impl Fn(usize) -> T + Sync,
    ) -> (Duration, Vec<T>) {
        let barrier = Barrier::new(threads);
        let start = Instant::now();
        let results = thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|i| {
                    let barrier = &barrier;
                    let op = &op;
                    scope.spawn(move || {
                        barrier.wait();
                        op(i)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        (start.elapsed(), results)
    }

    /// Every creator pays only its own `CREATE_LATENCY`: finishing in under
    /// half the serialized time rules out queueing on the allocation lock.
    fn assert_creations_do_not_serialize(elapsed: Duration) {
        let serialized = CREATE_LATENCY * CONCURRENT_CREATORS as u32;
        assert!(
            elapsed < serialized / 2,
            "lock file creation still runs inside the allocation lock: \
             {elapsed:?} for {CONCURRENT_CREATORS} creators, serialized would be {serialized:?}"
        );
    }

    fn lock_files(lock_dir: &Path) -> HashSet<LockId> {
        fs::read_dir(lock_dir)
            .expect("read lock directory")
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .map(LockId)
            .collect()
    }

    /// xorshift64 with per-thread seeds, so the interleavings vary without
    /// an RNG dependency.
    struct Xorshift(u64);

    impl Xorshift {
        fn new(seed: usize) -> Self {
            Self((seed as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        }

        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn injected_io_error() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, "injected create failure")
    }

    #[test]
    fn tmp_allocate_pays_only_its_own_file_creation() {
        let (manager, _temp) = slow_tmp_manager();

        let (elapsed, ids) = concurrent_run(CONCURRENT_CREATORS, |_| manager.allocate().unwrap());

        assert_creations_do_not_serialize(elapsed);
        let ids: HashSet<LockId> = ids.into_iter().collect();
        assert_eq!(
            ids.len(),
            CONCURRENT_CREATORS,
            "concurrent allocators received duplicate IDs"
        );
        for id in &ids {
            assert!(
                manager.inner.lock_path(*id).exists(),
                "returned ID {id} has no lock file"
            );
        }
        assert_eq!(
            manager.allocated_count().unwrap() as usize,
            CONCURRENT_CREATORS
        );
        assert_eq!(lock_files(&manager.inner.lock_dir), ids);
    }

    #[test]
    fn tmp_allocate_and_retrieve_pays_only_its_own_file_creation() {
        let (manager, _temp) = slow_tmp_manager();

        let (elapsed, locks) = concurrent_run(CONCURRENT_CREATORS, |i| {
            manager.allocate_and_retrieve(LockId(i as u32)).unwrap()
        });

        assert_creations_do_not_serialize(elapsed);
        for (i, lock) in locks.iter().enumerate() {
            assert_eq!(lock.id(), LockId(i as u32));
            assert!(manager.inner.lock_path(lock.id()).exists());
        }
        assert_eq!(
            manager.allocated_count().unwrap() as usize,
            CONCURRENT_CREATORS
        );
    }

    #[test]
    fn tmp_concurrent_allocate_and_free_keep_live_ids_unique() {
        const THREADS: usize = 64;
        const ALLOCATIONS: usize = 100;
        let (manager, _temp) = create_tmp_manager();
        // Slot i is set while some thread holds ID i. It is cleared before
        // `free` so the next holder never observes a stale flag. No ID can
        // exceed THREADS * ALLOCATIONS because that many are never live.
        let live: Vec<AtomicBool> = (0..THREADS * ALLOCATIONS)
            .map(|_| AtomicBool::new(false))
            .collect();

        let stats = thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|t| {
                    let manager = &manager;
                    let live = &live;
                    scope.spawn(move || {
                        let mut rng = Xorshift::new(t);
                        let (mut held, mut freed, mut raced) = (Vec::new(), 0usize, 0usize);
                        for _ in 0..ALLOCATIONS {
                            match manager.allocate() {
                                Ok(id) => {
                                    assert!(
                                        manager.inner.lock_path(id).exists(),
                                        "returned ID {id} has no lock file"
                                    );
                                    assert!(
                                        !live[id.0 as usize].swap(true, Ordering::SeqCst),
                                        "ID {id} was handed out twice while live"
                                    );
                                    held.push(id);
                                }
                                // The allocate/free window: `free` dropped the
                                // set entry before its file. This is the only
                                // permitted failure.
                                Err(BoxliteError::Internal(message))
                                    if message.contains("already exists") =>
                                {
                                    raced += 1;
                                }
                                Err(error) => panic!("unexpected allocate error: {error}"),
                            }
                            if !held.is_empty() && rng.next().is_multiple_of(3) {
                                let index = (rng.next() % held.len() as u64) as usize;
                                let id = held.swap_remove(index);
                                live[id.0 as usize].store(false, Ordering::SeqCst);
                                manager.free(id).expect("freeing a live ID");
                                freed += 1;
                            }
                        }
                        (held.len(), freed, raced)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });

        let held: usize = stats.iter().map(|(held, _, _)| held).sum();
        let freed: usize = stats.iter().map(|(_, freed, _)| freed).sum();
        let raced: usize = stats.iter().map(|(_, _, raced)| raced).sum();
        eprintln!("{THREADS} threads: {held} live, {freed} freed, {raced} allocate/free races");
        for (thread_held, thread_freed, thread_raced) in &stats {
            assert_eq!(
                thread_held + thread_freed + thread_raced,
                ALLOCATIONS,
                "every allocation is held, freed or lost to the allocate/free race"
            );
        }
        let live_ids: HashSet<LockId> = live
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.load(Ordering::SeqCst))
            .map(|(id, _)| LockId(id as u32))
            .collect();
        assert_eq!(live_ids.len(), held);
        assert_eq!(
            manager.allocated_count().unwrap() as usize,
            held,
            "the allocated set must match the live IDs"
        );
        assert_eq!(
            lock_files(&manager.inner.lock_dir),
            live_ids,
            "every live ID has a file and no stale file remains"
        );
    }

    #[test]
    fn tmp_allocate_undoes_the_reservation_when_file_creation_fails() {
        let (manager, _temp) = create_tmp_manager();
        // The allocate/free window leaves a file for an ID free in the set.
        fs::write(manager.inner.lock_path(LockId(0)), b"").unwrap();
        assert!(matches!(
            manager.allocate().unwrap_err(),
            BoxliteError::Internal(message) if message.contains("already exists")
        ));
        assert_eq!(
            manager.allocated_count().unwrap(),
            0,
            "a failed creation must release the ID"
        );
        fs::remove_file(manager.inner.lock_path(LockId(0))).unwrap();
        assert_eq!(
            manager.allocate().unwrap(),
            LockId(0),
            "the reserved ID must be available again"
        );

        let (manager, _temp) = create_tmp_manager();
        let attempts = AtomicUsize::new(0);
        let manager = manager.with_create_hook(move || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(injected_io_error())
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            manager.allocate().unwrap_err(),
            BoxliteError::Storage(_)
        ));
        assert_eq!(manager.allocated_count().unwrap(), 0);
        assert!(!manager.inner.lock_path(LockId(0)).exists());
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }

    #[test]
    fn tmp_allocate_and_retrieve_undoes_the_reservation_when_file_creation_fails() {
        let (manager, _temp) = create_tmp_manager();
        fs::write(manager.inner.lock_path(LockId(42)), b"").unwrap();
        assert!(matches!(
            manager
                .allocate_and_retrieve(LockId(42))
                .err()
                .expect("a lingering file rejects the ID"),
            BoxliteError::InvalidState(_)
        ));
        assert_eq!(
            manager.allocated_count().unwrap(),
            0,
            "a failed creation must release the ID"
        );
        fs::remove_file(manager.inner.lock_path(LockId(42))).unwrap();
        assert_eq!(
            manager.allocate_and_retrieve(LockId(42)).unwrap().id(),
            LockId(42)
        );

        let (manager, _temp) = create_tmp_manager();
        let attempts = AtomicUsize::new(0);
        let manager = manager.with_create_hook(move || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(injected_io_error())
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            manager
                .allocate_and_retrieve(LockId(7))
                .err()
                .expect("the injected failure rejects the ID"),
            BoxliteError::Storage(_)
        ));
        assert_eq!(manager.allocated_count().unwrap(), 0);
        assert!(!manager.inner.lock_path(LockId(7)).exists());
        assert_eq!(
            manager.allocate_and_retrieve(LockId(7)).unwrap().id(),
            LockId(7)
        );
    }

    #[test]
    fn tmp_allocate_and_retrieve_leaves_a_directory_at_the_lock_path_in_place() {
        let (manager, _temp) = create_tmp_manager();
        let path = manager.inner.lock_path(LockId(3));
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            manager
                .allocate_and_retrieve(LockId(3))
                .err()
                .expect("a directory at the lock path rejects the ID"),
            BoxliteError::InvalidState(_)
        ));
        assert!(path.is_dir(), "a foreign path must be left alone");
        assert_eq!(manager.allocated_count().unwrap(), 0);
    }

    #[test]
    fn tmp_allocate_undoes_the_reservation_when_file_creation_panics() {
        let (manager, _temp) = create_tmp_manager();
        let first = AtomicBool::new(true);
        let manager = manager.with_create_hook(move || {
            if first.swap(false, Ordering::SeqCst) {
                panic!("injected lock file creation panic");
            }
            Ok(())
        });

        assert!(
            catch_unwind(AssertUnwindSafe(|| manager.allocate())).is_err(),
            "the panic must propagate"
        );
        assert_eq!(
            manager.allocated_count().unwrap(),
            0,
            "a panicking creation must release the ID"
        );
        assert!(!manager.inner.lock_path(LockId(0)).exists());
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }

    #[test]
    fn tmp_allocate_and_retrieve_undoes_the_reservation_when_file_creation_panics() {
        let (manager, _temp) = create_tmp_manager();
        let first = AtomicBool::new(true);
        let manager = manager.with_create_hook(move || {
            if first.swap(false, Ordering::SeqCst) {
                panic!("injected lock file creation panic");
            }
            Ok(())
        });

        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                manager.allocate_and_retrieve(LockId(9))
            }))
            .is_err(),
            "the panic must propagate"
        );
        assert_eq!(
            manager.allocated_count().unwrap(),
            0,
            "a panicking creation must release the ID"
        );
        assert!(!manager.inner.lock_path(LockId(9)).exists());
        assert_eq!(
            manager.allocate_and_retrieve(LockId(9)).unwrap().id(),
            LockId(9)
        );
    }

    #[test]
    fn tmp_concurrent_allocate_and_retrieve_of_one_id_admits_exactly_one() {
        let (manager, _temp) = create_tmp_manager();

        let (_, results) = concurrent_run(CONCURRENT_CREATORS, |_| {
            manager.allocate_and_retrieve(LockId(7)).map(|_| ())
        });

        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one caller may claim an ID"
        );
        for result in results.iter().filter(|result| result.is_err()) {
            assert!(matches!(result, Err(BoxliteError::InvalidState(_))));
        }
        assert!(manager.inner.lock_path(LockId(7)).exists());
        assert_eq!(manager.allocated_count().unwrap(), 1);
        manager.free(LockId(7)).unwrap();
        assert_eq!(
            manager.allocate_and_retrieve(LockId(7)).unwrap().id(),
            LockId(7)
        );
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "tests/flock_errno.rs"]
mod flock_errno_tests;

#[cfg(test)]
#[path = "tests/benchmark.rs"]
mod benchmark_tests;

#[cfg(test)]
#[path = "tests/allocation_cursor.rs"]
mod allocation_cursor_tests;
