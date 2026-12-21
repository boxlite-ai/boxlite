//! Content-addressed shim and firmware shared by jailed boxes in one runtime home.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use filetime::FileTime;
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant, SystemTime};

/// Bound how long staging waits on singleflight or source locks before falling back.
const SOURCE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// Hidden completion marker written after all generation files are copied.
const STAMP: &str = ".complete";
const STAMP_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// Hidden namespace for temporary directories outside the published digest names.
const STAGING_PREFIX: &str = ".staging.";
/// Give in-progress staging an hour before treating its directory as abandoned.
const STAGING_ORPHAN_TTL: Duration = Duration::from_secs(60 * 60);
/// Retire idle debug generations after an hour to limit buildup from rebuilds.
const STALE_TTL_DEBUG: Duration = Duration::from_secs(60 * 60);
/// Keep idle release generations for a week so intermittent runs can reuse them.
const STALE_TTL_RELEASE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Skip memoization within two seconds of a source change to account for coarse timestamps.
const RACY_STAT_WINDOW: Duration = Duration::from_secs(2);
/// Record whether debug assertions are enabled so cleanup can pick the retention period.
const BUILD_PROFILE: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};
/// Use a 64-bit SHA-256 prefix to keep generation directory names short.
const DIGEST_BYTES: usize = 8;
/// A generation name has two hexadecimal digits per digest byte.
const DIGEST_HEX_LEN: usize = DIGEST_BYTES * 2;
/// Hash file contents in 64 KiB chunks to amortize reads.
const HASH_BUFFER_BYTES: usize = 64 * 1024;
/// Let everyone traverse staged directories and execute shims, with writes limited to the owner.
#[cfg(unix)]
const EXECUTABLE_MODE: u32 = 0o755;
/// Let everyone read firmware, with writes limited to the owner and no execute bits.
#[cfg(unix)]
const FIRMWARE_MODE: u32 = 0o644;
/// Synthetic read-only directory inside Bubblewrap for symlinked runtime layouts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const BWRAP_SANDBOX_SHIM_DIR: &str = "/run/boxlite-shim";

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
type MemoKey = (PathBuf, Option<&'static str>);
static MEMO: LazyLock<RwLock<HashMap<MemoKey, Arc<MemoEntry>>>> = LazyLock::new(RwLock::default);
static LIFECYCLE_LOCK: RwLock<()> = RwLock::new(());
type StageFlight = Mutex<Option<Arc<MemoEntry>>>;
type StageFlights = HashMap<(PathBuf, PathBuf, Option<&'static str>), Weak<StageFlight>>;
static STAGE_FLIGHTS: LazyLock<Mutex<StageFlights>> = LazyLock::new(Mutex::default);
#[derive(Clone, PartialEq, Eq, Hash)]
struct AsyncFlightKey {
    cache_dir: PathBuf,
    source_key: PathBuf,
    companion_prefix: Option<&'static str>,
    fingerprints: Vec<FileFingerprint>,
}
type AsyncStageFlight = tokio::sync::OnceCell<Result<PathBuf, AsyncStageError>>;
type AsyncStageFlights = HashMap<AsyncFlightKey, Weak<AsyncStageFlight>>;
static ASYNC_STAGE_FLIGHTS: LazyLock<Mutex<AsyncStageFlights>> = LazyLock::new(Mutex::default);

#[derive(Clone)]
enum AsyncStageError {
    Storage(String),
    Engine(String),
}

impl AsyncStageError {
    fn from_err(err: BoxliteError) -> Self {
        match err {
            BoxliteError::Storage(msg) => Self::Storage(msg),
            BoxliteError::Engine(msg) => Self::Engine(msg),
            other => Self::Engine(other.to_string()),
        }
    }

    fn into_err(self) -> BoxliteError {
        match self {
            Self::Storage(msg) => BoxliteError::Storage(msg),
            Self::Engine(msg) => BoxliteError::Engine(msg),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedRuntimeFile {
    pub(crate) canonical_source: PathBuf,
    pub(crate) logical_name: OsString,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedRuntimeFiles {
    pub(crate) files: Vec<ResolvedRuntimeFile>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) has_symlink: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct BwrapShimMountPlan {
    pub(crate) ro_binds: Vec<(PathBuf, PathBuf)>,
    pub(crate) executable: PathBuf,
    pub(crate) ld_library_path: Option<String>,
}

fn shim_parent_dir(shim: &Path) -> &Path {
    shim.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn is_companion_filename(
    filename: &OsStr,
    binary_name: &OsStr,
    companion_prefix: Option<&str>,
) -> bool {
    companion_prefix.is_some_and(|prefix| {
        filename != binary_name && filename.as_encoded_bytes().starts_with(prefix.as_bytes())
    })
}

/// Resolve `binary` and any adjacent companion libraries matching `companion_prefix`.
///
/// Tracks each entry's canonical file path alongside its logical filename in
/// `binary`'s directory, plus whether any resolved entry is a symlink.
/// Non-existent or non-file binaries return an empty result.
pub(crate) fn resolve_runtime_files_with_prefix(
    binary: &Path,
    companion_prefix: Option<&str>,
) -> ResolvedRuntimeFiles {
    let Some(binary_name) = binary.file_name().filter(|name| !name.is_empty()) else {
        return ResolvedRuntimeFiles::default();
    };
    let dir = shim_parent_dir(binary);

    let Ok(link_meta) = fs::symlink_metadata(binary) else {
        return ResolvedRuntimeFiles::default();
    };
    let Ok(meta) = fs::metadata(binary) else {
        return ResolvedRuntimeFiles::default();
    };
    if !meta.is_file() {
        return ResolvedRuntimeFiles::default();
    }

    let mut has_symlink = link_meta.file_type().is_symlink();
    let canonical_binary = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let mut files = vec![ResolvedRuntimeFile {
        canonical_source: canonical_binary,
        logical_name: binary_name.to_os_string(),
    }];

    if companion_prefix.is_some()
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let filename = entry.file_name();
            if !is_companion_filename(&filename, binary_name, companion_prefix) {
                continue;
            }
            let entry_path = entry.path();
            if fs::metadata(&entry_path).is_ok_and(|m| m.is_file()) {
                if fs::symlink_metadata(&entry_path).is_ok_and(|lm| lm.file_type().is_symlink()) {
                    has_symlink = true;
                }
                let canonical = entry_path.canonicalize().unwrap_or(entry_path);
                files.push(ResolvedRuntimeFile {
                    canonical_source: canonical,
                    logical_name: filename,
                });
            }
        }
    }

    files.sort_unstable_by(|a, b| a.logical_name.cmp(&b.logical_name));
    ResolvedRuntimeFiles { files, has_symlink }
}

/// Plan Bubblewrap read-only mounts, executable path, and optional `LD_LIBRARY_PATH`.
///
/// When `binary` or any matched companion library is a symlink (e.g., an unstaged
/// `target/<profile>/runtime/` fallback), resolved targets are mapped into
/// [`BWRAP_SANDBOX_SHIM_DIR`] so relative symlinks do not dangle or collide with
/// directory mounts inside the mount namespace. `LD_LIBRARY_PATH` is emitted only
/// when `companion_prefix` is `Some(_)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn plan_bwrap_shim_mounts(
    binary: &Path,
    companion_prefix: Option<&str>,
) -> BwrapShimMountPlan {
    let shim_dir = binary
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let resolved = resolve_runtime_files_with_prefix(binary, companion_prefix);
    if resolved.has_symlink
        && let Some(binary_name) = binary.file_name().filter(|name| !name.is_empty())
    {
        let sandbox_dir = Path::new(BWRAP_SANDBOX_SHIM_DIR);
        let ro_binds = resolved
            .files
            .into_iter()
            .map(|file| (file.canonical_source, sandbox_dir.join(file.logical_name)))
            .collect();
        let ld_library_path = companion_prefix.map(|_| {
            if shim_dir.is_empty() {
                BWRAP_SANDBOX_SHIM_DIR.to_string()
            } else {
                format!("{BWRAP_SANDBOX_SHIM_DIR}:{shim_dir}")
            }
        });
        return BwrapShimMountPlan {
            ro_binds,
            executable: sandbox_dir.join(binary_name),
            ld_library_path,
        };
    }

    BwrapShimMountPlan {
        ro_binds: Vec::new(),
        executable: binary.to_path_buf(),
        ld_library_path: companion_prefix.map(|_| shim_dir),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileFingerprint {
    name: OsString,
    len: u64,
    mtime: FileTime,
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(unix)]
    ctime: FileTime,
}

impl FileFingerprint {
    fn new(name: OsString, metadata: &Metadata) -> Self {
        Self {
            name,
            len: metadata.len(),
            mtime: FileTime::from_last_modification_time(metadata),
            #[cfg(unix)]
            inode: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            ctime: FileTime::from_unix_time(metadata.ctime(), metadata.ctime_nsec() as u32),
        }
    }

    fn older_than(&self, cutoff: FileTime) -> bool {
        #[cfg(unix)]
        if self.ctime >= cutoff {
            return false;
        }
        self.mtime < cutoff
    }

    fn check_metadata(&self, path: &Path, metadata: &Metadata) -> io::Result<()> {
        if *self == Self::new(self.name.clone(), metadata) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "source changed: {}",
            path.display()
        )))
    }
}

struct MemoEntry {
    fingerprints: Vec<FileFingerprint>,
    digest: String,
}

fn collect_sources(
    shim: &Path,
    dir: &Path,
    name: &OsStr,
    companion_prefix: Option<&str>,
) -> io::Result<Vec<FileFingerprint>> {
    let metadata = fs::metadata(shim)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shim must be a file",
        ));
    }
    let mut files = vec![FileFingerprint::new(name.to_os_string(), &metadata)];
    if companion_prefix.is_some() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let filename = entry.file_name();
            if !is_companion_filename(&filename, name, companion_prefix) {
                continue;
            }
            match fs::metadata(entry.path()) {
                Ok(metadata) if metadata.is_file() => {
                    files.push(FileFingerprint::new(filename, &metadata));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

fn memoized_digest(
    key: &Path,
    companion_prefix: Option<&'static str>,
    files: &[FileFingerprint],
) -> Option<Arc<MemoEntry>> {
    MEMO.read()
        .get(&(key.to_path_buf(), companion_prefix))
        .filter(|entry| entry.fingerprints == files)
        .cloned()
}

fn remember_digest(key: &Path, companion_prefix: Option<&'static str>, entry: &Arc<MemoEntry>) {
    MEMO.write()
        .insert((key.to_path_buf(), companion_prefix), Arc::clone(entry));
}

fn stable_sources(files: &[FileFingerprint], now: SystemTime) -> bool {
    let cutoff = FileTime::from_system_time(now - RACY_STAT_WINDOW);
    files.iter().all(|f| f.older_than(cutoff))
}

fn digest_at(
    key: &Path,
    companion_prefix: Option<&'static str>,
    dir: &Path,
    files: &[FileFingerprint],
    now: SystemTime,
) -> io::Result<Arc<MemoEntry>> {
    if let Some(entry) = memoized_digest(key, companion_prefix, files) {
        return Ok(entry);
    }
    let mut hash = Sha256::new();
    let mut buffer = [0; HASH_BUFFER_BYTES];
    for source in files {
        let name = source.name.as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(source.len.to_le_bytes());
        let path = dir.join(&source.name);
        let mut file = fs::File::open(&path)?;
        loop {
            let len = file.read(&mut buffer)?;
            if len == 0 {
                break;
            }
            hash.update(&buffer[..len]);
        }
        source.check_metadata(&path, &file.metadata()?)?;
    }
    let entry = Arc::new(MemoEntry {
        fingerprints: files.to_vec(),
        digest: hex::encode(&hash.finalize()[..DIGEST_BYTES]),
    });
    if stable_sources(files, now) {
        remember_digest(key, companion_prefix, &entry);
    }
    Ok(entry)
}

fn digest_name(bytes: &[u8]) -> bool {
    bytes.len() == DIGEST_HEX_LEN
        && bytes
            .iter()
            .all(|&b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
pub(crate) fn lock_source(cache_dir: &Path, source_key: &Path) -> io::Result<fs::File> {
    lock_source_until(cache_dir, source_key, Instant::now() + SOURCE_LOCK_TIMEOUT)
}

fn lock_source_until(
    cache_dir: &Path,
    source_key: &Path,
    deadline: Instant,
) -> io::Result<fs::File> {
    let name = cache_dir.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut dir = name.to_os_string();
    dir.push(".sources");
    let locks = cache_dir.with_file_name(dir);
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(&locks)?;
    let name = hex::encode(Sha256::digest(source_key.as_os_str().as_encoded_bytes()));
    // Never unlink lock files: waiters may still have the original inode open.
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(locks.join(name))?;
    let mut backoff = Duration::from_millis(1);
    const MAX_BACKOFF: Duration = Duration::from_millis(25);
    loop {
        // SAFETY: `file` owns the open descriptor and closing it releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for shim source lock",
                    ));
                }
                std::thread::sleep(backoff.min(deadline - now));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            _ => return Err(err),
        }
    }
}

