//! Image disk manager.
//!
//! Builds and caches pure ext4 disk images from OCI images.
//! These disks contain only image content (no guest binary).

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};

use parking_lot::{Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::disk::{Disk, DiskFormat, create_ext4_from_dir};
use crate::rootfs::RootfsBuilder;

use super::ImageObject;

/// Builds and caches ext4 disk images from OCI images.
///
/// Image disks are pure: only OCI image content, no guest binary injected.
/// Cache key is the image digest (SHA256 of layer digests) plus the
/// manager's `reserve_bytes` — see the field doc — so a disk cached by an
/// older build (before headroom existed, or under a smaller budget) is never
/// mistaken for one sized under the current budget.
///
/// Follows the staged install pattern: build in temp → atomic rename to cache.
/// No half-written files ever appear in the cache directory.
///
/// # Concurrency
///
/// `RuntimeLock` ensures single-process access per BOXLITE_HOME. Within the
/// process, cold callers serialize by final disk path (digest and reserve).
/// Cache hits and builds for unrelated keys do not wait for a build.
///
/// Cache location: `~/.boxlite/images/disk-images/`
#[derive(Clone)]
pub struct ImageDiskManager {
    cache_dir: PathBuf,
    temp_dir: PathBuf,
    /// Extra headroom baked into every image disk this manager builds, and
    /// folded into its cache key (`disk_path`).
    ///
    /// `GuestRootfsManager` injects the `boxlite-guest` binary into a *copy*
    /// of whatever this manager cached — so the headroom that copy needs
    /// must be decided once, here, rather than per `get_or_create` call:
    /// `container_rootfs.rs`'s `prepare_disk_rootfs` uses the same cached
    /// disk directly with no injection, and if headroom were instead a
    /// per-call choice, whichever caller happened to build a given digest
    /// first would decide the size for every later caller of that digest too.
    ///
    /// In production this is a fixed constant
    /// (`IMAGE_DISK_GUEST_BINARY_HEADROOM_BYTES` in `runtime/rt_impl.rs`),
    /// not derived from the guest binary's live size — so, unlike a value
    /// that changed on every guest-binary rebuild, folding it into the cache
    /// key doesn't orphan a cache entry on every rebuild; it only creates a
    /// new one on the rare, deliberate occasions the constant itself changes
    /// (this manager has no GC, so that distinction is load-bearing — see
    /// the constant's own doc comment). It still MUST be in the cache key:
    /// an older build with no headroom budgeted at all (or a smaller one)
    /// would otherwise be reused as-is, silently reproducing the exact
    /// ENOSPC-on-injection failure this field exists to prevent.
    reserve_bytes: u64,
    disk_info: Arc<RwLock<HashMap<String, Arc<ImageDiskInfo>>>>,
}

struct ImageDiskInfo {
    path: PathBuf,
    canonical_path: PathBuf,
    metadata: fs::Metadata,
}

impl ImageDiskInfo {
    fn still_matches(&self) -> bool {
        fs::metadata(&self.path).is_ok_and(|current| {
            current.is_file()
                && current.dev() == self.metadata.dev()
                && current.ino() == self.metadata.ino()
                && current.ctime() == self.metadata.ctime()
                && current.ctime_nsec() == self.metadata.ctime_nsec()
                && current.mtime() == self.metadata.mtime()
                && current.mtime_nsec() == self.metadata.mtime_nsec()
                && current.len() == self.metadata.len()
        })
    }
}

type BuildFlights = HashMap<PathBuf, Weak<AsyncMutex<()>>>;
static BUILD_FLIGHTS: LazyLock<Mutex<BuildFlights>> = LazyLock::new(Mutex::default);

impl ImageDiskManager {
    pub fn new(cache_dir: PathBuf, temp_dir: PathBuf, reserve_bytes: u64) -> Self {
        Self {
            cache_dir,
            temp_dir,
            reserve_bytes,
            disk_info: Arc::default(),
        }
    }

    /// Get or create an ext4 disk image for the given OCI image.
    ///
    /// Returns a persistent `Disk` (won't be cleaned up on drop).
    /// If a cached disk exists for this image digest, returns it immediately.
    /// Otherwise: extracts layers → creates ext4 → atomically installs to cache.
    pub async fn get_or_create(&self, image: &ImageObject) -> BoxliteResult<Disk> {
        let info = self.ensure_disk(image).await?;
        Ok(Disk::new(info.path.clone(), DiskFormat::Ext4, true))
    }

    /// Get the canonical backing path and size, building the disk if needed.
    pub(crate) async fn get_or_create_info(
        &self,
        image: &ImageObject,
    ) -> BoxliteResult<(PathBuf, u64)> {
        let info = self.ensure_disk(image).await?;
        Ok((info.canonical_path.clone(), info.metadata.len()))
    }

    async fn ensure_disk(&self, image: &ImageObject) -> BoxliteResult<Arc<ImageDiskInfo>> {
        let digest = image.compute_image_digest();
        self.get_or_build(&digest, |manager, digest| {
            let image = image.clone();
            async move {
                tracing::info!("Building image disk for {} (first time)", digest);
                manager.build_and_install(&image, &digest).await
            }
        })
        .await
    }

    async fn get_or_build<F, Fut>(
        &self,
        digest: &str,
        build: F,
    ) -> BoxliteResult<Arc<ImageDiskInfo>>
    where
        F: FnOnce(Self, String) -> Fut,
        Fut: Future<Output = BoxliteResult<Arc<ImageDiskInfo>>> + Send + 'static,
    {
        if let Some(disk) = self.find(digest)? {
            return Ok(disk);
        }

        let flight = {
            let mut flights = BUILD_FLIGHTS.lock();
            flights.retain(|_, flight| flight.strong_count() != 0);
            let entry = flights.entry(self.disk_path(digest)).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let flight = Arc::new(AsyncMutex::new(()));
                *entry = Arc::downgrade(&flight);
                flight
            })
        };
        let guard = flight.lock_owned().await;
        // A preceding caller may have installed the disk while we waited.
        if let Some(disk) = self.find(digest)? {
            return Ok(disk);
        }

        let build = build(self.clone(), digest.to_owned());
        // Keep both the build (including its staging directory) and the lock
        // alive if the requesting task is cancelled during mkfs.
        tokio::spawn(async move {
            let _guard = guard;
            build.await
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("Image disk build task failed: {e}")))?
    }

    /// Look up a cached disk by image digest. One stat on the cache slot
    /// verifies the file has not been removed, replaced, or resized.
    fn find(&self, digest: &str) -> BoxliteResult<Option<Arc<ImageDiskInfo>>> {
        let cached = self.disk_info.read().get(digest).cloned();
        if let Some(ref info) = cached
            && info.still_matches()
        {
            return Ok(Some(Arc::clone(info)));
        }

        let path = cached.map_or_else(|| self.disk_path(digest), |info| info.path.clone());
        match Self::stat_and_canonicalize(&path) {
            Ok((metadata, canonical_path)) => Ok(Some(self.cache_entry(
                digest,
                path,
                metadata,
                canonical_path,
            ))),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.disk_info.write().remove(digest);
                Ok(None)
            }
            Err(e) => Err(BoxliteError::Storage(format!(
                "Failed to inspect image disk {}: {e}",
                path.display()
            ))),
        }
    }

    fn stat_and_canonicalize(path: &Path) -> std::io::Result<(fs::Metadata, PathBuf)> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(std::io::Error::other(format!(
                "Image disk is not a file: {}",
                path.display()
            )));
        }
        let canonical_path = path.canonicalize()?;
        Ok((metadata, canonical_path))
    }

    fn cache_entry(
        &self,
        digest: &str,
        path: PathBuf,
        metadata: fs::Metadata,
        canonical_path: PathBuf,
    ) -> Arc<ImageDiskInfo> {
        let info = Arc::new(ImageDiskInfo {
            path,
            canonical_path,
            metadata,
        });
        self.disk_info
            .write()
            .insert(digest.to_owned(), Arc::clone(&info));
        info
    }

    /// Build ext4 from image layers and atomically install to cache.
    async fn build_and_install(
        &self,
        image: &ImageObject,
        digest: &str,
    ) -> BoxliteResult<Arc<ImageDiskInfo>> {
        // All work happens in a temp directory (staged)
        let temp = tempfile::tempdir_in(&self.temp_dir).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to create temp directory in {}: {}",
                self.temp_dir.display(),
                e
            ))
        })?;

        // Extract image layers to merged directory
        let merged_path = temp.path().join("merged");
        let prepared = RootfsBuilder::new().prepare(merged_path, image).await?;

        // Create ext4 from merged directory (blocking I/O)
        let temp_disk_path = temp.path().join("image.ext4");
        let prepared_path = prepared.path.clone();
        let disk_clone = temp_disk_path.clone();
        let reserve_bytes = self.reserve_bytes;
        let temp_disk = tokio::task::spawn_blocking(move || {
            create_ext4_from_dir(&prepared_path, &disk_clone, reserve_bytes)
        })
        .await
        .map_err(|e| BoxliteError::Internal(format!("Disk creation task failed: {}", e)))??;

        // Atomically install staged disk to cache
        self.install(digest, temp_disk)
    }

    /// Atomically install a staged disk to the cache directory.
    ///
    /// Takes ownership of the temp `Disk`, renames it to the final cache path,
    /// and returns the installed disk's metadata.
    fn install(&self, digest: &str, staged_disk: Disk) -> BoxliteResult<Arc<ImageDiskInfo>> {
        // Defensive: target may already exist from a previous run.
        // A miss also invalidates any stale metadata before installing.
        if let Some(info) = self.find(digest)? {
            tracing::debug!("Image disk already exists: {}", info.path.display());
            return Ok(info);
        }
        let target = self.disk_path(digest);

        fs::create_dir_all(&self.cache_dir).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to create disk image directory {}: {}",
                self.cache_dir.display(),
                e
            ))
        })?;

        let source = staged_disk.path().to_path_buf();

        // Atomic rename (same filesystem guaranteed by startup validation)
        fs::rename(&source, &target).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to install disk image from {} to {}: {}",
                source.display(),
                target.display(),
                e
            ))
        })?;

        // Prevent staged_disk from cleaning up the now-moved file
        let _ = staged_disk.leak();

        tracing::info!("Installed image disk to cache: {}", target.display());
        let (metadata, canonical_path) = Self::stat_and_canonicalize(&target).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to inspect installed image disk {}: {e}",
                target.display()
            ))
        })?;
        Ok(self.cache_entry(digest, target, metadata, canonical_path))
    }

    /// Older disks predate the guest headroom suffix. Accept that exact name
    /// only when inspecting an existing backing, never for new image builds.
    pub(crate) fn matches_image_disk(
        &self,
        image: &ImageObject,
        path: &Path,
    ) -> BoxliteResult<bool> {
        let digest = image.compute_image_digest();
        let original = format!("{}.ext4", digest.replace(':', "-"));
        let cache = self.cache_dir.canonicalize()?;
        Ok(path.parent() == Some(cache.as_path())
            && (path.file_name() == self.disk_path(&digest).file_name()
                || path == cache.join(original)))
    }

    /// Compute the cache path for a given image digest.
    ///
    /// Includes `reserve_bytes` — see the field doc for why that's safe.
    fn disk_path(&self, digest: &str) -> PathBuf {
        let filename = digest.replace(':', "-");
        self.cache_dir
            .join(format!("{}-r{}.ext4", filename, self.reserve_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_test_disk(
        manager: &ImageDiskManager,
        digest: &str,
    ) -> BoxliteResult<Arc<ImageDiskInfo>> {
        let temp = tempfile::tempdir_in(&manager.temp_dir).unwrap();
        let path = temp.path().join("test.ext4");
        fs::write(&path, b"complete").unwrap();
        manager.install(digest, Disk::new(path, DiskFormat::Ext4, false))
    }

    #[tokio::test]
    async fn concurrent_cold_callers_build_once_across_managers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const CALLERS: usize = 20;
        let tmp = tempfile::tempdir().unwrap();
        let manager = ImageDiskManager::new(tmp.path().join("cache"), tmp.path().to_owned(), 128);
        let barrier = Arc::new(tokio::sync::Barrier::new(CALLERS));
        let builds = Arc::new(AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..CALLERS {
            let (manager, barrier, builds) = (manager.clone(), barrier.clone(), builds.clone());
            tasks.spawn(async move {
                barrier.wait().await;
                manager
                    .get_or_build("sha256:cold", |manager, digest| async move {
                        builds.fetch_add(1, Ordering::Relaxed);
                        tokio::task::yield_now().await;
                        install_test_disk(&manager, &digest)
                    })
                    .await
                    .unwrap()
            });
        }
        while let Some(disk) = tasks.join_next().await {
            assert_eq!(disk.unwrap().path, manager.disk_path("sha256:cold"));
        }
        assert_eq!(builds.load(Ordering::Relaxed), 1);
        let disk = manager
            .get_or_build("sha256:cold", |_, _| async {
                panic!("cache hit must not build")
            })
            .await
            .unwrap();
        assert_eq!(fs::read(&disk.path).unwrap(), b"complete");
    }

    #[tokio::test]
    async fn cancelled_request_keeps_flight_running_without_blocking_unrelated_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = ImageDiskManager::new(tmp.path().join("cache"), tmp.path().to_owned(), 128);
        let (started, building) = tokio::sync::oneshot::channel();
        let (finish, wait) = tokio::sync::oneshot::channel();
        let other = manager.clone();
        let leader = tokio::spawn(async move {
            other
                .get_or_build("sha256:paused", |manager, digest| async move {
                    started.send(()).unwrap();
                    wait.await.unwrap();
                    install_test_disk(&manager, &digest)
                })
                .await
        });
        building.await.unwrap();
        leader.abort();
        assert!(leader.await.err().unwrap().is_cancelled());
        let waiter = manager.get_or_build("sha256:paused", |_, _| async {
            panic!("flight must survive cancellation")
        });
        tokio::pin!(waiter);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                waiter.as_mut().poll(cx).is_pending()
            ))
            .await
        );

        let timeout = std::time::Duration::from_secs(5);
        let different_reserve =
            ImageDiskManager::new(manager.cache_dir.clone(), manager.temp_dir.clone(), 256);
        let disk = tokio::time::timeout(
            timeout,
            different_reserve.get_or_build("sha256:paused", |manager, digest| async move {
                install_test_disk(&manager, &digest)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(disk.path, manager.disk_path("sha256:paused"));
        let disk = tokio::time::timeout(
            timeout,
            manager.get_or_build("sha256:other", |manager, digest| async move {
                install_test_disk(&manager, &digest)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(disk.path, manager.disk_path("sha256:other"));

        finish.send(()).unwrap();
        assert_eq!(
            tokio::time::timeout(timeout, waiter)
                .await
                .unwrap()
                .unwrap()
                .path,
            manager.disk_path("sha256:paused")
        );
    }

    #[tokio::test]
    async fn failed_build_can_be_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = ImageDiskManager::new(tmp.path().join("cache"), tmp.path().to_owned(), 0);
        let digest = "sha256:retry";
        let err = manager
            .get_or_build(digest, |_, _| async {
                Err(BoxliteError::Storage("build failed".into()))
            })
            .await
            .err()
            .unwrap();
        assert!(matches!(err, BoxliteError::Storage(_)));
        assert!(manager.find(digest).unwrap().is_none());
        let disk = manager
            .get_or_build(digest, |manager, digest| async move {
                install_test_disk(&manager, &digest)
            })
            .await
            .unwrap();
        assert_eq!(fs::read(&disk.path).unwrap(), b"complete");
    }

    #[test]
    fn test_disk_path_replaces_colon() {
        let mgr = ImageDiskManager::new(
            PathBuf::from("/cache/disk-images"),
            PathBuf::from("/tmp"),
            0,
        );
        let path = mgr.disk_path("sha256:abc123def456");
        assert_eq!(
            path,
            PathBuf::from("/cache/disk-images/sha256-abc123def456-r0.ext4")
        );
    }

    #[test]
    fn test_disk_path_no_colon() {
        let mgr = ImageDiskManager::new(PathBuf::from("/cache"), PathBuf::from("/tmp"), 0);
        let path = mgr.disk_path("plaindigest");
        assert_eq!(path, PathBuf::from("/cache/plaindigest-r0.ext4"));
    }

    /// Two different `reserve_bytes` values must produce two different cache
    /// paths for the *same* digest — the property
    /// `find_does_not_reuse_a_disk_cached_with_different_reserve_bytes` below
    /// relies on.
    #[test]
    fn test_disk_path_varies_with_reserve_bytes() {
        let dir = PathBuf::from("/cache");
        let small = ImageDiskManager::new(dir.clone(), PathBuf::from("/tmp"), 0);
        let large = ImageDiskManager::new(dir, PathBuf::from("/tmp"), 100 * 1024 * 1024);

        assert_ne!(
            small.disk_path("sha256:abc123"),
            large.disk_path("sha256:abc123"),
            "the same digest under a different reserve_bytes must not collide \
             on the same cache path"
        );
    }

    #[test]
    fn test_find_returns_none_when_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);

        assert!(mgr.find("sha256:nonexistent").unwrap().is_none());
    }

    #[test]
    fn test_find_returns_disk_when_cached() {
        let dir = tempfile::TempDir::new().unwrap();
        let mgr = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);

        // Create a fake cached disk
        let cached = mgr.disk_path("sha256:abc123");
        std::fs::write(&cached, "fake disk").unwrap();

        let disk = mgr.find("sha256:abc123").unwrap().unwrap();
        assert_eq!(disk.path, cached);
        assert_eq!(disk.canonical_path, cached.canonicalize().unwrap());
        assert_eq!(disk.metadata.len(), 9);
        let warm = mgr.clone().find("sha256:abc123").unwrap().unwrap();
        assert!(Arc::ptr_eq(&disk, &warm));
    }

    #[test]
    fn test_install_creates_dir_and_moves_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache_dir = dir.path().join("disk-images");
        let mgr = ImageDiskManager::new(cache_dir.clone(), dir.path().to_path_buf(), 0);

        // Create staged file
        let staged_path = dir.path().join("staged.ext4");
        std::fs::write(&staged_path, "staged content").unwrap();
        let staged_disk = Disk::new(staged_path, DiskFormat::Ext4, false);

        let result = mgr.install("sha256:test", staged_disk).unwrap();
        let expected = mgr.disk_path("sha256:test");

        assert!(expected.exists());
        assert_eq!(result.path, expected);
    }

    /// A disk cached under a smaller `reserve_bytes` must not be handed to a
    /// caller that now needs more headroom.
    ///
    /// Live-reproduced during development: a real `~/Library/Application
    /// Support/boxlite/images/disk-images/{digest}.ext4` built before this
    /// budget existed (digest-only filename, no reserve) was reused as-is
    /// once `reserve_bytes` shipped, and `GuestRootfsManager::
    /// build_and_install` hit the identical "Could not allocate block in
    /// ext2 filesystem" failure `reserve_bytes` exists to prevent — a cache
    /// hit had bypassed the fix entirely. `GuestRootfsManager` already
    /// solves the identical problem one layer up (`version_key` folds the
    /// guest binary's id into its cache key so a rebuilt guest can't reuse a
    /// stale rootfs); this pins the same fix at the `ImageDiskManager` layer.
    #[test]
    fn find_does_not_reuse_a_disk_cached_with_different_reserve_bytes() {
        let dir = tempfile::TempDir::new().unwrap();
        let small = ImageDiskManager::new(dir.path().to_path_buf(), dir.path().to_path_buf(), 0);
        let large = ImageDiskManager::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            100 * 1024 * 1024,
        );

        // Simulate a disk an earlier build cached with less (or no) headroom.
        let cached = small.disk_path("sha256:abc123");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, "small-reserve disk").unwrap();

        assert!(
            large.find("sha256:abc123").unwrap().is_none(),
            "a disk cached under a smaller reserve_bytes must not be returned \
             to a caller that now needs more headroom"
        );
    }

    #[test]
    fn test_install_race_safe() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache_dir = dir.path().join("disk-images");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let mgr = ImageDiskManager::new(cache_dir.clone(), dir.path().to_path_buf(), 0);

        // Pre-create target (another process won the race)
        let target = mgr.disk_path("sha256:raced");
        std::fs::write(&target, "first").unwrap();

        // Try to install over it
        let staged_path = dir.path().join("staged.ext4");
        std::fs::write(&staged_path, "second").unwrap();
        let staged_disk = Disk::new(staged_path, DiskFormat::Ext4, false);

        let result = mgr.install("sha256:raced", staged_disk).unwrap();
        assert_eq!(result.path, target);
        assert_eq!(std::fs::read_to_string(&result.path).unwrap(), "first");
    }
}

#[cfg(test)]
#[path = "tests/image_disk_cache.rs"]
mod cache_tests;
