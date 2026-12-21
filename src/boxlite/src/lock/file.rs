//! File-based lock manager for cross-process locking.
//!
//! This implementation uses flock(2) for actual locking and file existence
//! for allocation tracking. It is multiprocess-safe and suitable for production use.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use super::{LockGates, LockId, LockManager, Locker};
use super::{lock_already_allocated, lock_not_allocated, lock_not_found};

/// Test seam run before a lock file is created, outside every manager lock.
#[cfg(test)]
type CreateHook = Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>;

/// File-based lock manager for cross-process locking.
///
/// Locks are represented as files in a directory. File existence indicates
/// allocation state, and flock(2) is used for actual locking.
///
/// Allocation reserves an ID in memory first and creates its lock file outside
/// the allocation lock, so a slow disk delays only the allocator that pays it
/// instead of queueing every concurrent allocator. A failed or panicking file
/// creation removes the reservation.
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
    /// Serializes reserving an ID in `allocated`. It is never held while a
    /// lock file is created, so disk latency cannot queue allocators.
    alloc_lock: Mutex<()>,
    gates: LockGates,
    #[cfg(test)]
    create_hook: Option<CreateHook>,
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
            alloc_lock: Mutex::new(()),
            gates: LockGates::default(),
            #[cfg(test)]
            create_hook: None,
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

    /// Find the lowest ID absent from `allocated`.
    fn next_available_id(allocated: &HashSet<LockId>) -> LockId {
        let mut id = 0u32;
        while allocated.contains(&LockId(id)) {
            id = id.checked_add(1).expect("lock ID overflow");
        }
        LockId(id)
    }

    /// Reserve the lowest free ID in one `alloc_lock` critical section, so
    /// concurrent allocators never reserve the same ID. The caller creates the
    /// lock file afterwards, outside the lock, and undoes the reservation if
    /// that fails.
    fn reserve_next_id(&self) -> LockId {
        let _guard = self.alloc_lock.lock().unwrap();
        let mut allocated = self.allocated.write().unwrap();
        let id = Self::next_available_id(&allocated);
        allocated.insert(id);
        id
    }

    /// Create the lock file at `path`. This runs outside `alloc_lock` so that
    /// one allocator's disk latency cannot serialize the others.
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

    /// Run `hook` before every lock file creation, after the ID is reserved.
    #[cfg(test)]
    fn with_create_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn() -> std::io::Result<()> + Send + Sync + 'static,
    {
        self.create_hook = Some(Arc::new(hook));
        self
    }
}