fn fingerprint_key(files: &[FileFingerprint]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for f in files {
        let name = f.name.as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(f.len.to_le_bytes());
        for t in [f.mtime, f.ctime] {
            hash.update(t.unix_seconds().to_le_bytes());
            hash.update(t.nanoseconds().to_le_bytes());
        }
        hash.update(f.inode.0.to_le_bytes());
        hash.update(f.inode.1.to_le_bytes());
    }
    hash.finalize().into()
}

fn read_digest(mut lock: &fs::File, key: &[u8; 32]) -> Option<String> {
    let mut record = [0; 32 + DIGEST_HEX_LEN];
    lock.read_exact(&mut record).ok()?;
    let (stored_key, digest) = record.split_at(32);
    (stored_key == key && digest_name(digest)).then(|| String::from_utf8_lossy(digest).into_owned())
}

fn write_digest(mut lock: &fs::File, key: &[u8; 32], digest: &str) -> io::Result<()> {
    lock.rewind()?;
    lock.set_len(0)?;
    lock.write_all(key)?;
    lock.write_all(digest.as_bytes())
}

fn complete_stamp(target: &Path, files: &[FileFingerprint]) -> Option<Metadata> {
    let stamp = fs::metadata(target.join(STAMP)).ok()?;
    (stamp.is_file()
        && files.iter().all(|file| {
            fs::metadata(target.join(&file.name))
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.len)
        }))
    .then_some(stamp)
}

fn refresh_stamp(path: &Path, stamp: &Metadata, now: SystemTime) {
    if refresh_due(stamp, now) {
        let _ = filetime::set_file_mtime(path.join(STAMP), FileTime::from_system_time(now));
    }
}

fn refresh_due(stamp: &Metadata, now: SystemTime) -> bool {
    stamp.modified().is_ok_and(|time| {
        now.duration_since(time)
            .is_ok_and(|age| age >= STAMP_REFRESH_INTERVAL)
    })
}

fn cache_hit(target: &Path, files: &[FileFingerprint]) -> bool {
    {
        let _lock = LIFECYCLE_LOCK.read();
        let Some(stamp) = complete_stamp(target, files) else {
            return false;
        };
        if !refresh_due(&stamp, SystemTime::now()) {
            return true;
        }
    }
    // Recheck in case another hit refreshed the stamp or GC retired it.
    let _lock = LIFECYCLE_LOCK.write();
    let Some(stamp) = complete_stamp(target, files) else {
        return false;
    };
    refresh_stamp(target, &stamp, SystemTime::now());
    true
}

struct StagingGuard {
    path: PathBuf,
    published: bool,
}

impl StagingGuard {
    fn publish(mut self, target: &Path, files: &[FileFingerprint]) -> io::Result<bool> {
        let _lock = LIFECYCLE_LOCK.write();
        match fs::rename(&self.path, target) {
            Ok(()) => self.published = true,
            Err(err) => {
                let stamp = complete_stamp(target, files).ok_or(err)?;
                refresh_stamp(target, &stamp, SystemTime::now());
            }
        }
        Ok(self.published)
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct ShimSources<'a> {
    name: &'a OsStr,
    dir: &'a Path,
    source_key: PathBuf,
    files: Vec<FileFingerprint>,
}

fn resolve_shim_sources<'a>(
    shim_path: &'a Path,
    companion_prefix: Option<&'static str>,
) -> io::Result<ShimSources<'a>> {
    let name = shim_path
        .file_name()
        .filter(|name| !name.is_empty() && *name != STAMP)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid shim filename"))?;
    let dir = shim_parent_dir(shim_path);
    // Key by the logical shim path so adjacent companion files stay part of its identity.
    let source_key = dir.canonicalize()?.join(name);
    let files = collect_sources(shim_path, dir, name, companion_prefix)?;
    Ok(ShimSources {
        name,
        dir,
        source_key,
        files,
    })
}

/// Non-blocking hot path that reuses an already-staged shim without waiting on the lifecycle
/// write lock or entering `spawn_blocking`.
#[allow(dead_code)]
pub(crate) fn try_stage_shim_cached(shim_path: &Path, cache_dir: &Path) -> Option<PathBuf> {
    let prefix = Some("libkrunfw.");
    let sources = resolve_shim_sources(shim_path, prefix).ok()?;
    try_stage_shim_cached_from_sources(&sources, prefix, cache_dir, &LIFECYCLE_LOCK)
}

#[cfg(test)]
fn try_stage_shim_cached_with_lock(s: &Path, c: &Path, l: &RwLock<()>) -> Option<PathBuf> {
    let prefix = Some("libkrunfw.");
    let sources = resolve_shim_sources(s, prefix).ok()?;
    try_stage_shim_cached_from_sources(&sources, prefix, c, l)
}

fn try_stage_shim_cached_from_sources(
    sources: &ShimSources<'_>,
    companion_prefix: Option<&'static str>,
    cache_dir: &Path,
    lock: &RwLock<()>,
) -> Option<PathBuf> {
    let entry = memoized_digest(&sources.source_key, companion_prefix, &sources.files)?;
    let target = cache_dir.join(&entry.digest);
    let _lock = lock.try_read()?;
    let stamp = complete_stamp(&target, &entry.fingerprints)?;
    (!refresh_due(&stamp, SystemTime::now()))
        .then(|| target.canonicalize().unwrap_or(target).join(sources.name))
}

fn canonicalize_with_missing_tail(path: &Path) -> PathBuf {
    let (mut missing, mut cur) = (Vec::new(), path);
    loop {
        if let Ok(canon) = cur.canonicalize() {
            return missing.into_iter().rev().fold(canon, |acc, p| acc.join(p));
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        missing.push(name);
        cur = match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
    }
}

/// Async entry point: hits `try_stage_shim_cached` inline, or coalesces cold misses
/// per `(cache_dir, source_key, companion_prefix, fingerprints)` wave so at most one
/// `spawn_blocking` runs while the initializing caller stays active.
pub(crate) async fn stage_shim_async_with_prefix(
    shim_path: &Path,
    cache_dir: &Path,
    companion_prefix: Option<&'static str>,
) -> BoxliteResult<PathBuf> {
    stage_shim_async_with(
        shim_path,
        cache_dir,
        companion_prefix,
        &LIFECYCLE_LOCK,
        |shim, cache| {
            let (shim, cache) = (shim.to_path_buf(), cache.to_path_buf());
            async move {
                tokio::task::spawn_blocking(move || {
                    stage_shim_with_prefix(&shim, &cache, companion_prefix)
                })
                .await
                .map_err(|e| BoxliteError::Engine(format!("Failed to join shim staging: {e}")))?
            }
        },
    )
    .await
}

#[cfg(test)]
pub(crate) async fn stage_shim_async(shim_path: &Path, cache_dir: &Path) -> BoxliteResult<PathBuf> {
    stage_shim_async_with_prefix(shim_path, cache_dir, Some("libkrunfw.")).await
}

async fn stage_shim_async_with<Fut: std::future::Future<Output = BoxliteResult<PathBuf>>>(
    shim_path: &Path,
    cache_dir: &Path,
    companion_prefix: Option<&'static str>,
    lock: &RwLock<()>,
    cold: impl FnOnce(&Path, &Path) -> Fut,
) -> BoxliteResult<PathBuf> {
    let Ok(sources) = resolve_shim_sources(shim_path, companion_prefix) else {
        return cold(shim_path, cache_dir).await;
    };
    if let Some(path) =
        try_stage_shim_cached_from_sources(&sources, companion_prefix, cache_dir, lock)
    {
        return Ok(path);
    }

    let key = AsyncFlightKey {
        cache_dir: canonicalize_with_missing_tail(cache_dir),
        source_key: sources.source_key.clone(),
        companion_prefix,
        fingerprints: sources.files.clone(),
    };
    let flight = {
        let mut flights = ASYNC_STAGE_FLIGHTS.lock();
        flights.retain(|_, f| f.strong_count() != 0);
        let entry = flights.entry(key.clone()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let f = Arc::new(tokio::sync::OnceCell::new());
            *entry = Arc::downgrade(&f);
            f
        })
    };

    let res = flight
        .get_or_init(|| async {
            let outcome = match try_stage_shim_cached_from_sources(
                &sources,
                companion_prefix,
                cache_dir,
                lock,
            ) {
                Some(path) => Ok(path),
                None => cold(shim_path, cache_dir)
                    .await
                    .map_err(AsyncStageError::from_err),
            };
            let mut flights = ASYNC_STAGE_FLIGHTS.lock();
            let cur = flights.get(&key).and_then(Weak::upgrade);
            if cur.is_some_and(|e| Arc::ptr_eq(&e, &flight)) {
                flights.remove(&key);
            }
            outcome
        })
        .await;

    res.clone().map_err(AsyncStageError::into_err)
}

pub(crate) fn stage_shim_with_prefix(
    shim_path: &Path,
    cache_dir: &Path,
    companion_prefix: Option<&'static str>,
) -> BoxliteResult<PathBuf> {
    stage(shim_path, cache_dir, companion_prefix).map_err(|err| {
        BoxliteError::Storage(format!(
            "failed to stage shim {} in {}: {err}",
            shim_path.display(),
            cache_dir.display(),
        ))
    })
}

#[cfg(test)]
pub(crate) fn stage_shim(shim_path: &Path, cache_dir: &Path) -> BoxliteResult<PathBuf> {
    stage_shim_with_prefix(shim_path, cache_dir, Some("libkrunfw."))
}

fn stage(
    shim_path: &Path,
    cache_dir: &Path,
    companion_prefix: Option<&'static str>,
) -> io::Result<PathBuf> {
    stage_with_timeout(
        shim_path,
        cache_dir,
        companion_prefix,
        SystemTime::now(),
        SOURCE_LOCK_TIMEOUT,
        digest_at,
    )
}

#[cfg(test)]
fn stage_with(
    shim_path: &Path,
    cache_dir: &Path,
    now: SystemTime,
    digest: impl FnOnce(
        &Path,
        Option<&'static str>,
        &Path,
        &[FileFingerprint],
        SystemTime,
    ) -> io::Result<Arc<MemoEntry>>,
) -> io::Result<PathBuf> {
    stage_with_timeout(
        shim_path,
        cache_dir,
        Some("libkrunfw."),
        now,
        SOURCE_LOCK_TIMEOUT,
        digest,
    )
}