impl LockManager for FileLockManager {
    fn allocate(&self) -> BoxliteResult<LockId> {
        let id = self.reserve_next_id();
        let mut reservation = Reservation::new(self, id);
        let path = self.lock_path(id);

        // Create lock file with O_EXCL to atomically check and create, outside
        // the allocation lock.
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
        // Atomic check-and-reserve: the ID is given, so only the set decides.
        {
            let _guard = self.alloc_lock.lock().unwrap();
            let mut allocated = self.allocated.write().unwrap();
            if !allocated.insert(id) {
                return Err(lock_already_allocated(id));
            }
        }

        let mut reservation = Reservation::new(self, id);
        let path = self.lock_path(id);

        // Create lock file with O_EXCL, outside the allocation lock.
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
            gate: self.gates.get(id),
        }))
    }

    fn free(&self, id: LockId) -> BoxliteResult<()> {
        let path = self.lock_path(id);

        // Remove from tracking
        {
            let mut allocated = self.allocated.write().unwrap();
            if !allocated.remove(&id) {
                return Err(lock_not_allocated(id));
            }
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

/// Removes a reserved ID from `allocated` when dropped before
/// [`Self::disarm`], so a failed or panicking lock-file creation leaves no
/// ID without a file behind.
struct Reservation<'a> {
    manager: &'a FileLockManager,
    id: LockId,
    armed: bool,
}

impl<'a> Reservation<'a> {
    fn new(manager: &'a FileLockManager, id: LockId) -> Self {
        Self {
            manager,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.manager.allocated.write().unwrap().remove(&self.id);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;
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

    /// One lock file creation under an I/O storm.
    const CREATE_LATENCY: Duration = Duration::from_millis(200);
    /// The concurrent creates that queued on one runner in the field report.
    const CONCURRENT_CREATORS: usize = 14;

    fn slow_disk_manager() -> (FileLockManager, TempDir) {
        let (manager, temp) = create_test_manager();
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
    fn allocate_pays_only_its_own_file_creation() {
        let (manager, _temp) = slow_disk_manager();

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
                manager.lock_path(*id).exists(),
                "returned ID {id} has no lock file"
            );
        }
        assert_eq!(
            manager.allocated_count().unwrap() as usize,
            CONCURRENT_CREATORS
        );
        assert_eq!(lock_files(&manager.lock_dir), ids);
    }

    #[test]
    fn allocate_and_retrieve_pays_only_its_own_file_creation() {
        let (manager, _temp) = slow_disk_manager();

        let (elapsed, locks) = concurrent_run(CONCURRENT_CREATORS, |i| {
            manager.allocate_and_retrieve(LockId(i as u32)).unwrap()
        });

        assert_creations_do_not_serialize(elapsed);
        for (i, lock) in locks.iter().enumerate() {
            assert_eq!(lock.id(), LockId(i as u32));
            assert!(manager.lock_path(lock.id()).exists());
        }
        assert_eq!(
            manager.allocated_count().unwrap() as usize,
            CONCURRENT_CREATORS
        );
    }

    #[test]
    fn concurrent_allocate_and_free_keep_live_ids_unique() {
        const THREADS: usize = 64;
        const ALLOCATIONS: usize = 100;
        let (manager, _temp) = create_test_manager();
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
                                        manager.lock_path(id).exists(),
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
            lock_files(&manager.lock_dir),
            live_ids,
            "every live ID has a file and no stale file remains"
        );
    }

    #[test]
    fn allocate_undoes_the_reservation_when_file_creation_fails() {
        let (manager, _temp) = create_test_manager();
        // The allocate/free window leaves a file for an ID free in the set.
        fs::write(manager.lock_path(LockId(0)), b"").unwrap();
        assert!(matches!(
            manager.allocate().unwrap_err(),
            BoxliteError::Internal(message) if message.contains("already exists")
        ));
        assert_eq!(
            manager.allocated_count().unwrap(),
            0,
            "a failed creation must release the ID"
        );
        fs::remove_file(manager.lock_path(LockId(0))).unwrap();
        assert_eq!(
            manager.allocate().unwrap(),
            LockId(0),
            "the reserved ID must be available again"
        );

        let (manager, _temp) = create_test_manager();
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
        assert!(!manager.lock_path(LockId(0)).exists());
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }

    #[test]
    fn allocate_and_retrieve_undoes_the_reservation_when_file_creation_fails() {
        let (manager, _temp) = create_test_manager();
        fs::write(manager.lock_path(LockId(42)), b"").unwrap();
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
        fs::remove_file(manager.lock_path(LockId(42))).unwrap();
        assert_eq!(
            manager.allocate_and_retrieve(LockId(42)).unwrap().id(),
            LockId(42)
        );

        let (manager, _temp) = create_test_manager();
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
        assert!(!manager.lock_path(LockId(7)).exists());
        assert_eq!(
            manager.allocate_and_retrieve(LockId(7)).unwrap().id(),
            LockId(7)
        );
    }

    #[test]
    fn allocate_undoes_the_reservation_when_file_creation_panics() {
        let (manager, _temp) = create_test_manager();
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
        assert!(!manager.lock_path(LockId(0)).exists());
        assert_eq!(manager.allocate().unwrap(), LockId(0));
    }

    #[test]
    fn allocate_and_retrieve_undoes_the_reservation_when_file_creation_panics() {
        let (manager, _temp) = create_test_manager();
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
        assert!(!manager.lock_path(LockId(9)).exists());
        assert_eq!(
            manager.allocate_and_retrieve(LockId(9)).unwrap().id(),
            LockId(9)
        );
    }

    #[test]
    fn concurrent_allocate_and_retrieve_of_one_id_admits_exactly_one() {
        let (manager, _temp) = create_test_manager();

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
        assert!(manager.lock_path(LockId(7)).exists());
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