fn stage_with_timeout(
    shim_path: &Path,
    cache_dir: &Path,
    companion_prefix: Option<&'static str>,
    now: SystemTime,
    timeout: Duration,
    digest: impl FnOnce(
        &Path,
        Option<&'static str>,
        &Path,
        &[FileFingerprint],
        SystemTime,
    ) -> io::Result<Arc<MemoEntry>>,
) -> io::Result<PathBuf> {
    let deadline = Instant::now() + timeout;
    let ShimSources {
        name,
        dir,
        source_key,
        files,
    } = resolve_shim_sources(shim_path, companion_prefix)?;
    if let Some(entry) = memoized_digest(&source_key, companion_prefix, &files)
        && let Some(path) = cached_path(cache_dir, name, &entry)
    {
        return Ok(path);
    }

    fs::create_dir_all(cache_dir)?;
    let cache_dir = cache_dir.canonicalize()?;
    let flight = {
        let mut flights = STAGE_FLIGHTS.lock();
        flights.retain(|_, flight| flight.strong_count() != 0);
        let entry = flights
            .entry((cache_dir.clone(), source_key.clone(), companion_prefix))
            .or_default();
        entry.upgrade().unwrap_or_else(|| {
            let flight = Arc::new(Mutex::new(None));
            *entry = Arc::downgrade(&flight);
            flight
        })
    };
    let mut recent = flight.try_lock_until(deadline).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for in-process shim staging flight",
        )
    })?;
    if let Some(entry) = recent.as_ref()
        && entry.fingerprints == collect_sources(shim_path, dir, name, companion_prefix)?
        && let Some(path) = cached_path(&cache_dir, name, entry)
    {
        return Ok(path);
    }

    let lock = lock_source_until(&cache_dir, &source_key, deadline)?;
    // The source may have changed while another process held the lock.
    let files = collect_sources(shim_path, dir, name, companion_prefix)?;
    let key = stable_sources(&files, now).then(|| fingerprint_key(&files));
    if let Some(key) = &key
        && let Some(digest) = read_digest(&lock, key)
    {
        let entry = Arc::new(MemoEntry {
            fingerprints: files.clone(),
            digest,
        });
        if let Some(path) = cached_path(&cache_dir, name, &entry) {
            remember_digest(&source_key, companion_prefix, &entry);
            *recent = Some(entry);
            return Ok(path);
        }
    }
    let entry = digest(&source_key, companion_prefix, dir, &files, now)?;
    let target = cache_dir.join(&entry.digest);
    if !cache_hit(&target, &files) {
        publish_generation(&cache_dir, &target, name, dir, &entry)?;
    }
    if let Some(key) = &key {
        let _ = write_digest(&lock, key, &entry.digest);
    }
    *recent = Some(entry);
    Ok(target.canonicalize().unwrap_or(target).join(name))
}

fn cached_path(cache_dir: &Path, name: &OsStr, entry: &MemoEntry) -> Option<PathBuf> {
    let target = cache_dir.join(&entry.digest);
    cache_hit(&target, &entry.fingerprints)
        .then(|| target.canonicalize().unwrap_or(target).join(name))
}

fn publish_generation(
    cache_dir: &Path,
    target: &Path,
    name: &OsStr,
    dir: &Path,
    entry: &MemoEntry,
) -> io::Result<()> {
    let digest = &entry.digest;
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let path = cache_dir.join(format!(
        "{STAGING_PREFIX}{digest}.{}.{seq}",
        std::process::id()
    ));
    fs::create_dir(&path)?;
    let staging = StagingGuard {
        path,
        published: false,
    };
    #[cfg(unix)]
    fs::set_permissions(&staging.path, fs::Permissions::from_mode(EXECUTABLE_MODE))?;

    for source in &entry.fingerprints {
        let path = dir.join(&source.name);
        let destination = staging.path.join(&source.name);
        fs::copy(&path, &destination)?;
        let metadata = fs::metadata(&path)?;
        source.check_metadata(&path, &metadata)?;
        #[cfg(unix)]
        {
            let mode = if source.name == name {
                EXECUTABLE_MODE
            } else {
                FIRMWARE_MODE
            };
            fs::set_permissions(&destination, fs::Permissions::from_mode(mode))?;
        }
    }
    fs::write(
        staging.path.join(STAMP),
        format!("{}\n{BUILD_PROFILE}\n", crate::VERSION),
    )?;
    if staging.publish(target, &entry.fingerprints)? {
        tracing::info!(path = %target.display(), "Published shared shim");
        cleanup_stale(cache_dir, Some(target));
    }
    Ok(())
}

fn published_metadata(path: &Path) -> io::Result<Metadata> {
    fs::metadata(path.join(STAMP)).or_else(|_| fs::metadata(path))
}

fn is_expired(metadata: io::Result<Metadata>, now: SystemTime, ttl: Duration) -> bool {
    metadata
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|time| now.duration_since(time).is_ok_and(|age| age > ttl))
}

fn retire_if_stale(
    path: &Path,
    reap_dir: &Path,
    now: SystemTime,
    ttl: Duration,
) -> io::Result<bool> {
    let _lock = LIFECYCLE_LOCK.write();
    if !is_expired(published_metadata(path), now, ttl) {
        return Ok(false);
    }
    fs::rename(path, reap_dir)?;
    Ok(true)
}

pub(crate) fn cleanup_stale(cache_dir: &Path, active_dir: Option<&Path>) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let active_canonical = active_dir.and_then(|path| path.canonicalize().ok());
    let now = SystemTime::now();
    for entry in entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
    {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(STAGING_PREFIX.as_bytes()) {
            if is_expired(entry.metadata(), now, STAGING_ORPHAN_TTL) {
                let _ = fs::remove_dir_all(&path);
            }
            continue;
        }
        if !digest_name(name) {
            continue;
        }
        if active_dir == Some(path.as_path())
            || active_canonical
                .as_ref()
                .is_some_and(|active| path.canonicalize().is_ok_and(|p| p == *active))
        {
            continue;
        }
        let profile = fs::read_to_string(path.join(STAMP)).unwrap_or_default();
        // A hit may skip a stamp write for up to one refresh interval.
        let ttl = match profile.lines().nth(1) {
            Some("debug") => STALE_TTL_DEBUG,
            _ => STALE_TTL_RELEASE,
        } + STAMP_REFRESH_INTERVAL;
        if !is_expired(published_metadata(&path), now, ttl) {
            continue;
        }

        // Move the digest out of the cache namespace before deleting its contents.
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let reap_dir = cache_dir.join(format!("{STAGING_PREFIX}reap.{}.{seq}", std::process::id()));
        match retire_if_stale(&path, &reap_dir, now, ttl) {
            Ok(true) => {
                let _ = fs::remove_dir_all(&reap_dir);
            }
            Ok(false) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "Failed to retire shared shim directory")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::set_file_mtime;
    use tempfile::{TempDir, tempdir};

    fn fixture() -> (TempDir, PathBuf, PathBuf) {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let shim = source.join("boxlite-shim");
        fs::write(&shim, b"shim").unwrap();
        let cache = root.path().join("shims");
        (root, shim, cache)
    }

    #[test]
    #[cfg(unix)]
    fn stage_shim_copies_shim_and_libkrunfw_with_permissions() {
        let (_root, shim, cache) = fixture();
        let firmware = shim.with_file_name("libkrunfw.so.5");
        fs::write(&firmware, b"firmware").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&firmware, fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(shim.with_file_name("libkrunfw.directory")).unwrap();
        fs::write(shim.with_file_name("libkrun.so"), b"other").unwrap();

        let staged = stage_shim(&shim, &cache).unwrap();
        let dir = staged.parent().unwrap();
        assert_eq!(dir.file_name().unwrap(), "25003b18fa290e6b");
        let library = dir.join(firmware.file_name().unwrap());
        assert_eq!(fs::read(&staged).unwrap(), b"shim");
        assert_eq!(fs::read(&library).unwrap(), b"firmware");
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&staged).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(library).unwrap().mode() & 0o777, 0o644);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
        let stamp = fs::read_to_string(dir.join(STAMP)).unwrap();
        assert_eq!(stamp, format!("{}\n{BUILD_PROFILE}\n", crate::VERSION));
    }

    #[test]
    #[cfg(unix)]
    fn stage_shim_normalizes_writable_source_permissions() {
        let (_root, shim, cache) = fixture();
        let firmware = shim.with_file_name("libkrunfw.so.5");
        fs::write(&firmware, b"firmware").unwrap();
        for path in [&shim, &firmware] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o777)).unwrap();
        }
        let staged = stage_shim(&shim, &cache).unwrap();
        assert_eq!(fs::metadata(&staged).unwrap().mode() & 0o777, 0o755);
        let library = staged.with_file_name(firmware.file_name().unwrap());
        assert_eq!(fs::metadata(library).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    #[cfg(unix)]
    fn stage_shim_reuses_same_inode_without_recopy() {
        let (_root, shim, cache) = fixture();
        let staged = stage_shim(&shim, &cache).unwrap();
        let inode = fs::metadata(&staged).unwrap().ino();
        let stamp = staged.with_file_name(STAMP);
        let old = FileTime::from_unix_time(1, 0);
        set_file_mtime(&stamp, old).unwrap();

        assert_eq!(stage_shim(&shim, &cache).unwrap(), staged);
        assert_eq!(fs::metadata(staged).unwrap().ino(), inode);
        assert!(FileTime::from_last_modification_time(&fs::metadata(stamp).unwrap()) > old);
    }

    #[test]
    fn stage_shim_throttles_stamp_refresh() {
        let (_root, shim, cache) = fixture();
        let staged = stage_shim(&shim, &cache).unwrap();
        let stamp = staged.with_file_name(STAMP);
        let mtime = || FileTime::from_last_modification_time(&fs::metadata(&stamp).unwrap());
        set_file_mtime(
            &stamp,
            FileTime::from_system_time(SystemTime::now() - STAMP_REFRESH_INTERVAL / 2),
        )
        .unwrap();
        let recent = mtime();
        assert_eq!(stage_shim(&shim, &cache).unwrap(), staged);
        assert_eq!(mtime(), recent);
        set_file_mtime(
            &stamp,
            FileTime::from_system_time(SystemTime::now() - 2 * STAMP_REFRESH_INTERVAL),
        )
        .unwrap();
        assert_eq!(stage_shim(&shim, &cache).unwrap(), staged);
        assert!(mtime() > recent);
    }

    #[test]
    #[cfg(unix)]
    fn stage_shim_follows_symlinked_sources() {
        use std::os::unix::fs::symlink;

        let (root, shim, cache) = fixture();
        let real_shim = root.path().join("installed-shim");
        fs::rename(&shim, &real_shim).unwrap();
        symlink(real_shim, &shim).unwrap();
        let firmware = root.path().join("installed-firmware");
        fs::write(&firmware, b"firmware").unwrap();
        symlink(firmware, shim.with_file_name("libkrunfw.dylib")).unwrap();
        symlink("missing", shim.with_file_name("libkrunfw.broken")).unwrap();

        let staged = stage_shim(&shim, &cache).unwrap();
        let library = staged.with_file_name("libkrunfw.dylib");
        for (path, contents) in [(&staged, &b"shim"[..]), (&library, &b"firmware"[..])] {
            assert!(fs::symlink_metadata(path).unwrap().is_file());
            assert_eq!(fs::read(path).unwrap(), contents);
        }
        assert!(!staged.with_file_name("libkrunfw.broken").exists());
    }

    #[test]
    #[cfg(unix)]
    fn stage_shim_rejects_firmware_symlink_loop() {
        let (_root, shim, cache) = fixture();
        let firmware = shim.with_file_name("libkrunfw.loop");
        std::os::unix::fs::symlink("libkrunfw.loop", &firmware).unwrap();
        let expected = io::Error::from_raw_os_error(libc::ELOOP).to_string();

        let err = stage_shim(&shim, &cache).expect_err("firmware metadata error must fail staging");
        assert!(err.to_string().contains(&expected), "{err}");
    }

    #[test]
    fn stage_shim_content_change_creates_new_digest_dir() {
        let (_root, shim, cache) = fixture();
        let firmware = shim.with_file_name("libkrunfw.so.5");
        fs::write(&firmware, b"firmware v1").unwrap();
        let first = stage_shim(&shim, &cache).unwrap();
        let mtime = FileTime::from_last_modification_time(&fs::metadata(&firmware).unwrap());
        fs::write(&firmware, b"firmware v2").unwrap();
        set_file_mtime(&firmware, mtime).unwrap();
        let second = stage_shim(&shim, &cache).unwrap();
        fs::write(&shim, b"shim v2").unwrap();
        let third = stage_shim(&shim, &cache).unwrap();

        assert_ne!(first.parent(), second.parent());
        assert_ne!(second.parent(), third.parent());
        assert_eq!(
            fs::read(first.with_file_name("libkrunfw.so.5")).unwrap(),
            b"firmware v1"
        );
        assert_eq!(
            fs::read(second.with_file_name("libkrunfw.so.5")).unwrap(),
            b"firmware v2"
        );
        assert_eq!(fs::read(third).unwrap(), b"shim v2");
    }

    #[test]
    #[cfg(unix)]
    fn digest_memo_reuses_entry_until_source_changes() {
        let (_root, shim, _cache) = fixture();
        let dir = shim.parent().unwrap();
        let name = shim.file_name().unwrap();
        let key = shim.canonicalize().unwrap();
        let prefix = Some("libkrunfw.");
        let files = collect_sources(&shim, dir, name, prefix).unwrap();
        let now = SystemTime::now() + 2 * RACY_STAT_WINDOW;
        let first = digest_at(&key, prefix, dir, &files, now).unwrap();
        let entry = || MEMO.read().get(&(key.clone(), prefix)).cloned().unwrap();
        assert!(Arc::ptr_eq(&first, &entry()));
        assert!(Arc::ptr_eq(
            &first,
            &digest_at(&key, prefix, dir, &files, now).unwrap()
        ));

        let mtime = files[0].mtime;
        let prev_inode = files[0].inode;
        // Replace atomically via rename so the inode changes deterministically even
        // when coarse ctime ticks would otherwise leave the metadata fingerprint equal.
        let replacement = dir.join("boxlite-shim.new");
        fs::write(&replacement, b"edit").unwrap();
        set_file_mtime(&replacement, mtime).unwrap();
        fs::rename(&replacement, &shim).unwrap();
        let files = collect_sources(&shim, dir, name, prefix).unwrap();
        assert_eq!(files[0].mtime, mtime);
        assert_ne!(files[0].inode, prev_inode);
        let now = SystemTime::now() + 2 * RACY_STAT_WINDOW;
        let updated = digest_at(&key, prefix, dir, &files, now).unwrap();
        assert_ne!(updated.digest, first.digest);
        assert!(Arc::ptr_eq(&updated, &entry()));
    }

    #[test]
    fn digest_memo_skips_sources_inside_racy_window() {
        let (_root, shim, _cache) = fixture();
        let dir = shim.parent().unwrap();
        let name = shim.file_name().unwrap();
        let key = shim.canonicalize().unwrap();
        let prefix = Some("libkrunfw.");
        let now = SystemTime::now();
        set_file_mtime(&shim, FileTime::from_system_time(now)).unwrap();
        let files = collect_sources(&shim, dir, name, prefix).unwrap();
        digest_at(&key, prefix, dir, &files, now + RACY_STAT_WINDOW / 2).unwrap();
        assert!(!MEMO.read().contains_key(&(key, prefix)));
    }

    fn assert_single_generation(cache: &Path) {
        let entries: Vec<_> = fs::read_dir(cache)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "unexpected cache entries: {entries:?}");
        assert!(digest_name(entries[0].as_encoded_bytes()));
    }

    #[test]
    fn stage_shim_concurrent_threads_hash_once_even_for_recent_sources() {
        const CALLERS: usize = 20;
        let (root, shim, _) = fixture();
        let cache = root.path().canonicalize().unwrap().join("custom.cache");
        fs::create_dir(&cache).unwrap();
        let flight_key = (
            cache.clone(),
            shim.canonicalize().unwrap(),
            Some("libkrunfw."),
        );
        let lock = lock_source(&cache, &flight_key.1).unwrap();
        let now = SystemTime::now();
        let hashes = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(|| {
                        let staged =
                            stage_with(&shim, &cache, now, |key, prefix, dir, files, now| {
                                hashes.fetch_add(1, Ordering::Relaxed);
                                digest_at(key, prefix, dir, files, now)
                            })
                            .unwrap();
                        assert_eq!(fs::read(&staged).unwrap(), b"shim");
                        assert!(staged.with_file_name(STAMP).is_file());
                        staged
                    })
                })
                .collect();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            // Hold the flock until every caller has joined the in-process flight.
            let joined = loop {
                if STAGE_FLIGHTS
                    .lock()
                    .get(&flight_key)
                    .is_some_and(|f| f.strong_count() == CALLERS)
                {
                    break true;
                }
                if std::time::Instant::now() > deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(1));
            };
            drop(lock);
            assert!(joined, "callers did not join the same flight");
            let paths: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            assert!(paths.iter().all(|path| path == &paths[0]));
        });
        assert_eq!(hashes.load(Ordering::Relaxed), 1);
        assert!(
            !MEMO
                .read()
                .contains_key(&(flight_key.1, Some("libkrunfw.")))
        );
        assert_single_generation(&cache);
    }

    #[test]
    fn stage_shim_subprocess_worker() {
        let Some(root) = std::env::var_os("BOXLITE_TEST_SHIM_FLIGHT_ROOT").map(PathBuf::from)
        else {
            return;
        };
        let now = SystemTime::now() + 2 * RACY_STAT_WINDOW;
        fs::File::options()
            .create(true)
            .append(true)
            .open(root.join("ready"))
            .unwrap()
            .write_all(b"1")
            .unwrap();
        let staged = stage_with(
            &root.join("source/boxlite-shim"),
            &root.join("shims"),
            now,
            |key, prefix, dir, files, now| {
                let mut counter = fs::File::options()
                    .create(true)
                    .append(true)
                    .open(root.join("hashes"))?;
                counter.write_all(b"1")?;
                digest_at(key, prefix, dir, files, now)
            },
        )
        .unwrap();
        assert_eq!(fs::read(staged).unwrap(), b"shim");
    }

    #[test]
    fn stage_shim_concurrent_processes_hash_stable_source_once() {
        struct ChildGuard(Vec<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                for child in &mut self.0 {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let (root, shim, cache) = fixture();
        let key = shim.canonicalize().unwrap();
        let lock = lock_source(&cache, &key).unwrap();
        let mut children = ChildGuard(
            (0..4)
                .map(|_| {
                    std::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "jailer::shim_cache::tests::stage_shim_subprocess_worker",
                            "--quiet",
                        ])
                        .env("BOXLITE_TEST_SHIM_FLIGHT_ROOT", root.path())
                        .stdout(std::process::Stdio::null())
                        .spawn()
                        .unwrap()
                })
                .collect(),
        );
        let ready_path = root.path().join("ready");
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let all_ready = loop {
            if fs::read(&ready_path).is_ok_and(|bytes| bytes.len() == 4) {
                break true;
            }
            if Instant::now() >= ready_deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(all_ready, "children did not reach staging before unlock");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !root.path().join("hashes").exists(),
            "children bypassed source lock and hashed while lock was held"
        );
        drop(lock);
        while let Some(mut child) = children.0.pop() {
            assert!(child.wait().unwrap().success());
        }
        assert_eq!(fs::read(root.path().join("hashes")).unwrap(), b"1");
        assert_single_generation(&cache);
    }

    #[test]
    fn stage_shim_race_loser_cleans_up_staging_dir() {
        let (_root, shim, cache) = fixture();
        let winner = stage_shim(&shim, &cache).unwrap();
        let staging = cache.join(".staging.loser");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("unused"), b"race loser").unwrap();

        let guard = StagingGuard {
            path: staging.clone(),
            published: false,
        };
        let files = collect_sources(
            &shim,
            shim.parent().unwrap(),
            shim.file_name().unwrap(),
            Some("libkrunfw."),
        )
        .unwrap();
        assert!(!guard.publish(winner.parent().unwrap(), &files).unwrap());
        assert!(!staging.exists());
        assert_eq!(fs::read(winner).unwrap(), b"shim");
    }

    #[test]
    fn cleanup_stale_respects_ttl_and_protects_active_dir() {
        let (root, shim, cache) = fixture();
        let active = stage_shim(&shim, &cache).unwrap();
        let active_dir = active.parent().unwrap();
        let now = SystemTime::now();
        let ago = |duration| FileTime::from_system_time(now - duration);
        let past_debug = STALE_TTL_DEBUG + Duration::from_secs(60);
        let past_release = STALE_TTL_RELEASE + Duration::from_secs(60);
        set_file_mtime(active.with_file_name(STAMP), ago(past_release)).unwrap();
        for (name, profile, age) in [
            ("0000000000000001", Some("debug"), past_debug),
            ("0000000000000002", Some("debug"), Duration::ZERO),
            ("0000000000000003", Some("release"), past_release),
            ("0000000000000004", Some("release"), past_debug),
            ("0000000000000005", None, past_release),
            ("0000000000000006", None, past_debug),
            ("local", None, past_release),
            (
                ".staging.expired",
                None,
                STAGING_ORPHAN_TTL + Duration::from_secs(60),
            ),
            (".staging.fresh", None, Duration::ZERO),
        ] {
            let path = cache.join(name);
            fs::create_dir(&path).unwrap();
            let clock_path = if let Some(profile) = profile {
                let stamp = path.join(STAMP);
                fs::write(&stamp, format!("version\n{profile}\n")).unwrap();
                stamp
            } else {
                path
            };
            set_file_mtime(clock_path, ago(age)).unwrap();
        }

        let cache_alias = root.path().join("source/../shims");
        cleanup_stale(&cache_alias, Some(active_dir));
        assert!(active.is_file());
        for (name, kept) in [
            ("0000000000000001", false),
            ("0000000000000002", true),
            ("0000000000000003", false),
            ("0000000000000004", true),
            ("0000000000000005", false),
            ("0000000000000006", true),
            ("local", true),
            (".staging.expired", false),
            (".staging.fresh", true),
        ] {
            assert_eq!(cache.join(name).exists(), kept, "{name}");
        }
        cleanup_stale(&cache, None);
        assert!(!active_dir.exists());
    }

    #[test]
    fn cleanup_stale_keeps_shim_renewed_after_expiry_check() {
        let (_root, shim, cache) = fixture();
        let staged = stage_shim(&shim, &cache).unwrap();
        let generation = staged.parent().unwrap();
        set_file_mtime(staged.with_file_name(STAMP), FileTime::from_unix_time(1, 0)).unwrap();
        let now = SystemTime::now();
        assert!(is_expired(
            published_metadata(generation),
            now,
            STALE_TTL_RELEASE
        ));

        let hit = stage_shim(&shim, &cache).unwrap();
        assert_eq!(hit, staged);
        let reap_dir = cache.join(".staging.reap");
        assert!(!retire_if_stale(generation, &reap_dir, now, STALE_TTL_RELEASE).unwrap());
        assert_eq!(fs::read(hit).unwrap(), b"shim");
    }

    #[test]
    fn stage_shim_missing_source_returns_storage_error() {
        let (_root, shim, cache) = fixture();
        assert!(matches!(
            stage_shim(&shim.with_file_name("missing"), &cache),
            Err(BoxliteError::Storage(_))
        ));
        assert!(!cache.exists());
    }

    #[test]
    fn stage_shim_directory_source_returns_storage_error() {
        let (_root, shim, cache) = fixture();
        assert!(matches!(
            stage_shim(shim.parent().unwrap(), &cache),
            Err(BoxliteError::Storage(_))
        ));
        assert!(!cache.exists());
    }

    #[test]
    fn stage_shim_incomplete_target_returns_error_without_refreshing_stamp() {
        let (_root, shim, cache) = fixture();
        let staged = stage_shim(&shim, &cache).unwrap();
        fs::remove_file(&staged).unwrap();
        let stamp = staged.with_file_name(STAMP);
        let old = FileTime::from_unix_time(1, 0);
        set_file_mtime(&stamp, old).unwrap();

        let result = stage_shim(&shim, &cache);

        assert!(
            matches!(result, Err(BoxliteError::Storage(_))),
            "{result:?}"
        );
        assert_eq!(
            FileTime::from_last_modification_time(&fs::metadata(stamp).unwrap()),
            old
        );
        assert!(!staged.exists());
        assert_single_generation(&cache);
    }

    #[test]
    fn stage_shim_rejects_missing_or_truncated_firmware_without_refreshing_stamp() {
        for truncated in [true, false] {
            let (_root, shim, cache) = fixture();
            let library = "libkrunfw.so.5";
            fs::write(shim.with_file_name(library), b"firmware").unwrap();
            let staged = stage_shim(&shim, &cache).unwrap();
            let cached_library = staged.with_file_name(library);
            if truncated {
                fs::write(&cached_library, b"short").unwrap();
            } else {
                fs::remove_file(&cached_library).unwrap();
            }
            let stamp = staged.with_file_name(STAMP);
            let old = FileTime::from_unix_time(1, 0);
            set_file_mtime(&stamp, old).unwrap();

            let result = stage_shim(&shim, &cache);

            assert!(
                matches!(result, Err(BoxliteError::Storage(_))),
                "{result:?}"
            );
            assert_eq!(
                FileTime::from_last_modification_time(&fs::metadata(stamp).unwrap()),
                old
            );
            assert!(staged.is_file());
            assert_single_generation(&cache);
        }
    }

    #[test]
    #[cfg(unix)]
    fn plan_bwrap_shim_mounts_remaps_symlinked_runtime_layout() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let target_dir = root.path().join("target/debug");
        let runtime_dir = target_dir.join("runtime");
        let real_out = target_dir.join("real-out");
        let out_link = target_dir.join("build/boxlite-hash/out");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&real_out).unwrap();
        std::fs::create_dir_all(out_link.parent().unwrap()).unwrap();
        symlink(&real_out, &out_link).unwrap();

        let real_shim = target_dir.join("boxlite-shim");
        let real_fw = real_out.join("libkrunfw.so.5.4.0");
        fs::write(&real_shim, b"shim").unwrap();
        fs::write(&real_fw, b"fw").unwrap();

        let runtime_shim = runtime_dir.join("boxlite-shim");
        let fw_hop1 = runtime_dir.join(".libkrunfw-hop");
        let runtime_fw = runtime_dir.join("libkrunfw.so.5");
        symlink("../boxlite-shim", &runtime_shim).unwrap();
        symlink("../build/boxlite-hash/out/libkrunfw.so.5.4.0", &fw_hop1).unwrap();
        symlink(".libkrunfw-hop", &runtime_fw).unwrap();

        let plan = plan_bwrap_shim_mounts(&runtime_shim, Some("libkrunfw."));
        assert_eq!(
            plan.executable,
            Path::new(BWRAP_SANDBOX_SHIM_DIR).join("boxlite-shim")
        );
        assert_eq!(
            plan.ld_library_path.as_deref(),
            Some(format!("{BWRAP_SANDBOX_SHIM_DIR}:{}", runtime_dir.display()).as_str())
        );
        assert_eq!(
            plan.ro_binds,
            vec![
                (
                    real_shim.canonicalize().unwrap(),
                    Path::new(BWRAP_SANDBOX_SHIM_DIR).join("boxlite-shim")
                ),
                (
                    real_fw.canonicalize().unwrap(),
                    Path::new(BWRAP_SANDBOX_SHIM_DIR).join("libkrunfw.so.5")
                ),
            ]
        );

        let native_plan = plan_bwrap_shim_mounts(&runtime_shim, None);
        assert_eq!(native_plan.ld_library_path, None);
        assert_eq!(
            native_plan.ro_binds,
            vec![(
                real_shim.canonicalize().unwrap(),
                Path::new(BWRAP_SANDBOX_SHIM_DIR).join("boxlite-shim")
            )]
        );
    }

    #[test]
    fn plan_bwrap_shim_mounts_keeps_staged_non_symlink_paths_direct() {
        let (_root, shim, cache) = fixture();
        fs::write(shim.with_file_name("libkrunfw.so.5"), b"fw").unwrap();
        let staged = stage_shim(&shim, &cache).unwrap();

        let plan = plan_bwrap_shim_mounts(&staged, Some("libkrunfw."));
        assert!(plan.ro_binds.is_empty());
        assert_eq!(plan.executable, staged);
        assert_eq!(
            plan.ld_library_path.as_deref(),
            Some(staged.parent().unwrap().to_string_lossy().as_ref())
        );

        let native_plan = plan_bwrap_shim_mounts(&staged, None);
        assert!(native_plan.ro_binds.is_empty());
        assert_eq!(native_plan.executable, staged);
        assert_eq!(native_plan.ld_library_path, None);
    }

    #[test]
    fn stage_shim_isolates_mixed_companion_policies_for_same_binary() {
        let (_root, shim, cache) = fixture();
        fs::write(shim.with_file_name("libkrunfw.so.5"), b"fw").unwrap();

        let krun_staged = stage_shim_with_prefix(&shim, &cache, Some("libkrunfw.")).unwrap();
        let native_staged = stage_shim_with_prefix(&shim, &cache, None).unwrap();

        assert_ne!(krun_staged.parent(), native_staged.parent());
        assert!(krun_staged.with_file_name("libkrunfw.so.5").exists());
        assert!(!native_staged.with_file_name("libkrunfw.so.5").exists());
        assert_eq!(
            stage_shim_with_prefix(&shim, &cache, Some("libkrunfw.")).unwrap(),
            krun_staged
        );
        assert_eq!(
            stage_shim_with_prefix(&shim, &cache, None).unwrap(),
            native_staged
        );
    }

    #[test]
    fn stage_shim_times_out_when_source_lock_is_held() {
        let (_root, shim, cache) = fixture();
        fs::create_dir(&cache).unwrap();
        let cache = cache.canonicalize().unwrap();
        let key = shim.canonicalize().unwrap();
        let _lock = lock_source(&cache, &key).unwrap();

        let err = stage_with_timeout(
            &shim,
            &cache,
            Some("libkrunfw."),
            SystemTime::now(),
            Duration::from_millis(50),
            digest_at,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("shim source lock"),
            "unexpected timeout error: {err}"
        );
    }

    #[test]
    fn stage_shim_times_out_when_in_process_flight_is_held() {
        let (_root, shim, cache) = fixture();
        fs::create_dir(&cache).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let shim_ref = &shim;
        let cache_ref = &cache;

        std::thread::scope(|scope| {
            let holder = scope.spawn(move || {
                stage_with_timeout(
                    shim_ref,
                    cache_ref,
                    Some("libkrunfw."),
                    SystemTime::now(),
                    Duration::from_secs(5),
                    |key, prefix, dir, files, now| {
                        entered_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                        digest_at(key, prefix, dir, files, now)
                    },
                )
            });

            entered_rx.recv().unwrap();
            let result = stage_with_timeout(
                &shim,
                &cache,
                Some("libkrunfw."),
                SystemTime::now(),
                Duration::from_millis(50),
                digest_at,
            );
            drop(release_tx);

            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(
                err.to_string().contains("in-process shim staging"),
                "unexpected timeout error: {err}"
            );
            assert!(holder.join().unwrap().is_ok());
        });
    }

    fn stage_stable(shim: &Path, cache: &Path) -> PathBuf {
        let now = SystemTime::now() + 2 * RACY_STAT_WINDOW;
        stage_with(shim, cache, now, digest_at).unwrap()
    }

    fn test_flight_key(
        shim: &Path,
        cache: &Path,
        companion_prefix: Option<&'static str>,
    ) -> AsyncFlightKey {
        let s = resolve_shim_sources(shim, companion_prefix).unwrap();
        AsyncFlightKey {
            cache_dir: canonicalize_with_missing_tail(cache),
            source_key: s.source_key,
            companion_prefix,
            fingerprints: s.files,
        }
    }

    async fn wait_flight_count(key: &AsyncFlightKey, expected: usize) {
        let count = || {
            let map = ASYNC_STAGE_FLIGHTS.lock();
            map.get(key).map_or(0, Weak::strong_count)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if count() == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("timed out waiting for {expected} flight subscribers");
    }

    #[test]
    fn try_stage_shim_cached_hot_hit_invalidation_and_write_lock() {
        let (_root, shim, cache) = fixture();
        let lock = RwLock::new(());
        let hot = || try_stage_shim_cached_with_lock(&shim, &cache, &lock);
        assert_eq!(hot(), None);
        let staged = stage_stable(&shim, &cache);
        assert_eq!(hot(), Some(staged.clone()));
        let guard = lock.write();
        assert_eq!(hot(), None);
        drop(guard);
        assert_eq!(hot(), Some(staged.clone()));
        fs::remove_file(staged.with_file_name(STAMP)).unwrap();
        assert_eq!(hot(), None);
        fs::remove_dir_all(staged.parent().unwrap()).unwrap();
        let staged = stage_stable(&shim, &cache);
        assert_eq!(hot(), Some(staged));
        fs::write(shim.with_file_name("libkrunfw.so.5"), b"firmware").unwrap();
        assert_eq!(hot(), None);
        let staged = stage_stable(&shim, &cache);
        let old = SystemTime::now() - STAMP_REFRESH_INTERVAL - Duration::from_secs(5);
        let ft = FileTime::from_system_time(old);
        set_file_mtime(staged.with_file_name(STAMP), ft).unwrap();
        assert_eq!(hot(), None);
        assert_eq!(stage_stable(&shim, &cache), staged);
        assert_eq!(hot(), Some(staged.clone()));
        fs::write(staged.with_file_name("libkrunfw.so.5"), b"x").unwrap();
        assert_eq!(hot(), None);
    }

    async fn run_async_wave(
        n: usize,
        shim: &Path,
        cache: &Path,
        fail: bool,
    ) -> (Vec<BoxliteResult<PathBuf>>, u64, Arc<RwLock<()>>) {
        let (lock, calls) = (Arc::new(RwLock::new(())), Arc::new(AtomicU64::new(0)));
        let key = test_flight_key(shim, cache, Some("libkrunfw."));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let (go_tx, go_rx) = tokio::sync::watch::channel(false);
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let (s, c) = (shim.to_path_buf(), cache.to_path_buf());
                let (l, cnt, tx, mut go) = (lock.clone(), calls.clone(), tx.clone(), go_rx.clone());
                tokio::spawn(async move {
                    stage_shim_async_with(&s, &c, Some("libkrunfw."), &l, |s, c| {
                        let (s, c) = (s.to_path_buf(), c.to_path_buf());
                        async move {
                            cnt.fetch_add(1, Ordering::SeqCst);
                            let _ = tx.send(()).await;
                            let _ = go.wait_for(|&v| v).await;
                            if fail {
                                Err(BoxliteError::Storage("cold fail".into()))
                            } else {
                                Ok(stage_stable(&s, &c))
                            }
                        }
                    })
                    .await
                })
            })
            .collect();
        rx.recv().await.unwrap();
        wait_flight_count(&key, n).await;
        let _ = go_tx.send(true);
        let mut out = Vec::with_capacity(n);
        for h in handles {
            out.push(h.await.unwrap());
        }
        (out, calls.load(Ordering::SeqCst), lock)
    }

    #[tokio::test]
    async fn stage_shim_async_coalesces_cold_wave_and_skips_cold_when_hot() {
        let (_root, shim, cache) = fixture();
        let (res, calls, lock) = run_async_wave(16, &shim, &cache, false).await;
        let paths: Vec<_> = res.into_iter().map(Result::unwrap).collect();
        assert_eq!(calls, 1);
        assert!(paths.iter().all(|p| p == &paths[0]));
        assert_eq!(fs::read(&paths[0]).unwrap(), b"shim");
        let hot = stage_shim_async_with(&shim, &cache, Some("libkrunfw."), &lock, |_, _| async {
            unreachable!("hot hit must not invoke cold path")
        })
        .await
        .unwrap();
        assert_eq!(hot, paths[0]);
    }

    #[test]
    fn async_flight_key_separates_companion_policies() {
        let (_root, shim, cache) = fixture();
        let krun = test_flight_key(&shim, &cache, Some("libkrunfw."));
        let native = test_flight_key(&shim, &cache, None);

        assert!(krun != native);
    }

    #[tokio::test]
    async fn stage_shim_async_shares_error_and_retries_fresh_on_next_wave() {
        let (_root, shim, cache) = fixture();
        let (res, calls, lock) = run_async_wave(8, &shim, &cache, true).await;
        for r in res {
            assert!(matches!(r.unwrap_err(), BoxliteError::Storage(m) if m == "cold fail"));
        }
        assert_eq!(calls, 1);
        let eng = AsyncStageError::from_err(BoxliteError::Engine("join".into())).into_err();
        assert!(matches!(eng, BoxliteError::Engine(m) if m == "join"));
        let retried = AtomicU64::new(0);
        let ok = stage_shim_async_with(&shim, &cache, Some("libkrunfw."), &lock, |s, c| {
            let (s, c) = (s.to_path_buf(), c.to_path_buf());
            retried.fetch_add(1, Ordering::SeqCst);
            async move { stage_shim(&s, &c) }
        })
        .await
        .unwrap();
        assert_eq!(retried.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&ok).unwrap(), b"shim");
    }

    #[tokio::test]
    async fn stage_shim_async_leader_abort_hands_off_and_reclaims() {
        let (_root, shim, cache) = fixture();
        let key = test_flight_key(&shim, &cache, Some("libkrunfw."));
        let (lock, calls) = (Arc::new(RwLock::new(())), Arc::new(AtomicU64::new(0)));
        let spawn_pending = |tx: tokio::sync::mpsc::Sender<()>| {
            let (s, c, l, n) = (shim.clone(), cache.clone(), lock.clone(), calls.clone());
            tokio::spawn(async move {
                stage_shim_async_with(&s, &c, Some("libkrunfw."), &l, |_, _| async move {
                    n.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.send(()).await;
                    std::future::pending::<BoxliteResult<PathBuf>>().await
                })
                .await
            })
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let solo = spawn_pending(tx);
        rx.recv().await.unwrap();
        solo.abort();
        assert!(solo.await.unwrap_err().is_cancelled());
        wait_flight_count(&key, 0).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let leader = spawn_pending(tx);
        rx.recv().await.unwrap();
        let (s, c, l, n) = (shim.clone(), cache.clone(), lock.clone(), calls.clone());
        let waiter = tokio::spawn(async move {
            stage_shim_async_with(&s, &c, Some("libkrunfw."), &l, |s, c| {
                let (s, c) = (s.to_path_buf(), c.to_path_buf());
                n.fetch_add(1, Ordering::SeqCst);
                async move { stage_shim(&s, &c) }
            })
            .await
        });
        wait_flight_count(&key, 2).await;
        tokio::task::yield_now().await;
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        assert_eq!(fs::read(waiter.await.unwrap().unwrap()).unwrap(), b"shim");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn stage_shim_async_separates_flight_on_firmware_change_and_symlink_cache() {
        let (root, shim, _) = fixture();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path(), &link).unwrap();
        let cache = link.join("shims");
        let before = canonicalize_with_missing_tail(&cache);
        let (lock, (tx, mut rx)) = (Arc::new(RwLock::new(())), tokio::sync::mpsc::channel(1));
        let (go_tx, mut go_rx) = tokio::sync::watch::channel(false);
        let (s, c, l) = (shim.clone(), cache.clone(), lock.clone());
        let leader = tokio::spawn(async move {
            stage_shim_async_with(&s, &c, Some("libkrunfw."), &l, |s, c| {
                let (s, c) = (s.to_path_buf(), c.to_path_buf());
                async move {
                    let old = stage_stable(&s, &c);
                    let _ = tx.send(()).await;
                    let _ = go_rx.wait_for(|&go| go).await;
                    Ok(old)
                }
            })
            .await
        });
        rx.recv().await.unwrap();
        fs::write(shim.with_file_name("libkrunfw.so.5"), b"fw").unwrap();
        let new_path = stage_shim_async(&shim, &cache).await.unwrap();
        assert_eq!(new_path, stage_shim_async(&shim, &cache).await.unwrap());
        assert_eq!(before, cache.canonicalize().unwrap());
        let fw = new_path.with_file_name("libkrunfw.so.5");
        assert_eq!(fs::read(&fw).unwrap(), b"fw");
        let _ = go_tx.send(true);
        let old_path = leader.await.unwrap().unwrap();
        assert_ne!(old_path, new_path);
        assert!(!old_path.with_file_name("libkrunfw.so.5").exists());
    }
}
