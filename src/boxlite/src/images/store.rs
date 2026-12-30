//! Thread-safe OCI image store.
//!
//! This module provides `ImageStore`, a thread-safe facade over image storage
//! that handles locking internally. Users don't need to manage locks.
//!
//! Architecture:
//! - `ImageStoreInner`: Mutable state (index, storage) - no locking awareness
//! - `ImageStore`: Thread-safe wrapper with `RwLock<ImageStoreInner>`
//!
//! Public API (Option C - minimal, noun-ish):
//! - `pull()` - Pull image from registry (or return cached)
//! - `config()` - Load config JSON
//! - `layer_tarball()` - Get layer tarball path
//! - `layer_extracted()` - Get extracted layer path (extracts if needed)

use crate::db::{CachedImage, Database, ImageIndexStore};
use crate::images::image_registry_proxy;
use crate::images::manager::{ImageManifest, LayerInfo};
use crate::images::storage::ImageStorage;
use crate::images::system_trust;
use crate::runtime::options::{
    ImageRegistry, ImageRegistryAuth, ImageRegistryProxy, RegistryTransport,
};
use boxlite_shared::{BoxliteError, BoxliteResult};
use oci_client::Reference;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::manifest::{
    ImageIndexEntry, OciDescriptor, OciImageIndex, OciImageManifest as ClientOciImageManifest,
};
use oci_client::secrets::RegistryAuth as OciRegistryAuth;
use oci_spec::image::{ImageConfiguration, MediaType};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use tokio::sync::{OnceCell, RwLock, watch};
use tracing::Instrument;

// ============================================================================
// INNER STATE (no locking awareness)
// ============================================================================

/// Mutable state for image operations.
///
/// This struct contains all mutable state but has NO locking - it's wrapped
/// by `ImageStore` which provides thread-safe access.
struct ImageStoreInner {
    index: ImageIndexStore,
    /// Storage is Arc-wrapped so it can be shared with BlobSource
    storage: Arc<ImageStorage>,
    /// Positive entries only, backed by immutable, content-addressed blobs.
    /// Kept under the same lock as index mutations to make invalidation atomic.
    /// Direct edits to the files or index outside this store are not tracked.
    verified: VerifiedManifestCache,
    /// Monotonic counter incremented on index mutations, removals, and evictions.
    generation: u64,
    /// Monotonic counter incremented whenever a corrupt or missing layer evicts entries.
    layer_eviction_gen: u64,
}

struct VerifiedCachedImage {
    manifest: ImageManifest,
    /// This index entry must exist for restarts pinned to the build.
    digest_ref: String,
}

enum DiskCacheLookup {
    Hit(ImageManifest),
    Miss,
    MissingLayers {
        missing: Vec<String>,
        manifest_digest: String,
        config_digest: String,
    },
}

enum VerifiedRecheck {
    Published(ImageManifest),
    Retry,
    Removed,
    Valid,
}

const MAX_VERIFIED_MANIFESTS: usize = 128;

struct VerifiedCacheEntry {
    value: VerifiedCachedImage,
    last_used: AtomicU64,
}

struct VerifiedManifestCache {
    capacity: usize,
    access_tick: AtomicU64,
    entries: HashMap<String, VerifiedCacheEntry>,
}

impl VerifiedManifestCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            access_tick: AtomicU64::new(0),
            entries: HashMap::new(),
        }
    }

    fn next_tick(&self) -> u64 {
        self.access_tick
            .fetch_add(1, AtomicOrdering::Relaxed)
            .wrapping_add(1)
    }

    fn record_use(&self, last_used: &AtomicU64) {
        let current = self.access_tick.load(AtomicOrdering::Relaxed);
        if last_used.load(AtomicOrdering::Relaxed) != current {
            let tick = self.next_tick();
            last_used.fetch_max(tick, AtomicOrdering::Relaxed);
        }
    }

    fn get(&self, key: &str) -> Option<&VerifiedCachedImage> {
        let entry = self.entries.get(key)?;
        self.record_use(&entry.last_used);
        Some(&entry.value)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    fn touch(&mut self, key: &str) -> bool {
        if let Some(entry) = self.entries.get(key) {
            self.record_use(&entry.last_used);
            true
        } else {
            false
        }
    }

    fn insert(&mut self, key: String, value: VerifiedCachedImage) {
        let tick = self.next_tick();
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.value = value;
            *existing.last_used.get_mut() = tick;
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used.load(AtomicOrdering::Relaxed))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&lru_key);
        }
        self.entries.insert(
            key,
            VerifiedCacheEntry {
                value,
                last_used: AtomicU64::new(tick),
            },
        );
    }

    fn retain(&mut self, mut f: impl FnMut(&String, &mut VerifiedCachedImage) -> bool) {
        self.entries.retain(|k, entry| f(k, &mut entry.value));
    }

    fn values(&self) -> impl Iterator<Item = &VerifiedCachedImage> {
        self.entries.values().map(|entry| &entry.value)
    }

    fn is_full(&self) -> bool {
        self.entries.len() >= self.capacity
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

const MAX_REGISTRY_CLIENTS: usize = 32;
const MAX_REGISTRY_CLIENT_REPOSITORIES: usize = 64;

enum ClientBuildError {
    /// Plain-HTTP fallback client built without system roots while the system
    /// trust store is unreadable. Returned for the current pull only so the
    /// host slot stays uncached and the next pull retries loading system roots.
    UncachedFallback(Arc<oci_client::Client>),
    Failed(RegistryPullError),
}

type RegistryClientCell = Arc<OnceCell<Arc<oci_client::Client>>>;

// Token bytes stay in oci-client. Only the deadline for skipping explicit
// pull authentication is shared between tags of the same repository.
type PullAuth = Arc<Mutex<PullToken>>;

#[derive(Default)]
struct PullToken {
    generation: u64,
    deadline: Option<u64>,
    pending: Option<watch::Receiver<Option<Result<(), RegistryPullError>>>>,
}

struct RegistryClientEntry {
    host: String,
    cell: RegistryClientCell,
    repositories: HashMap<String, PullAuth>,
}

struct RegistryClientCache {
    capacity: usize,
    max_repositories: usize,
    entries: Vec<RegistryClientEntry>,
}

impl RegistryClientCache {
    fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, MAX_REGISTRY_CLIENT_REPOSITORIES)
    }

    fn with_limits(capacity: usize, max_repositories: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_repositories: max_repositories.max(1),
            entries: Vec::new(),
        }
    }

    fn acquire(&mut self, host: &str, repository: &str) -> (RegistryClientCell, PullAuth) {
        if let Some(pos) = self.entries.iter().position(|e| e.host == host) {
            let mut entry = self.entries.remove(pos);
            if entry.repositories.len() >= self.max_repositories
                && !entry.repositories.contains_key(repository)
            {
                entry.cell = Arc::new(OnceCell::new());
                entry.repositories.clear();
            }
            let auth = entry
                .repositories
                .entry(repository.to_owned())
                .or_default()
                .clone();
            let cell = entry.cell.clone();
            self.entries.push(entry);
            return (cell, auth);
        }

        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        let cell = Arc::new(OnceCell::new());
        let auth = PullAuth::default();
        self.entries.push(RegistryClientEntry {
            host: host.to_owned(),
            cell: cell.clone(),
            repositories: HashMap::from([(repository.to_owned(), auth.clone())]),
        });
        (cell, auth)
    }

    #[cfg(test)]
    fn get_or_insert(&mut self, host: &str, repository: &str) -> RegistryClientCell {
        self.acquire(host, repository).0
    }

    /// Remove an uninitialized slot only when `cell` was the last external
    /// reference to it. Dropping `cell` under the cache lock keeps the shared
    /// cell pooled for any concurrent waiter while letting the last failing
    /// caller reclaim an unused slot.
    fn remove_if_uninitialized(&mut self, host: &str, cell: RegistryClientCell) {
        let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.host == host && Arc::ptr_eq(&e.cell, &cell))
        else {
            return;
        };
        drop(cell);
        if let Some(once_cell) = Arc::get_mut(&mut self.entries[pos].cell)
            && !once_cell.initialized()
        {
            self.entries.remove(pos);
        }
    }
}

impl ImageStoreInner {
    fn new(images_dir: PathBuf, db: Database) -> BoxliteResult<Self> {
        let storage = Arc::new(ImageStorage::new(images_dir)?);
        let index = ImageIndexStore::new(db);
        Ok(Self {
            index,
            storage,
            verified: VerifiedManifestCache::new(MAX_VERIFIED_MANIFESTS),
            generation: 0,
            layer_eviction_gen: 0,
        })
    }

    fn upsert(&mut self, image_ref: &str, manifest: &ImageManifest) -> BoxliteResult<()> {
        let layers: Vec<String> = manifest.layers.iter().map(|l| l.digest.clone()).collect();
        let unchanged = matches!(
            self.index.get_if_valid(image_ref)?,
            Some(existing)
                if existing.complete
                    && existing.manifest_digest == manifest.manifest_digest
                    && existing.config_digest == manifest.config_digest
                    && existing.layers == layers
        );
        let cached_image = CachedImage {
            manifest_digest: manifest.manifest_digest.clone(),
            config_digest: manifest.config_digest.clone(),
            layers,
            cached_at: chrono::Utc::now().to_rfc3339(),
            complete: true,
        };
        self.index.upsert(image_ref, &cached_image)?;
        if !unchanged {
            self.generation = self.generation.wrapping_add(1);
            self.invalidate_verified(|reference| reference == image_ref);
        }
        tracing::debug!("Updated index for image: {}", image_ref);
        Ok(())
    }

    fn cached_verified_config(
        &self,
        manifest_digest: &str,
        config_digest: &str,
    ) -> Option<Arc<ImageConfiguration>> {
        self.verified.values().find_map(|entry| {
            let manifest = &entry.manifest;
            if manifest.manifest_digest == manifest_digest
                && manifest.config_digest == config_digest
            {
                manifest.verified_config.as_ref().map(Arc::clone)
            } else {
                None
            }
        })
    }

    fn dedup_verified_config(&self, manifest: &mut ImageManifest) {
        if let Some(config) =
            self.cached_verified_config(&manifest.manifest_digest, &manifest.config_digest)
        {
            manifest.verified_config = Some(config);
        }
    }

    fn invalidate_verified(&mut self, mut changed: impl FnMut(&str) -> bool) {
        self.verified
            .retain(|reference, entry| !changed(reference) && !changed(&entry.digest_ref));
    }

    fn invalidate_verified_for_layer(&mut self, layer_digest: &str) {
        self.generation = self.generation.wrapping_add(1);
        self.layer_eviction_gen = self.layer_eviction_gen.wrapping_add(1);
        self.verified.retain(|_, entry| {
            !entry
                .manifest
                .layers
                .iter()
                .any(|layer| layer.digest == layer_digest)
        });
    }

    fn has_verified_for_layer(&self, layer_digest: &str) -> bool {
        self.verified.values().any(|entry| {
            entry
                .manifest
                .layers
                .iter()
                .any(|layer| layer.digest == layer_digest)
        })
    }

    fn has_verified_for_any_layer(&self, layer_digests: &HashSet<&str>) -> bool {
        if layer_digests.len() == 1
            && let Some(&layer_digest) = layer_digests.iter().next()
        {
            return self.has_verified_for_layer(layer_digest);
        }
        self.verified.values().any(|entry| {
            entry
                .manifest
                .layers
                .iter()
                .any(|layer| layer_digests.contains(layer.digest.as_str()))
        })
    }

    fn invalidate_verified_for_layers(&mut self, layer_digests: &HashSet<&str>) {
        if layer_digests.len() == 1
            && let Some(&layer_digest) = layer_digests.iter().next()
        {
            self.invalidate_verified_for_layer(layer_digest);
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.layer_eviction_gen = self.layer_eviction_gen.wrapping_add(1);
        self.verified.retain(|_, entry| {
            !entry
                .manifest
                .layers
                .iter()
                .any(|layer| layer_digests.contains(layer.digest.as_str()))
        });
    }

    fn recheck_disk_hit(
        &self,
        image_ref: &str,
        manifest: &ImageManifest,
        snapshot_gen: u64,
        snapshot_evict_gen: u64,
    ) -> BoxliteResult<VerifiedRecheck> {
        if let Some(entry) = self.verified.get(image_ref) {
            return Ok(VerifiedRecheck::Published(entry.manifest.clone()));
        }
        if self.layer_eviction_gen != snapshot_evict_gen {
            return Ok(VerifiedRecheck::Retry);
        }
        if self.generation != snapshot_gen {
            return match self.index.get(image_ref)? {
                Some(cached)
                    if cached.complete
                        && cached.manifest_digest == manifest.manifest_digest
                        && cached.config_digest == manifest.config_digest =>
                {
                    Ok(VerifiedRecheck::Valid)
                }
                Some(cached) if cached.complete => Ok(VerifiedRecheck::Retry),
                _ => Ok(VerifiedRecheck::Removed),
            };
        }
        Ok(VerifiedRecheck::Valid)
    }

    fn has_valid_digest_alias(
        &self,
        digest_ref: &str,
        manifest: &ImageManifest,
    ) -> BoxliteResult<bool> {
        Ok(self.index.get_if_valid(digest_ref)?.is_some_and(|cached| {
            cached.complete
                && cached.manifest_digest == manifest.manifest_digest
                && cached.config_digest == manifest.config_digest
        }))
    }
}

// ============================================================================
// IMAGE STORE (thread-safe facade)
// ============================================================================

/// Thread-safe OCI image store.
///
/// Provides a simple, thread-safe API for image operations. Locking is handled
/// internally - callers don't need to manage locks.
///
/// # Thread Safety
///
/// - `pull()`: Releases lock during network I/O for better concurrency
/// - `storage()`: Returns shared storage for creating `BlobSource`
///
/// # Example
///
/// ```ignore
/// let store = Arc::new(ImageStore::new(images_dir, db, vec![], None)?);
///
/// // Pull image (thread-safe, releases lock during download)
/// let manifest = store.pull("python:alpine").await?;
///
/// // Create BlobSource for accessing layers
/// let storage = store.storage().await;
/// let blob_source = BlobSource::Store(StoreBlobSource::new(storage));
/// ```
pub struct ImageStore {
    /// Mutable state protected by RwLock
    inner: RwLock<ImageStoreInner>,
    in_flight: Mutex<HashMap<ResolveKey, ResolveReceiver>>,
    /// Per-host clients so registry TLS settings and auth state stay isolated.
    registry_clients: Mutex<RegistryClientCache>,
    /// Registry host names to search for unqualified image references.
    registries: Vec<String>,
    /// Registry transport, TLS, auth, and search settings.
    image_registries: Vec<ImageRegistry>,
    /// Proxy for every registry request; `None` leaves it to the environment.
    image_registry_proxy: Option<ImageRegistryProxy>,
}

impl std::fmt::Debug for ImageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageStore").finish()
    }
}

impl ImageStore {
    /// Create a new image store for the given images' directory.
    ///
    /// # Arguments
    /// * `images_dir` - Directory for image cache
    /// * `db` - Database for image index
    /// * `image_registries` - Registry transport, TLS, auth, and search settings
    /// * `image_registry_proxy` - Proxy for registry requests, already validated;
    ///   `None` leaves proxying to the environment
    pub fn new(
        images_dir: PathBuf,
        db: Database,
        image_registries: Vec<ImageRegistry>,
        image_registry_proxy: Option<ImageRegistryProxy>,
    ) -> BoxliteResult<Self> {
        validate_image_registries(&image_registries)?;

        let inner = ImageStoreInner::new(images_dir, db)?;
        let registries = search_registries(&image_registries);
        Ok(Self {
            inner: RwLock::new(inner),
            in_flight: Mutex::new(HashMap::new()),
            registry_clients: Mutex::new(RegistryClientCache::new(MAX_REGISTRY_CLIENTS)),
            registries,
            image_registries,
            image_registry_proxy,
        })
    }

    /// Get shared reference to image storage for BlobSource creation.
    ///
    /// This allows creating `StoreBlobSource` that can outlive the lock.
    pub async fn storage(&self) -> Arc<ImageStorage> {
        Arc::clone(&self.inner.read().await.storage)
    }

    /// Compute cache directory for a local OCI bundle.
    ///
    /// Returns an isolated cache path based on bundle path and manifest digest.
    /// This ensures cache invalidation when bundle content changes.
    pub async fn local_bundle_cache_dir(
        &self,
        bundle_path: &std::path::Path,
        manifest_digest: &str,
    ) -> PathBuf {
        self.inner
            .read()
            .await
            .storage
            .local_bundle_cache_dir(bundle_path, manifest_digest)
    }

    // ========================================================================
    // PUBLIC API
    // ========================================================================

    /// Pull an image from registry (or return cached manifest).
    ///
    /// This method:
    /// 1. Parses and resolves image reference using configured registries
    /// 2. Checks local cache for each candidate (quick read lock)
    /// 3. If not cached, downloads from registry (releases lock during I/O)
    /// 4. Tries each registry candidate in order until one succeeds
    ///
    /// Thread-safe: Multiple concurrent pulls of the same image will only
    /// download once; others will get the cached result.
    pub async fn pull(&self, image_ref: &str) -> BoxliteResult<ImageManifest> {
        self.resolve(image_ref, CacheUse::First).await
    }

    /// Resolve an image against its registry even when it is cached, keeping
    /// the cached copy for when the registry gives no answer.
    ///
    /// The cache answers by ref string and never re-checks it, so a tag keeps
    /// resolving to whatever it pointed at when this host first pulled it.
    /// Layers are keyed by their own digests, so asking again downloads only
    /// what changed. The cache stands in only for a registry that did not
    /// answer — see [`RegistryPullError`] — never for one that said the image
    /// is gone or not this caller's to read.
    pub async fn refresh(&self, image_ref: &str) -> BoxliteResult<ImageManifest> {
        self.resolve(image_ref, CacheUse::Fallback).await
    }

    async fn resolve(&self, image_ref: &str, cache: CacheUse) -> BoxliteResult<ImageManifest> {
        let key = (image_ref.to_owned(), cache);
        loop {
            let (mut receiver, sender) = match self.in_flight.lock().entry(key.clone()) {
                Entry::Occupied(entry) => (entry.get().clone(), None),
                Entry::Vacant(entry) => {
                    let (sender, receiver) = watch::channel(None);
                    entry.insert(receiver.clone());
                    (receiver, Some(sender))
                }
            };

            if let Some(sender) = sender {
                drop(receiver);
                // Drop the entry before closing the channel, even on cancellation.
                let flight = ResolveFlight {
                    store: self,
                    key: &key,
                };
                let result = self.resolve_once(image_ref, cache).await;
                drop(flight);
                // Only callers already waiting on this flight get its result.
                if sender.receiver_count() != 0 {
                    sender.send_replace(Some(result.clone()));
                }
                return result;
            }

            if receiver
                .changed()
                .instrument(boot_span!("image.wait_pull"))
                .await
                .is_ok()
            {
                return receiver
                    .borrow()
                    .as_ref()
                    .expect("flight completed")
                    .clone();
            }
            // The leader was cancelled; join or start a fresh flight.
        }
    }

    async fn resolve_once(&self, image_ref: &str, cache: CacheUse) -> BoxliteResult<ImageManifest> {
        use super::ReferenceIter;

        tracing::debug!(
            image_ref = %image_ref,
            registries = ?self.registries,
            "Starting image pull with registry fallback"
        );

        // Parse image reference and create iterator over registry candidates
        let candidates = ReferenceIter::new(image_ref, &self.registries)
            .map_err(|e| BoxliteError::Storage(format!("invalid image reference: {e}")))?;

        let mut errors: Vec<(String, BoxliteError)> = Vec::new();
        let mut throttled = false;

        for reference in candidates {
            let ref_str = reference.whole();

            if cache == CacheUse::First
                && let Some(manifest) = self.cached_manifest(&reference, &ref_str).await?
            {
                tracing::info!("Using cached image: {}", ref_str);
                return Ok(manifest);
            }

            // Slow path: pull from registry
            tracing::info!("Pulling image from registry: {}", ref_str);
            match self.pull_from_registry(&reference).await {
                Ok(manifest) => {
                    if !errors.is_empty() {
                        tracing::info!(
                            original = %image_ref,
                            resolved = %ref_str,
                            "Successfully pulled image after {} attempts",
                            errors.len() + 1
                        );
                    }
                    return Ok(manifest);
                }
                Err(failure) => {
                    let answered = matches!(
                        failure,
                        RegistryPullError::Failed(_) | RegistryPullError::Unauthorized(_)
                    );
                    throttled |= matches!(failure, RegistryPullError::Throttled(_));
                    let e = failure.into_error();
                    if !answered && cache == CacheUse::Fallback {
                        let cached = self.cached_manifest(&reference, &ref_str).await?;
                        if let Some(manifest) = cached {
                            tracing::warn!(
                                reference = %ref_str,
                                error = %e,
                                "Registry gave no answer; using the cached image"
                            );
                            return Ok(manifest);
                        }
                    }
                    tracing::debug!(
                        reference = %ref_str,
                        error = %e,
                        "Failed to pull image candidate, trying next"
                    );
                    errors.push((ref_str, e));
                }
            }
        }

        // All candidates failed - format comprehensive error message
        if errors.is_empty() {
            Err(BoxliteError::Storage(format!(
                "No registries configured for image: {}",
                image_ref
            )))
        } else {
            let details: Vec<String> = errors
                .iter()
                .map(|(registry, err)| format!("  - {}: {}", registry, err))
                .collect();

            // A throttled registry says nothing about the image, so the caller
            // is told to wait rather than that the pull failed.
            if throttled {
                return Err(BoxliteError::ResourceExhausted(format!(
                    "image registry rate limit reached pulling '{}'; retry later:\n{}",
                    image_ref,
                    details.join("\n")
                )));
            }

            Err(BoxliteError::Storage(format!(
                "Failed to pull image '{}' after trying {} {}:\n{}",
                image_ref,
                errors.len(),
                if errors.len() == 1 {
                    "registry"
                } else {
                    "registries"
                },
                details.join("\n")
            )))
        }
    }

    /// List all cached images.
    ///
    /// Returns a vector of (reference, CachedImage) tuples ordered by cache time (Newest first).
    pub async fn list(&self) -> BoxliteResult<Vec<(String, CachedImage)>> {
        let inner = self.inner.read().await;
        inner.index.list_all()
    }

    /// Drop every reference `is_match` accepts from the index, all of them or,
    /// on error, none, and return how many went. They are chosen under the
    /// same write lock that drops them, so a reference a pull indexes
    /// meanwhile is either among them or indexed after. Their layers stay in
    /// storage, so pulling one of these builds again reuses them.
    pub async fn forget_matching(&self, is_match: impl Fn(&str) -> bool) -> BoxliteResult<usize> {
        let mut inner = self.inner.write().await;
        let references: Vec<String> = inner
            .index
            .list_all()?
            .into_iter()
            .map(|(reference, _)| reference)
            .filter(|reference| is_match(reference))
            .collect();
        inner.index.remove_all(&references)?;
        if !references.is_empty() {
            inner.generation = inner.generation.wrapping_add(1);
            let removed: HashSet<&str> = references.iter().map(String::as_str).collect();
            inner.invalidate_verified(|reference| removed.contains(reference));
        }
        Ok(references.len())
    }

    /// Load an OCI image from a local directory.
    ///
    /// Reads OCI layout files (index.json, manifest blob) using oci-spec types
    /// and returns an `ImageManifest`. Layers and configs are imported into the
    /// image store using hard links.
    ///
    /// Expected structure:
    ///   ```text
    ///   {path}/
    ///     oci-layout       - OCI layout specification file
    ///     index.json       - OCI image index (references manifests)
    ///     blobs/sha256/    - Content-addressed blobs
    ///       {manifest_digest}
    ///       {config_digest}
    ///       {layer_digest_1}
    ///       {layer_digest_2}
    ///       ...
    ///   ```
    ///
    /// # Arguments
    /// * `path` - Path to local image directory
    ///
    /// # Returns
    /// `ImageManifest` with layer digests and config digest
    ///
    /// # Errors
    /// - If `path/index.json` or `path/oci-layout` doesn't exist
    /// - If any referenced blob is missing
    /// - If hard linking fails
    pub async fn load_from_local(&self, path: std::path::PathBuf) -> BoxliteResult<ImageManifest> {
        tracing::info!("Loading OCI image from local path: {}", path.display());

        // 1. Validate OCI layout
        let oci_layout_path = path.join("oci-layout");
        if !oci_layout_path.exists() {
            return Err(BoxliteError::Storage(format!(
                "Local image must contain oci-layout file, not found at: {}",
                oci_layout_path.display()
            )));
        }

        // 2. Load and parse index.json using oci_client types
        let index_path = path.join("index.json");
        let index_json = std::fs::read_to_string(&index_path)
            .map_err(|e| BoxliteError::Storage(format!("Failed to read index.json: {}", e)))?;

        let index: OciImageIndex = serde_json::from_str(&index_json)
            .map_err(|e| BoxliteError::Storage(format!("Failed to parse index.json: {}", e)))?;

        // 3. Get first manifest descriptor
        let manifest_desc = index
            .manifests
            .first()
            .ok_or_else(|| BoxliteError::Storage("No manifests found in index.json".into()))?;

        // 4. Resolve to ImageManifest (handles at most one level of ImageIndex)
        let manifest_digest = self.get_image_manifest(&path, manifest_desc)?;

        // 5. Parse ImageManifest to extract config and layers
        let manifest_blob_path = path.join("blobs").join(manifest_digest.replace(':', "/"));

        let (config_digest_str, layers) = self.parse_oci_manifest_from_path(
            &manifest_blob_path,
            &format!("image manifest {}", manifest_digest),
        )?;

        // Note: Blobs are NOT imported to storage. LocalBundleBlobSource reads
        // directly from the bundle path, avoiding duplication.

        tracing::info!(
            "Loaded local OCI image: config={}, {} layers, manifest={}",
            config_digest_str,
            layers.len(),
            manifest_digest
        );

        Ok(ImageManifest {
            manifest_digest: manifest_digest.to_string(),
            layers,
            config_digest: config_digest_str,
            verified_config: None,
            diff_ids: Vec::new(), // Populated later if config is available
        })
    }

    /// Get an ImageManifest digest from the descriptor.
    ///
    /// Handles at most two levels (like containerd):
    /// - index.json → ImageManifest (single platform)
    /// - index.json → ImageIndex → ImageManifest (multi-platform)
    ///
    /// Note: While the OCI image index specification theoretically supports
    /// arbitrary nesting, common implementations like containerd only support
    /// at most one level of indirection.
    ///
    /// # Arguments
    /// * `image_dir` - Base directory containing blobs/
    /// * `descriptor` - Starting descriptor (may point to ImageIndex or ImageManifest)
    ///
    /// # Returns
    /// The digest of the ImageManifest
    fn get_image_manifest(
        &self,
        image_dir: &std::path::Path,
        descriptor: &ImageIndexEntry,
    ) -> BoxliteResult<String> {
        // Check media type using string matching
        let media_type = MediaType::from(descriptor.media_type.as_str());

        match media_type {
            MediaType::ImageIndex => {
                tracing::info!("ImageIndex detected, selecting platform-specific manifest");

                // Load the ImageIndex blob
                let index_blob_path = image_dir
                    .join("blobs")
                    .join(descriptor.digest.replace(':', "/"));

                if !index_blob_path.exists() {
                    return Err(BoxliteError::Storage(format!(
                        "ImageIndex blob not found: {}",
                        index_blob_path.display()
                    )));
                }

                let index_json = std::fs::read_to_string(&index_blob_path).map_err(|e| {
                    BoxliteError::Storage(format!("Failed to read ImageIndex blob: {}", e))
                })?;

                let child_index: OciImageIndex =
                    serde_json::from_str(&index_json).map_err(|e| {
                        BoxliteError::Storage(format!("Failed to parse ImageIndex: {}", e))
                    })?;

                // Detect platform
                let (platform_os, platform_arch) = Self::detect_platform();

                tracing::debug!(
                    "Selecting platform manifest: {}/{} (Rust arch: {})",
                    platform_os,
                    platform_arch,
                    std::env::consts::ARCH
                );

                // Select platform-specific manifest descriptor using unified function
                let platform_manifest =
                    self.select_platform_manifest(&child_index, platform_os, platform_arch)?;

                tracing::info!(
                    "Selected platform-specific manifest: {}",
                    platform_manifest.digest
                );

                // Verify the selected manifest is an ImageManifest (not another ImageIndex)
                let platform_mt = MediaType::from(platform_manifest.media_type.as_str());
                match platform_mt {
                    MediaType::ImageIndex => Err(BoxliteError::Storage(format!(
                        "Nested ImageIndex not supported (platform manifest {} is an ImageIndex, not ImageManifest)",
                        platform_manifest.digest
                    ))),
                    _ => {
                        tracing::debug!("Platform manifest is ImageManifest");
                        Ok(platform_manifest.digest.clone())
                    }
                }
            }
            MediaType::ImageManifest => {
                tracing::debug!(
                    "ImageManifest found, returning digest: {}",
                    descriptor.digest
                );
                Ok(descriptor.digest.clone())
            }
            _ => Err(BoxliteError::Storage(format!(
                "Unsupported media type: {}. Expected ImageManifest or ImageIndex",
                media_type
            ))),
        }
    }

    // ========================================================================
    // INTERNAL: Cache Operations
    // ========================================================================

    /// Look up a verified local image without querying SQLite or reading blobs
    /// on a memory hit. On a miss, read the disk snapshot under a read lock,
    /// verify layers outside the lock, and either publish under a write lock
    /// (backfilling any missing digest alias) or return directly under a read
    /// lock when the in-memory cache is full and no alias backfill is needed.
    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "image.cache_lookup",
        skip_all
    )]
    async fn cached_manifest(
        &self,
        reference: &Reference,
        image_ref: &str,
    ) -> BoxliteResult<Option<ImageManifest>> {
        loop {
            let (snapshot_gen, snapshot_evict_gen, storage, mut manifest) = {
                let inner = self.inner.read().await;
                if let Some(entry) = inner.verified.get(image_ref) {
                    return Ok(Some(entry.manifest.clone()));
                }
                match self.load_cached_from_disk(&inner, image_ref, None)? {
                    DiskCacheLookup::Hit(manifest) => (
                        inner.generation,
                        inner.layer_eviction_gen,
                        Arc::clone(&inner.storage),
                        manifest,
                    ),
                    DiskCacheLookup::Miss => return Ok(None),
                    DiskCacheLookup::MissingLayers { missing, .. } => {
                        drop(inner);
                        let mut inner = self.inner.write().await;
                        for digest in &missing {
                            inner.invalidate_verified_for_layer(digest);
                        }
                        return Ok(None);
                    }
                }
            };

            if let Some(bad_digest) = Self::verify_cached_layers(&storage, &manifest).await {
                tracing::warn!(
                    reference = %image_ref,
                    digest = %bad_digest,
                    "Cached image failed layer verification, will re-pull"
                );
                self.inner
                    .write()
                    .await
                    .invalidate_verified_for_layer(&bad_digest);
                return Ok(None);
            }

            #[cfg(test)]
            tokio::task::yield_now().await;

            let digest_ref = digest_key(reference, &manifest);
            let mut inner = match self.inner.try_write() {
                Ok(inner) => inner,
                Err(_) => {
                    let inner = self.inner.read().await;
                    match inner.recheck_disk_hit(
                        image_ref,
                        &manifest,
                        snapshot_gen,
                        snapshot_evict_gen,
                    )? {
                        VerifiedRecheck::Published(cached) => return Ok(Some(cached)),
                        VerifiedRecheck::Retry => {
                            drop(inner);
                            continue;
                        }
                        VerifiedRecheck::Removed => return Ok(None),
                        VerifiedRecheck::Valid => {
                            if inner.verified.is_full()
                                && (digest_ref == image_ref
                                    || inner.has_valid_digest_alias(&digest_ref, &manifest)?)
                            {
                                inner.dedup_verified_config(&mut manifest);
                                return Ok(Some(manifest));
                            }
                            drop(inner);
                            self.inner.write().await
                        }
                    }
                }
            };

            match inner.recheck_disk_hit(image_ref, &manifest, snapshot_gen, snapshot_evict_gen)? {
                VerifiedRecheck::Published(cached) => return Ok(Some(cached)),
                VerifiedRecheck::Retry => {
                    drop(inner);
                    continue;
                }
                VerifiedRecheck::Removed => return Ok(None),
                VerifiedRecheck::Valid => {}
            }
            if digest_ref != image_ref && !inner.has_valid_digest_alias(&digest_ref, &manifest)? {
                inner.upsert(&digest_ref, &manifest)?;
            }
            inner.dedup_verified_config(&mut manifest);
            inner.verified.insert(
                image_ref.to_owned(),
                VerifiedCachedImage {
                    manifest: manifest.clone(),
                    digest_ref,
                },
            );
            return Ok(Some(manifest));
        }
    }

    /// Verify all cached layers in `manifest` against their expected sizes.
    /// Returns the digest of the first layer that failed verification, if any.
    async fn verify_cached_layers(
        storage: &ImageStorage,
        manifest: &ImageManifest,
    ) -> Option<String> {
        for layer in &manifest.layers {
            if !matches!(
                storage.verify_layer(&layer.digest, layer.size).await,
                Ok(true)
            ) {
                return Some(layer.digest.clone());
            }
        }
        None
    }

    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "image.cache_read",
        skip_all
    )]
    fn load_cached_from_disk(
        &self,
        inner: &ImageStoreInner,
        image_ref: &str,
        reuse_config: Option<&ImageManifest>,
    ) -> BoxliteResult<DiskCacheLookup> {
        // Check if image exists in index
        let cached = match inner.index.get(image_ref)? {
            Some(c) if c.complete => c,
            _ => {
                tracing::debug!("Image not in cache or incomplete: {}", image_ref);
                return Ok(DiskCacheLookup::Miss);
            }
        };

        // Verify all files still exist, surfacing missing layers for cache eviction.
        if !inner.storage.verify_blobs_exist(&cached.layers) {
            let missing_layers: Vec<String> = cached
                .layers
                .iter()
                .filter(|digest| !inner.storage.has_layer(digest))
                .cloned()
                .collect();
            tracing::warn!(
                reference = %image_ref,
                missing_layers = ?missing_layers,
                "Cached image layer files missing, will re-download"
            );
            return Ok(DiskCacheLookup::MissingLayers {
                missing: missing_layers,
                manifest_digest: cached.manifest_digest.clone(),
                config_digest: cached.config_digest.clone(),
            });
        }

        if !inner.storage.has_manifest(&cached.manifest_digest) {
            tracing::debug!("Manifest file missing: {}", cached.manifest_digest);
            tracing::warn!(
                "Cached image files missing, will re-download: {}",
                image_ref
            );
            return Ok(DiskCacheLookup::Miss);
        }

        if !inner.storage.has_config(&cached.config_digest) {
            tracing::debug!("Config blob missing: {}", cached.config_digest);
            tracing::warn!(
                "Cached image files missing, will re-download: {}",
                image_ref
            );
            return Ok(DiskCacheLookup::Miss);
        }

        // Load manifest from disk
        let manifest = self.load_manifest_from_disk(inner, &cached, reuse_config)?;
        Ok(DiskCacheLookup::Hit(manifest))
    }

    fn load_manifest_from_disk(
        &self,
        inner: &ImageStoreInner,
        cached: &CachedImage,
        reuse_config: Option<&ImageManifest>,
    ) -> BoxliteResult<ImageManifest> {
        let manifest = inner.storage.load_manifest(&cached.manifest_digest)?;

        let (layers, config_digest) = match manifest {
            oci_client::manifest::OciManifest::Image(ref img) => {
                let layers = Self::layers_from_image(img)?;
                let config_digest = img.config.digest.clone();
                (layers, config_digest)
            }
            _ => {
                return Err(BoxliteError::Storage(
                    "cached manifest is not a simple image".into(),
                ));
            }
        };

        if config_digest != cached.config_digest {
            return Err(BoxliteError::Storage(format!(
                "cached manifest {} config digest mismatch: index has {}, manifest has {}",
                cached.manifest_digest, cached.config_digest, config_digest
            )));
        }

        let config =
            self.verified_config(inner, &cached.manifest_digest, &config_digest, reuse_config)?;
        Ok(ImageManifest {
            manifest_digest: cached.manifest_digest.clone(),
            layers,
            config_digest,
            diff_ids: Self::config_diff_ids(&config),
            verified_config: Some(config),
        })
    }

    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "image.verify_config",
        skip_all
    )]
    fn verified_config(
        &self,
        inner: &ImageStoreInner,
        manifest_digest: &str,
        config_digest: &str,
        reuse_config: Option<&ImageManifest>,
    ) -> BoxliteResult<Arc<ImageConfiguration>> {
        if let Some(reuse) = reuse_config
            && reuse.manifest_digest == manifest_digest
            && reuse.config_digest == config_digest
            && let Some(config) = reuse.verified_config.as_ref()
        {
            return Ok(Arc::clone(config));
        }
        // The normal ref-cache hit returns the Arc directly. On an alias miss,
        // reuse the same manifest's config without a second independent cache:
        // index mutations already invalidate the relevant verified entries.
        if let Some(config) = inner.cached_verified_config(manifest_digest, config_digest) {
            return Ok(config);
        }
        Self::read_verified_config(&inner.storage, config_digest).map(Arc::new)
    }

    /// Read and digest-verify the image config blob on disk before parsing.
    ///
    /// Returns `Err` when the config blob can't be read, fails its digest
    /// check, or can't be parsed so downstream DiffID verification never
    /// mistakes a corrupt/untrusted config for one that declares no DiffIDs.
    fn read_verified_config(
        storage: &ImageStorage,
        config_digest: &str,
    ) -> BoxliteResult<ImageConfiguration> {
        use sha2::{Digest, Sha256};

        let config_path = storage.config_path(config_digest);
        let config_bytes = std::fs::read(&config_path).map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to read image config {} for diff_ids: {}",
                config_digest, e
            ))
        })?;

        // The config blob is content-addressed by config_digest, but
        // download_config takes an existence-only fast path and the cache-hit
        // path never re-downloads — so re-verify the bytes here before trusting
        // their DiffIDs. Otherwise a corrupted / tampered cached config could
        // supply attacker-chosen rootfs.diff_ids and defeat layer verification.
        let computed = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        if computed != config_digest {
            return Err(BoxliteError::Storage(format!(
                "image config digest mismatch: expected {}, computed {} ({} bytes)",
                config_digest,
                computed,
                config_bytes.len()
            )));
        }

        serde_json::from_slice(&config_bytes).map_err(|e| {
            BoxliteError::Storage(format!(
                "failed to parse image config {} for diff_ids: {}",
                config_digest, e
            ))
        })
    }

    fn config_diff_ids(config: &ImageConfiguration) -> Vec<String> {
        config
            .rootfs()
            .diff_ids()
            .iter()
            .map(|d| d.to_string())
            .collect()
    }

    #[cfg(test)]
    fn load_diff_ids_from_config(
        &self,
        inner: &ImageStoreInner,
        config_digest: &str,
    ) -> BoxliteResult<Vec<String>> {
        Self::read_verified_config(&inner.storage, config_digest)
            .map(|config| Self::config_diff_ids(&config))
    }

    // ========================================================================
    // INTERNAL: Registry Operations (releases lock during I/O)
    // ========================================================================

    /// Pull image from registry using a typed Reference.
    ///
    /// This method handles the actual network I/O - manifest pull, layer download, etc.
    /// Lock is released during network I/O to allow other operations.
    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "image.pull_registry",
        skip_all
    )]
    async fn pull_from_registry(
        &self,
        reference: &Reference,
    ) -> Result<ImageManifest, RegistryPullError> {
        let (client, pull_auth) = self
            .registry_client(reference)
            .instrument(boot_span!("registry.get_client"))
            .await?;
        let auth = registry_auth_for(reference.registry(), &self.image_registries);

        // A cold exchange must stay explicit: implicit auth swallows token
        // service failures and can turn throttling into a manifest 401.
        let reused = authenticate_pull(&client, reference, &auth, &pull_auth, None).await?;
        let result = self.pull_authenticated(&client, reference, &auth).await;
        if reused.is_none() || !matches!(result, Err(RegistryPullError::Unauthorized(_))) {
            return result;
        }
        // Even a blob can reject a previously valid token. Never turn an
        // explicit refusal into offline fallback if the retry fails.
        authenticate_pull(&client, reference, &auth, &pull_auth, reused)
            .await
            .map_err(|e| RegistryPullError::Failed(e.into_error()))?;
        self.pull_authenticated(&client, reference, &auth)
            .await
            .map_err(|e| RegistryPullError::Failed(e.into_error()))
    }

    async fn pull_authenticated(
        &self,
        client: &oci_client::Client,
        reference: &Reference,
        auth: &OciRegistryAuth,
    ) -> Result<ImageManifest, RegistryPullError> {
        let (manifest, manifest_digest_str) = client
            .pull_manifest(reference, auth)
            .instrument(boot_span!("registry.get_manifest"))
            .await
            .map_err(|e| RegistryPullError::from_registry("manifest", e))?;

        // Digest-addressed blobs can be written independently of the index.
        let storage = self.storage().await;
        storage.save_manifest(&manifest, &manifest_digest_str)?;

        // Step 3: Extract image manifest (may pull platform-specific manifest for multi-platform images)
        let mut image_manifest = self
            .extract_image_manifest(client, reference, &manifest, manifest_digest_str)
            .await?;

        // Step 4: Download layers (no lock during download, atomic file writes)
        let verified_evict_gen = self
            .download_layers(client, reference, &image_manifest.layers)
            .instrument(boot_span!("image.download_layers"))
            .await?;

        // Step 5: Download config (no lock during download)
        self.download_config(client, reference, &image_manifest.config_digest)
            .instrument(boot_span!("image.download_config"))
            .await?;

        // Step 5b: Verify and parse once, for both DiffID verification and startup.
        {
            let cached = self.inner.read().await.cached_verified_config(
                &image_manifest.manifest_digest,
                &image_manifest.config_digest,
            );
            let _verify = boot_span!("image.verify_config").entered();
            let config = match cached {
                Some(config) => config,
                None => Arc::new(Self::read_verified_config(
                    &storage,
                    &image_manifest.config_digest,
                )?),
            };
            image_manifest.diff_ids = Self::config_diff_ids(&config);
            image_manifest.verified_config = Some(config);
        }

        // Step 6: Index it under the ref it was pulled by and the digest it resolved to
        if let Some(config) = self
            .record_in_index(reference, &image_manifest, verified_evict_gen)
            .instrument(boot_span!("image.update_index"))
            .await?
        {
            image_manifest.verified_config = Some(config);
        }

        Ok(image_manifest)
    }

    /// Index a pulled image under the digest it resolved to and, the first time
    /// this host caches that ref, under the ref as well.
    ///
    /// The digest's entry is what a pinned pull finds: a restart reads its
    /// disk's build by it, and so do curated pins and catalog hits. The ref's
    /// entry keeps the build this host first cached for it, as it always has,
    /// because a box made before builds were recorded restarts by reading it,
    /// and moving it to follow the tag would pair a newer build's config with
    /// that box's disk. A new disk never reads it — a refresh hands its answer
    /// straight back — so nothing needs it to move.
    async fn record_in_index(
        &self,
        reference: &Reference,
        manifest: &ImageManifest,
        verified_evict_gen: u64,
    ) -> BoxliteResult<Option<Arc<ImageConfiguration>>> {
        let by_ref = reference.whole();
        let by_digest = digest_key(reference, manifest);

        loop {
            let mut saw_verified_hit = false;
            let mut recheck_on_gen_change = None;
            let mut invalid_first = None;
            let first_verified = if by_digest != by_ref {
                let disk_first = {
                    let inner = self.inner.read().await;
                    if inner.verified.contains_key(&by_ref) {
                        saw_verified_hit = true;
                        None
                    } else {
                        match self.load_cached_from_disk(&inner, &by_ref, Some(manifest)) {
                            Ok(DiskCacheLookup::Hit(first)) => {
                                Some((inner.layer_eviction_gen, Arc::clone(&inner.storage), first))
                            }
                            Ok(DiskCacheLookup::Miss) => {
                                recheck_on_gen_change = Some(inner.generation);
                                None
                            }
                            Ok(DiskCacheLookup::MissingLayers {
                                missing,
                                manifest_digest,
                                config_digest,
                            }) => {
                                drop(inner);
                                let mut inner = self.inner.write().await;
                                for digest in &missing {
                                    inner.invalidate_verified_for_layer(digest);
                                }
                                invalid_first = Some((manifest_digest, config_digest));
                                None
                            }
                            Err(err) => {
                                drop(inner);
                                let mut inner = self.inner.write().await;
                                inner.upsert(&by_digest, manifest)?;
                                if manifest.verified_config.is_some()
                                    && inner.layer_eviction_gen == verified_evict_gen
                                {
                                    let mut manifest_to_cache = manifest.clone();
                                    inner.dedup_verified_config(&mut manifest_to_cache);
                                    let digest_entry = VerifiedCachedImage {
                                        manifest: manifest_to_cache,
                                        digest_ref: by_digest.clone(),
                                    };
                                    inner.verified.insert(by_digest, digest_entry);
                                }
                                return Err(err);
                            }
                        }
                    }
                };
                if let Some((first_evict_gen, storage, first_manifest)) = disk_first {
                    if let Some(bad_digest) =
                        Self::verify_cached_layers(&storage, &first_manifest).await
                    {
                        self.inner
                            .write()
                            .await
                            .invalidate_verified_for_layer(&bad_digest);
                        invalid_first =
                            Some((first_manifest.manifest_digest, first_manifest.config_digest));
                        None
                    } else {
                        Some((first_evict_gen, first_manifest))
                    }
                } else {
                    None
                }
            } else {
                None
            };

            #[cfg(test)]
            tokio::task::yield_now().await;

            let mut inner = self.inner.write().await;
            let (keep_first, verified_first_to_cache) = if by_digest != by_ref {
                if inner.verified.touch(&by_ref) {
                    (true, None)
                } else if let Some((first_evict_gen, first_manifest)) = first_verified {
                    if inner.layer_eviction_gen != first_evict_gen {
                        drop(inner);
                        continue;
                    }
                    match inner.index.get(&by_ref)? {
                        Some(cached)
                            if cached.complete
                                && cached.manifest_digest == first_manifest.manifest_digest
                                && cached.config_digest == first_manifest.config_digest =>
                        {
                            (true, Some(first_manifest))
                        }
                        Some(cached) if cached.complete => {
                            drop(inner);
                            continue;
                        }
                        _ => (false, None),
                    }
                } else if let Some((bad_m, bad_c)) = invalid_first
                    && inner.index.get(&by_ref)?.is_some_and(|c| {
                        c.complete && (c.manifest_digest != bad_m || c.config_digest != bad_c)
                    })
                {
                    drop(inner);
                    continue;
                } else if (saw_verified_hit
                    || recheck_on_gen_change
                        .is_some_and(|snapshot_gen| inner.generation != snapshot_gen))
                    && inner.index.get(&by_ref)?.is_some_and(|c| c.complete)
                {
                    drop(inner);
                    continue;
                } else {
                    (false, None)
                }
            } else {
                (false, None)
            };

            if by_digest != by_ref {
                inner.upsert(&by_digest, manifest)?;
            }
            if !keep_first {
                inner.upsert(&by_ref, manifest)?;
            }
            if let Some(mut first_manifest) = verified_first_to_cache
                && first_manifest.verified_config.is_some()
            {
                let first_digest_ref = digest_key(reference, &first_manifest);
                if first_digest_ref == by_digest
                    || inner.has_valid_digest_alias(&first_digest_ref, &first_manifest)?
                {
                    inner.dedup_verified_config(&mut first_manifest);
                    inner.verified.insert(
                        by_ref.clone(),
                        VerifiedCachedImage {
                            manifest: first_manifest,
                            digest_ref: first_digest_ref,
                        },
                    );
                }
            }
            let mut returned_config = None;
            if manifest.verified_config.is_some() && inner.layer_eviction_gen == verified_evict_gen
            {
                let mut manifest_to_cache = manifest.clone();
                inner.dedup_verified_config(&mut manifest_to_cache);
                returned_config = manifest_to_cache.verified_config.clone();
                let entry = || VerifiedCachedImage {
                    manifest: manifest_to_cache.clone(),
                    digest_ref: by_digest.clone(),
                };
                if !keep_first && by_ref != by_digest {
                    inner.verified.insert(by_ref, entry());
                }
                let digest_entry = entry();
                inner.verified.insert(by_digest, digest_entry);
            } else if manifest.verified_config.is_some() {
                returned_config = inner
                    .cached_verified_config(&manifest.manifest_digest, &manifest.config_digest);
            }
            return Ok(returned_config);
        }
    }

    // ========================================================================
    // INTERNAL: Manifest Parsing
    // ========================================================================

    async fn extract_image_manifest(
        &self,
        client: &oci_client::Client,
        reference: &Reference,
        manifest: &oci_client::manifest::OciManifest,
        manifest_digest: String,
    ) -> Result<ImageManifest, RegistryPullError> {
        match manifest {
            oci_client::manifest::OciManifest::Image(img) => {
                let layers = Self::layers_from_image(img)?;
                let config_digest = img.config.digest.clone();
                Ok(ImageManifest {
                    manifest_digest,
                    layers,
                    config_digest,
                    verified_config: None,
                    diff_ids: Vec::new(), // Populated after config download
                })
            }
            oci_client::manifest::OciManifest::ImageIndex(index) => {
                self.extract_platform_manifest(client, reference, index)
                    .await
            }
        }
    }

    fn layers_from_image(
        image: &oci_client::manifest::OciImageManifest,
    ) -> BoxliteResult<Vec<LayerInfo>> {
        let mut layers = Vec::with_capacity(image.layers.len());
        for layer in &image.layers {
            // Reject non-distributable / foreign layers (CVE-2020-15157 mitigation)
            if layer.media_type.contains("nondistributable") || layer.media_type.contains("foreign")
            {
                return Err(BoxliteError::Image(format!(
                    "Refusing non-distributable layer {}: media_type={} — \
                     boxlite does not support foreign layer URLs",
                    layer.digest, layer.media_type
                )));
            }
            if layer.urls.as_ref().is_some_and(|urls| !urls.is_empty()) {
                return Err(BoxliteError::Image(format!(
                    "Refusing layer {} with foreign URLs: {:?} — \
                     foreign layer URLs are rejected for security (CVE-2020-15157)",
                    layer.digest, layer.urls
                )));
            }

            layers.push(LayerInfo {
                digest: layer.digest.clone(),
                media_type: layer.media_type.clone(),
                size: layer.size,
            });
        }
        Ok(layers)
    }

    async fn extract_platform_manifest(
        &self,
        client: &oci_client::Client,
        reference: &Reference,
        index: &oci_client::manifest::OciImageIndex,
    ) -> Result<ImageManifest, RegistryPullError> {
        let (platform_os, platform_arch) = Self::detect_platform();

        tracing::debug!(
            "Image index detected, selecting platform: {}/{} (Rust arch: {})",
            platform_os,
            platform_arch,
            std::env::consts::ARCH
        );

        let platform_manifest = self.select_platform_manifest(index, platform_os, platform_arch)?;

        let platform_ref = build_platform_ref(reference, &platform_manifest.digest);
        let platform_reference: Reference = platform_ref
            .parse()
            .map_err(|e| BoxliteError::Storage(format!("invalid platform reference: {e}")))?;

        tracing::info!(
            "Pulling platform-specific manifest: {}",
            platform_manifest.digest
        );
        let (platform_image, platform_digest) = client
            .pull_manifest(
                &platform_reference,
                &registry_auth_for(reference.registry(), &self.image_registries),
            )
            .instrument(boot_span!("registry.get_platform_manifest"))
            .await
            .map_err(|e| RegistryPullError::from_registry("platform manifest", e))?;

        self.storage()
            .await
            .save_manifest(&platform_image, &platform_digest)?;

        match platform_image {
            oci_client::manifest::OciManifest::Image(img) => {
                let layers = Self::layers_from_image(&img)?;
                let config_digest = img.config.digest.clone();
                Ok(ImageManifest {
                    manifest_digest: platform_digest,
                    layers,
                    config_digest,
                    verified_config: None,
                    diff_ids: Vec::new(), // Populated after config download
                })
            }
            _ => Err(BoxliteError::Storage("platform manifest is not a valid image".into()).into()),
        }
    }

    fn detect_platform() -> (&'static str, &'static str) {
        let os = "linux";
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            "x86" => "386",
            "arm" => "arm",
            other => other,
        };
        (os, arch)
    }

    fn select_platform_manifest<'b>(
        &self,
        index: &'b oci_client::manifest::OciImageIndex,
        platform_os: &str,
        platform_arch: &str,
    ) -> BoxliteResult<&'b oci_client::manifest::ImageIndexEntry> {
        index
            .manifests
            .iter()
            .find(|m| {
                if let Some(p) = &m.platform {
                    p.os == platform_os && p.architecture == platform_arch
                } else {
                    false
                }
            })
            .ok_or_else(|| {
                let available = index
                    .manifests
                    .iter()
                    .filter_map(|m| {
                        m.platform
                            .as_ref()
                            .map(|p| format!("{}/{}", p.os, p.architecture))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                BoxliteError::Storage(format!(
                    "no image found for platform {}/{}. Available platforms: {}",
                    platform_os, platform_arch, available
                ))
            })
    }

    // ========================================================================
    // INTERNAL: Layer Download (no lock during I/O)
    // ========================================================================

    async fn download_layers(
        &self,
        client: &oci_client::Client,
        reference: &Reference,
        layers: &[LayerInfo],
    ) -> Result<u64, RegistryPullError> {
        use futures::future::join_all;

        let (storage, mut verified_evict_gen) = {
            let inner = self.inner.read().await;
            (Arc::clone(&inner.storage), inner.layer_eviction_gen)
        };
        let mut layers_to_download = Vec::new();
        let mut single_missing: Option<&str> = None;
        let mut missing_layers = HashSet::new();
        for layer in layers {
            if storage.has_layer(&layer.digest) {
                match storage.verify_layer(&layer.digest, layer.size).await {
                    Ok(true) => {
                        tracing::debug!(digest = %layer.digest, "Layer tarball cached and verified");
                        continue;
                    }
                    Ok(false) => {
                        tracing::warn!(
                            digest = %layer.digest,
                            expected_size = layer.size,
                            "Cached layer failed verification, will re-download"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            digest = %layer.digest,
                            expected_size = layer.size,
                            error = %e,
                            "Cached layer verification failed with error, will re-download"
                        );
                    }
                }
                // Evict cached manifests referencing this layer so warm lookups
                // re-verify on disk; keep the file itself until re-download succeeds.
                self.inner
                    .write()
                    .await
                    .invalidate_verified_for_layer(&layer.digest);
            } else {
                let digest = layer.digest.as_str();
                if !missing_layers.is_empty() {
                    missing_layers.insert(digest);
                } else if let Some(first) = single_missing {
                    if first != digest {
                        missing_layers.insert(first);
                        missing_layers.insert(digest);
                    }
                } else {
                    single_missing = Some(digest);
                }
            }
            layers_to_download.push(layer);
        }

        if !missing_layers.is_empty() {
            let has_verified = {
                let inner = self.inner.read().await;
                inner.has_verified_for_any_layer(&missing_layers)
            };
            if has_verified {
                self.inner
                    .write()
                    .await
                    .invalidate_verified_for_layers(&missing_layers);
            }
        } else if let Some(digest) = single_missing {
            let has_verified = {
                let inner = self.inner.read().await;
                inner.has_verified_for_layer(digest)
            };
            if has_verified {
                self.inner
                    .write()
                    .await
                    .invalidate_verified_for_layer(digest);
            }
        }

        if layers_to_download.is_empty() {
            return Ok(verified_evict_gen);
        }

        // If every layer will be freshly downloaded (none reused from disk cache),
        // sample `layer_eviction_gen` after this pull's own pre-check evictions and
        // before starting parallel downloads so any eviction of an earlier-committed
        // layer during `join_all` still suppresses stale memory publish.
        if layers_to_download.len() == layers.len() {
            verified_evict_gen = self.inner.read().await.layer_eviction_gen;
        }

        tracing::info!(
            "Downloading {} layers in parallel",
            layers_to_download.len()
        );

        // Download in parallel (no lock held)
        let download_futures = layers_to_download
            .into_iter()
            .map(|layer| Self::download_layer(&storage, client, reference, layer));

        let results = join_all(download_futures).await;

        // All layers finished. A refusal must survive an earlier outage;
        // a warm 401 must reach the single token refresh above.
        if let Some(error) = results
            .into_iter()
            .filter_map(Result::err)
            .max_by_key(|e| match e {
                RegistryPullError::Unauthorized(_) => 3,
                RegistryPullError::Failed(_) => 2,
                RegistryPullError::Throttled(_) => 1,
                RegistryPullError::Unanswered(_) => 0,
            })
        {
            return Err(error);
        }

        Ok(verified_evict_gen)
    }

    #[tracing::instrument(
        target = "boxlite.boot",
        level = "debug",
        name = "image.download_layer",
        skip_all
    )]
    async fn download_layer(
        storage: &ImageStorage,
        client: &oci_client::Client,
        reference: &Reference,
        layer: &LayerInfo,
    ) -> Result<(), RegistryPullError> {
        const MAX_RETRIES: u32 = 3;

        tracing::info!("Downloading layer: {}", layer.digest);

        let mut last_error = None;

        for attempt in 1..=MAX_RETRIES {
            if attempt > 1 {
                tracing::info!(
                    "Retrying layer download (attempt {}/{}): {}",
                    attempt,
                    MAX_RETRIES,
                    layer.digest
                );
            }

            let mut staged = match storage
                .stage_layer_download(&layer.digest, layer.size)
                .instrument(boot_span!("image.stage_layer"))
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    last_error = Some(RegistryPullError::Failed(BoxliteError::Storage(format!(
                        "Failed to stage layer {} download: {e}",
                        layer.digest
                    ))));
                    continue;
                }
            };

            // Download (no lock)
            match client
                .pull_blob(
                    reference,
                    &OciDescriptor {
                        digest: layer.digest.clone(),
                        media_type: layer.media_type.clone(),
                        size: layer.size,
                        urls: None,
                        annotations: None,
                    },
                    staged.file(),
                )
                .instrument(boot_span!("registry.get_layer"))
                .await
            {
                Ok(_) => match staged
                    .commit()
                    .instrument(boot_span!("image.commit_layer"))
                    .await
                {
                    Ok(true) => {
                        tracing::info!("Downloaded and verified layer: {}", layer.digest);
                        return Ok(());
                    }
                    Ok(false) => {
                        tracing::warn!(
                            "Layer integrity check failed (attempt {}): hash mismatch for {}",
                            attempt,
                            layer.digest
                        );
                        last_error = Some(RegistryPullError::Failed(BoxliteError::Storage(
                            "layer integrity verification failed: hash mismatch".to_string(),
                        )));
                    }
                    Err(e) => {
                        tracing::warn!("Layer commit error (attempt {}): {}", attempt, e);
                        last_error = Some(RegistryPullError::Failed(BoxliteError::Storage(
                            format!("layer commit error: {e}"),
                        )));
                    }
                },
                Err(e) => {
                    tracing::warn!("Layer download failed (attempt {}): {}", attempt, e);
                    last_error = Some(RegistryPullError::from_registry(
                        &format!("layer {}", layer.digest),
                        e,
                    ));
                    staged
                        .abort()
                        .instrument(boot_span!("image.abort_layer"))
                        .await;
                    if matches!(last_error, Some(RegistryPullError::Unauthorized(_))) {
                        break;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            RegistryPullError::Failed(BoxliteError::Storage(
                "download failed after retries".to_string(),
            ))
        }))
    }

    async fn download_config(
        &self,
        client: &oci_client::Client,
        reference: &Reference,
        config_digest: &str,
    ) -> Result<(), RegistryPullError> {
        let storage = self.storage().await;
        if boot_span!("image.lookup_config").in_scope(|| storage.has_config(config_digest)) {
            tracing::debug!("Config blob already cached: {}", config_digest);
            return Ok(());
        }

        tracing::debug!("Downloading config blob: {}", config_digest);
        let mut staged = storage
            .stage_config_download(config_digest)
            .instrument(boot_span!("image.stage_config"))
            .await?;

        // Download to temp file (no lock)
        if let Err(e) = client
            .pull_blob(
                reference,
                &OciDescriptor {
                    digest: config_digest.to_string(),
                    media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                    size: 0,
                    urls: None,
                    annotations: None,
                },
                staged.file(),
            )
            .instrument(boot_span!("registry.get_config"))
            .await
        {
            staged
                .abort()
                .instrument(boot_span!("image.abort_config"))
                .await;
            return Err(RegistryPullError::from_registry("config", e));
        }

        // Verify and commit (atomic move to final location)
        if !staged
            .commit()
            .instrument(boot_span!("image.commit_config"))
            .await?
        {
            return Err(BoxliteError::Storage(format!(
                "Config blob verification failed for {}",
                config_digest
            ))
            .into());
        }

        Ok(())
    }

    #[cfg(test)]
    async fn client_for(
        &self,
        reference: &Reference,
    ) -> Result<Arc<oci_client::Client>, RegistryPullError> {
        Ok(self.registry_client(reference).await?.0)
    }

    async fn registry_client(
        &self,
        reference: &Reference,
    ) -> Result<(Arc<oci_client::Client>, PullAuth), RegistryPullError> {
        let host = reference.registry();
        let (cell, auth) = self
            .registry_clients
            .lock()
            .acquire(host, reference.repository());
        let result = cell
            .get_or_try_init(|| self.build_client(host))
            .await
            .map(Arc::clone);
        match result {
            Ok(client) => Ok((client, auth)),
            Err(ClientBuildError::UncachedFallback(client)) => {
                self.registry_clients
                    .lock()
                    .remove_if_uninitialized(host, cell);
                Ok((client, PullAuth::default()))
            }
            Err(ClientBuildError::Failed(err)) => {
                self.registry_clients
                    .lock()
                    .remove_if_uninitialized(host, cell);
                Err(err)
            }
        }
    }

    /// Build lazily, off the async runtime. Unlike `Client::new`, propagate
    /// errors rather than falling back to a client without the TLS/proxy settings.
    async fn build_client(&self, host: &str) -> Result<Arc<oci_client::Client>, ClientBuildError> {
        let mut config = client_config_for_registry(host, &self.image_registries);
        image_registry_proxy::apply(self.image_registry_proxy.as_ref(), &mut config);
        // `skip_verify` disables TLS verification, so it does not consult the system certificate
        // store. `ClientProtocol::Http` connects to the registry over plain HTTP, but still
        // attaches system roots when readable so HTTPS Bearer token endpoints and redirects
        // signed by a private CA verify; if the store is unreadable, plain HTTP uses a one-off
        // fallback client with the bundled Mozilla roots for the current pull and leaves the
        // host slot uncached so the next pull retries loading system roots.
        let (roots, cacheable) = if config.accept_invalid_certificates {
            (&[][..], true)
        } else if matches!(config.protocol, ClientProtocol::Http) {
            match system_trust::root_certificates()
                .instrument(boot_span!("registry.load_roots"))
                .await
            {
                Ok(roots) => (roots, true),
                Err(_) => (&[][..], false),
            }
        } else {
            (
                system_trust::root_certificates()
                    .await
                    .map_err(|err| ClientBuildError::Failed(RegistryPullError::Unanswered(err)))?,
                true,
            )
        };
        let client = tokio::task::spawn_blocking(move || {
            config.extra_root_certificates = roots.to_vec();
            oci_client::Client::try_from(config).map(Arc::new)
        })
        .await
        .map_err(|e| {
            ClientBuildError::Failed(RegistryPullError::Failed(BoxliteError::Internal(format!(
                "registry client task failed: {e}"
            ))))
        })?
        .map_err(|e| {
            let mut message = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                message.push_str(&format!(": {cause}"));
                source = cause.source();
            }
            ClientBuildError::Failed(RegistryPullError::Failed(BoxliteError::Config(format!(
                "failed to create registry client for '{host}': {message}"
            ))))
        })?;
        if cacheable {
            Ok(client)
        } else {
            Err(ClientBuildError::UncachedFallback(client))
        }
    }

    /// Parse OCI image manifest from file path.
    ///
    /// Reads an OCI ImageManifest from the given path and extracts
    /// config digest and layer information.
    ///
    /// # Arguments
    /// * `manifest_path` - Path to the manifest JSON file
    /// * `context` - Description for error messages (e.g., "platform manifest", "image manifest")
    ///
    /// # Returns
    /// Tuple of (config_digest_string, layers_vector)
    fn parse_oci_manifest_from_path(
        &self,
        manifest_path: &std::path::Path,
        context: &str,
    ) -> BoxliteResult<(String, Vec<LayerInfo>)> {
        let manifest_json = std::fs::read_to_string(manifest_path)
            .map_err(|e| BoxliteError::Storage(format!("Failed to read manifest file: {}", e)))?;

        let oci_manifest: ClientOciImageManifest = serde_json::from_str(&manifest_json)
            .map_err(|e| BoxliteError::Storage(format!("Failed to parse {}: {}", context, e)))?;

        let config_digest_str = oci_manifest.config.digest.clone();
        let layers = Self::layers_from_image(&oci_manifest)?;

        Ok((config_digest_str, layers))
    }
}

/// How long a registry may take to accept a connection, and then to send the
/// next bytes, before the pull gives up on it.
///
/// Without a bound, a registry that drops packets or stalls after connecting
/// blocks a box's first start for as long as the OS keeps the socket, and a
/// refresh never reaches its fallback to the cache. A timeout is a transport
/// failure, so it counts as no answer. The read bound resets on every read, so
/// a large layer that keeps streaming is never cut off. Short under test, so a
/// stalled registry can be exercised without waiting out the real bounds.
#[cfg(not(test))]
const REGISTRY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(not(test))]
const REGISTRY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
const REGISTRY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(test)]
const REGISTRY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

fn client_config_for_registry(host: &str, image_registries: &[ImageRegistry]) -> ClientConfig {
    let registry = image_registries
        .iter()
        .find(|registry| registry.host == host);

    let protocol = match registry.map(|registry| &registry.transport) {
        Some(RegistryTransport::Http) => ClientProtocol::Http,
        _ => ClientProtocol::Https,
    };

    ClientConfig {
        protocol,
        accept_invalid_certificates: registry.is_some_and(|registry| registry.skip_verify),
        connect_timeout: Some(REGISTRY_CONNECT_TIMEOUT),
        read_timeout: Some(REGISTRY_READ_TIMEOUT),
        ..Default::default()
    }
}

/// The index key a build is found by wherever it was pulled from: its
/// repository pinned to the manifest digest it resolved to.
fn digest_key(reference: &Reference, manifest: &ImageManifest) -> String {
    Reference::with_digest(
        reference.registry().to_string(),
        reference.repository().to_string(),
        manifest.manifest_digest.clone(),
    )
    .whole()
}

type ResolveKey = (String, CacheUse);
type ResolveReceiver = watch::Receiver<Option<BoxliteResult<ImageManifest>>>;

struct ResolveFlight<'a> {
    store: &'a ImageStore,
    key: &'a ResolveKey,
}

impl Drop for ResolveFlight<'_> {
    fn drop(&mut self) {
        self.store.in_flight.lock().remove(self.key);
    }
}

/// How much a pull trusts the ref-keyed cache.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CacheUse {
    /// A cached image answers without asking the registry: [`ImageStore::pull`].
    First,
    /// The registry is asked first, and the cached image answers only when the
    /// registry gives no answer: [`ImageStore::refresh`].
    Fallback,
}

/// A registry pull that failed, sorted by whether a cached copy may stand in.
///
/// Only a registry that gave no answer may be covered for. A 401 or a 404 is
/// the registry's answer, and serving the cached build over it would hide that
/// the image is gone or no longer this caller's to read.
#[derive(Clone, Debug)]
enum RegistryPullError {
    Unauthorized(BoxliteError),
    /// Nothing reached the registry — its host did not resolve, resolved to an
    /// address the pull refuses, or could not be connected to — or it failed on
    /// its side (5xx).
    Unanswered(BoxliteError),
    /// The registry throttled the pull (429). No answer about the image either,
    /// so the cache may stand in; kept apart so that, with nothing cached, the
    /// caller is told to retry later rather than that the pull failed.
    Throttled(BoxliteError),
    /// Anything else, including every answer the registry gave.
    Failed(BoxliteError),
}

impl RegistryPullError {
    /// Sorts a failed request to the registry — for the manifest, a platform
    /// manifest, a layer or the config — by whether the registry answered.
    ///
    /// Every exchange is sorted the same way, not just the first: a registry
    /// that answered the tag and then throttled or failed on the platform
    /// manifest or a layer still gave no answer about the build. Blob requests
    /// report their status through `RequestError`, so its status decides; one
    /// with none never reached the registry.
    fn from_registry(what: &str, error: oci_client::errors::OciDistributionError) -> Self {
        use oci_client::errors::{OciDistributionError, OciErrorCode};

        let status = match &error {
            OciDistributionError::UnauthorizedError { .. } => Some(401),
            OciDistributionError::ServerError { code, .. } => Some(*code),
            OciDistributionError::RequestError(e) => e.status().map(|s| s.as_u16()),
            _ => None,
        };
        let throttled = status == Some(429)
            || matches!(&error, OciDistributionError::RegistryError { envelope, .. }
                if envelope.errors.iter().any(|e| e.code == OciErrorCode::Toomanyrequests));
        let unanswered = match &error {
            OciDistributionError::RequestError(_) => status.is_none_or(|code| code >= 500),
            OciDistributionError::ServerError { code, .. } => *code >= 500,
            _ => false,
        };
        let codes = match &error {
            OciDistributionError::RegistryError { envelope, .. } => {
                registry_codes(envelope.errors.iter().map(|e| &e.code))
            }
            // The client keeps no body for a 401, so its status is the code.
            OciDistributionError::UnauthorizedError { .. } => {
                registry_codes([&OciErrorCode::Unauthorized])
            }
            _ => String::new(),
        };
        let error = BoxliteError::Storage(format!("failed to pull {what}{codes}: {error}"));
        if status == Some(401) {
            Self::Unauthorized(error)
        } else if throttled {
            Self::Throttled(error)
        } else if unanswered {
            Self::Unanswered(error)
        } else {
            Self::Failed(error)
        }
    }

    /// Sorts a failed token exchange, which comes before the registry says
    /// anything about the image. The client keeps only the response body, not
    /// its status, so the body decides. `TOOMANYREQUESTS` anywhere in it is a
    /// rate limit, since throttling pages are rarely well-formed. A refusal
    /// needs the error envelope's `UNAUTHORIZED` or `DENIED` code — a page
    /// that merely says "denied" is a proxy's, not the registry's — and is an
    /// answer, as is any refusal of credentials this caller supplied. Anything
    /// else from an anonymous request is a service that did not answer.
    fn from_token_exchange(
        error: oci_client::errors::OciDistributionError,
        auth: &OciRegistryAuth,
    ) -> Self {
        use oci_client::errors::{OciDistributionError, OciEnvelope, OciErrorCode};

        let OciDistributionError::AuthenticationFailure(reason) = &error else {
            return Self::from_registry("a registry token", error);
        };
        let codes: Vec<OciErrorCode> = serde_json::from_str::<OciEnvelope>(reason)
            .map(|envelope| envelope.errors.into_iter().map(|e| e.code).collect())
            .unwrap_or_default();
        let throttled = reason.to_ascii_lowercase().contains("toomanyrequests");
        let refused = codes
            .iter()
            .any(|code| matches!(code, OciErrorCode::Unauthorized | OciErrorCode::Denied));
        let error = BoxliteError::Storage(format!(
            "failed to pull a registry token{}: {error}",
            registry_codes(&codes)
        ));
        if throttled {
            Self::Throttled(error)
        } else if refused || !matches!(auth, OciRegistryAuth::Anonymous) {
            Self::Failed(error)
        } else {
            Self::Unanswered(error)
        }
    }

    fn into_error(self) -> BoxliteError {
        match self {
            Self::Unauthorized(error)
            | Self::Unanswered(error)
            | Self::Throttled(error)
            | Self::Failed(error) => error,
        }
    }
}

/// The error codes a registry answered with, as ` [MANIFEST_UNKNOWN]`, or
/// nothing when it sent none.
///
/// The client renders an error by its free-text message alone, which every
/// registry words its own way; the code is what tells an image that is gone
/// from one this caller may not read. It goes into the message because the
/// message is all a runner reports of a failed pull, and the control plane
/// reads the code back from there.
fn registry_codes<'a>(
    codes: impl IntoIterator<Item = &'a oci_client::errors::OciErrorCode>,
) -> String {
    let names: Vec<String> = codes
        .into_iter()
        .filter_map(|code| serde_json::to_value(code).ok())
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    if names.is_empty() {
        String::new()
    } else {
        format!(" [{}]", names.join(", "))
    }
}

impl From<BoxliteError> for RegistryPullError {
    fn from(error: BoxliteError) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for RegistryPullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(error)
            | Self::Unanswered(error)
            | Self::Throttled(error)
            | Self::Failed(error) => error.fmt(f),
        }
    }
}

async fn authenticate_pull(
    client: &oci_client::Client,
    reference: &Reference,
    auth: &OciRegistryAuth,
    state: &PullAuth,
    rejected: Option<u64>,
) -> Result<Option<u64>, RegistryPullError> {
    // Dropping the sender on cancellation lets a waiter take over. A late
    // 401 for a previous generation cannot retire a newer token.
    let (sender, now) = loop {
        let now = chrono::Utc::now().timestamp() as u64;
        let mut pending = {
            let mut token = state.lock();
            if rejected != Some(token.generation) && token.deadline.is_some_and(|end| now < end) {
                return Ok(Some(token.generation));
            }
            match &token.pending {
                Some(rx) if rx.has_changed().is_ok() => rx.clone(),
                _ => {
                    let (tx, rx) = watch::channel(None);
                    token.pending = Some(rx);
                    token.deadline = None;
                    break (tx, now);
                }
            }
        };
        if pending.changed().await.is_ok() {
            pending
                .borrow()
                .clone()
                .expect("completed token exchange")?;
            return Ok(None);
        }
    };
    let token = client
        .auth(reference, auth, oci_client::RegistryOperation::Pull)
        .instrument(boot_span!("registry.auth"))
        .await
        .map_err(|e| RegistryPullError::from_token_exchange(e, auth));
    let deadline = match &token {
        Ok(Some(t)) if !matches!(auth, OciRegistryAuth::Bearer(_)) => token_deadline(t, now),
        _ => None,
    };
    {
        let mut state = state.lock();
        state.pending = None;
        state.generation = state.generation.wrapping_add(1);
        state.deadline = deadline;
    }
    let result = token.map(|_| ());
    let _ = sender.send(Some(result.clone()));
    result.map(|_| None)
}

// The claim only schedules a refresh. The OCI client checks its own cache
// and the registry authorizes every manifest request.
fn token_deadline(token: &str, now: u64) -> Option<u64> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let Some(payload) = token.split('.').nth(1) else {
        return Some(now + oci_client::client::DEFAULT_TOKEN_EXPIRATION_SECS as u64);
    };
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_u64()
}

fn registry_auth_for(host: &str, image_registries: &[ImageRegistry]) -> OciRegistryAuth {
    let auth = image_registries
        .iter()
        .find(|registry| registry.host == host)
        .map(|registry| &registry.auth);

    match auth {
        Some(ImageRegistryAuth::Basic { username, password }) => {
            OciRegistryAuth::Basic(username.clone(), password.clone())
        }
        Some(ImageRegistryAuth::Bearer { token }) => OciRegistryAuth::Bearer(token.clone()),
        _ => OciRegistryAuth::Anonymous,
    }
}

fn search_registries(image_registries: &[ImageRegistry]) -> Vec<String> {
    let mut registries = Vec::new();
    for registry in image_registries.iter().filter(|registry| registry.search) {
        if !registries.iter().any(|host| host == &registry.host) {
            registries.push(registry.host.clone());
        }
    }
    registries
}

fn validate_image_registries(image_registries: &[ImageRegistry]) -> BoxliteResult<()> {
    for registry in image_registries {
        let host = registry.host.trim();
        if host.is_empty() {
            return Err(BoxliteError::Config(
                "image registry host cannot be empty".to_string(),
            ));
        }
        if host.contains("://") || host.contains('/') {
            return Err(BoxliteError::Config(format!(
                "image registry host must be host[:port], not a URL: {}",
                registry.host
            )));
        }
    }
    Ok(())
}

// ============================================================================
// SHARED TYPE ALIAS
// ============================================================================

/// Shared reference to ImageStore.
///
/// Used by `ImageManager` and `ImageObject` to share the same store.
pub type SharedImageStore = Arc<ImageStore>;

/// Build the per-platform pull reference from registry+repository only.
///
/// `Reference::whole()` preserves any incoming tag *or* digest, so naively
/// appending `"@{platform_digest}"` produces the invalid double-`@` form
/// `repo@sha256:idx@sha256:plat` for digest-pinned refs (e.g.
/// `ghcr.io/.../base@sha256:...`). The OCI distribution spec accepts at
/// most one tag-or-digest qualifier per reference, so the per-platform
/// ref must be rebuilt from the host+path components.
fn build_platform_ref(reference: &Reference, platform_digest: &str) -> String {
    format!(
        "{}/{}@{}",
        reference.registry(),
        reference.repository(),
        platform_digest
    )
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::db::Database;
    use std::path::Path;

    fn test_registry_password() -> String {
        String::from_utf8(vec![115, 101, 99, 114, 101, 116]).unwrap()
    }

    fn test_bearer_token() -> String {
        String::from_utf8(vec![111, 112, 97, 113, 117, 101]).unwrap()
    }

    #[test]
    fn pull_token_deadline_respects_expiration_and_rejects_invalid_claims() {
        assert_eq!(token_deadline("opaque", 10), Some(70));
        assert_eq!(
            token_deadline("header.eyJleHAiOjQyfQ.signature", 10),
            Some(42)
        );
        assert_eq!(token_deadline("header.invalid.signature", 10), None);
    }

    #[test]
    fn build_platform_ref_collapses_digest_pinned_input_to_single_digest() {
        // Digest-pinned input — previous impl returned
        // `ghcr.io/.../base@sha256:idx@sha256:plat`, which fails to parse.
        let reference: Reference =
            "ghcr.io/boxlite-ai/boxlite-agent-base@sha256:834dcb65465985fc2f648451d76c81d166bc7672391c9064a0a115ce6306c85f"
                .parse()
                .expect("parse digest-pinned input");
        let platform_digest =
            "sha256:abc1230000000000000000000000000000000000000000000000000000000000";

        let platform_ref = build_platform_ref(&reference, platform_digest);

        assert_eq!(
            platform_ref,
            "ghcr.io/boxlite-ai/boxlite-agent-base@sha256:abc1230000000000000000000000000000000000000000000000000000000000",
        );
        // Has exactly one `@` qualifier and round-trips through Reference.
        assert_eq!(platform_ref.matches('@').count(), 1);
        let _: Reference = platform_ref
            .parse()
            .expect("rebuilt platform ref must parse");
    }

    #[test]
    fn build_platform_ref_drops_tag_when_resolving_to_platform_digest() {
        let reference: Reference = "docker.io/library/alpine:3.23"
            .parse()
            .expect("parse tagged input");
        let platform_digest =
            "sha256:def4560000000000000000000000000000000000000000000000000000000000";

        let platform_ref = build_platform_ref(&reference, platform_digest);

        let parsed: Reference = platform_ref
            .parse()
            .expect("rebuilt platform ref must parse");
        assert_eq!(parsed.registry(), "docker.io");
        assert_eq!(parsed.repository(), "library/alpine");
        assert_eq!(parsed.digest(), Some(platform_digest));
        assert_eq!(parsed.tag(), None);
    }

    #[test]
    fn client_config_uses_exact_registry_transport_and_tls_settings() {
        let registries = [
            ImageRegistry::http("registry.local:5000").with_skip_verify(true),
            ImageRegistry::https("registry.example.com").with_skip_verify(true),
        ];
        let cases = [
            ("registry.local:5000", ClientProtocol::Http, true),
            ("registry.example.com", ClientProtocol::Https, true),
            ("docker.io", ClientProtocol::Https, false),
        ];

        for (host, protocol, accept_invalid_certificates) in cases {
            let config = client_config_for_registry(host, &registries);
            assert_eq!(config.protocol, protocol, "host={host}");
            assert_eq!(
                config.accept_invalid_certificates, accept_invalid_certificates,
                "host={host}"
            );
        }
    }

    #[test]
    fn registry_auth_uses_exact_registry_credentials() {
        let password = test_registry_password();
        let token = test_bearer_token();
        let registries = [
            ImageRegistry::https("basic.local").with_basic_auth("alice", password.as_str()),
            ImageRegistry::https("bearer.local").with_bearer_auth(token.as_str()),
            ImageRegistry::https("anonymous.local"),
        ];
        let cases = [
            (
                "basic.local",
                OciRegistryAuth::Basic("alice".to_string(), password),
            ),
            ("bearer.local", OciRegistryAuth::Bearer(token)),
            ("anonymous.local", OciRegistryAuth::Anonymous),
            ("docker.io", OciRegistryAuth::Anonymous),
        ];

        for (host, expected) in cases {
            assert_eq!(
                registry_auth_for(host, &registries),
                expected,
                "host={host}"
            );
        }
    }

    /// The HTTP client must get to make the connection even when the registry
    /// is on loopback and has no explicit runtime configuration.
    #[tokio::test]
    async fn pull_reaches_an_unconfigured_loopback_registry() {
        use std::time::Duration;
        use tokio::io::AsyncReadExt;
        use tokio::time::timeout;

        const CHILD_ENV: &str = "BOXLITE_TEST_LOOPBACK_PULL_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Isolate proxy settings without changing another test's environment.
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "images::store::tests::pull_reaches_an_unconfigured_loopback_registry",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .kill_on_drop(true);
            for name in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
            ] {
                command.env_remove(name);
            }
            let output = timeout(Duration::from_secs(10), command.output())
                .await
                .expect("isolated pull test must finish")
                .unwrap();
            assert!(
                output.status.success(),
                "isolated pull test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image_ref = format!("{}/acme/app:v1", listener.local_addr().unwrap());
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(temp_dir.path().join("images"), db, vec![], None).unwrap();

        let (pull, received) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                store.pull(&image_ref),
                timeout(Duration::from_secs(3), async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut byte = [0u8; 1];
                    assert_eq!(socket.read(&mut byte).await.unwrap(), 1);
                    // Close during TLS: reaching the server, not a successful
                    // image download, is the behavior this fixture observes.
                }),
            )
        })
        .await
        .expect("pull and listener must finish");
        assert!(
            received.is_ok(),
            "pull must reach the loopback registry; pull result: {pull:?}",
        );
        pull.expect_err("the fixture closes the connection during TLS");
    }

    /// A CA's PEM, and a TLS acceptor presenting a `localhost` certificate it issued.
    fn tls_issued_by_a_private_ca() -> (String, tokio_rustls::TlsAcceptor) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};

        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&leaf_key, &ca, &ca_key)
            .unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], key.into())
        .unwrap();
        (ca.pem(), tokio_rustls::TlsAcceptor::from(Arc::new(config)))
    }

    #[tokio::test]
    async fn pull_trusts_a_registry_ca_from_the_system_store() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;

        const CHILD_IMAGE_ENV: &str = "BOXLITE_TEST_SYSTEM_TRUST_PULL_IMAGE";
        if let Some(image_ref) = std::env::var_os(CHILD_IMAGE_ENV) {
            let temp_dir = tempfile::tempdir().unwrap();
            let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(temp_dir.path().join("images"), db, vec![], None).unwrap();
            let pulled = timeout(
                Duration::from_secs(5),
                store.pull(image_ref.to_str().unwrap()),
            )
            .await
            .expect("pull must finish");
            pulled.expect_err("the fixture serves no image");
            let roots = system_trust::root_certificates().await.unwrap();
            assert!(!roots.is_empty(), "the child loaded the fixture CA");
            tokio::fs::remove_file(std::env::var_os("SSL_CERT_FILE").unwrap())
                .await
                .unwrap();
            assert!(std::ptr::eq(
                roots,
                system_trust::root_certificates().await.unwrap()
            ));
            return;
        }

        let (registry_ca, tls) = tls_issued_by_a_private_ca();
        let (other_ca, _) = tls_issued_by_a_private_ca();
        let ca_dir = tempfile::tempdir().unwrap();
        for (store_holds_registry_ca, ca_pem) in [(true, registry_ca), (false, other_ca)] {
            let ca_file = ca_dir.path().join(format!("{store_holds_registry_ca}.pem"));
            std::fs::write(&ca_file, ca_pem).unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let tls = tls.clone();
            // The first request line, which only a completed TLS handshake can carry.
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.ok()?;
                let mut stream = tls.accept(tcp).await.ok()?;
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n") && stream.read(&mut byte).await.ok()? == 1 {
                    head.push(byte[0]);
                }
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\n\r\n").await;
                Some(String::from_utf8_lossy(&head).trim_end().to_string())
            });

            // A child process owns the trust store, so no other test sees SSL_CERT_FILE.
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "images::store::tests::pull_trusts_a_registry_ca_from_the_system_store",
                    "--nocapture",
                ])
                .env(CHILD_IMAGE_ENV, format!("localhost:{port}/acme/app:v1"))
                .env("SSL_CERT_FILE", &ca_file)
                .env_remove("SSL_CERT_DIR")
                .kill_on_drop(true);
            for name in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
            ] {
                command.env_remove(name);
            }
            let output = timeout(Duration::from_secs(10), command.output())
                .await
                .expect("isolated pull test must finish")
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated pull test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );

            let request = timeout(Duration::from_secs(1), server)
                .await
                .ok()
                .and_then(|joined| joined.unwrap());
            let reached = request
                .as_deref()
                .is_some_and(|line| line.starts_with("GET /v2/"));
            assert_eq!(
                reached, store_holds_registry_ca,
                "store holds the registry CA: {store_holds_registry_ca}; request: {request:?}",
            );
        }
    }

    #[tokio::test]
    async fn registry_clients_are_reused_only_within_a_host() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(dir.path());
        let first = "quay.io/acme/app:v1".parse().unwrap();
        let second = "quay.io/acme/other:v2".parse().unwrap();
        let other_host = "ghcr.io/acme/app:v1".parse().unwrap();

        let (first_client, second_client) =
            tokio::try_join!(store.client_for(&first), store.client_for(&second)).unwrap();
        assert!(Arc::ptr_eq(&first_client, &second_client));
        assert!(!Arc::ptr_eq(
            &first_client,
            &store.client_for(&other_host).await.unwrap()
        ));
    }

    #[tokio::test]
    async fn client_for_retries_after_system_trust_error_recovers() {
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_CERT_FILE_ENV: &str = "BOXLITE_TEST_CLIENT_FOR_SYSTEM_TRUST_RETRY";
        if let Some(cert_file) = std::env::var_os(CHILD_CERT_FILE_ENV) {
            let cert_path = std::path::PathBuf::from(cert_file);
            let dir = tempfile::tempdir().unwrap();
            let store = store_with_tmp(dir.path());
            let reference: Reference = "quay.io/acme/app:v1".parse().unwrap();

            assert!(
                store.client_for(&reference).await.is_err(),
                "unreadable SSL_CERT_FILE must prevent caching a rootless client"
            );
            assert!(store.registry_clients.lock().entries.is_empty());

            let (ca_pem, _) = tls_issued_by_a_private_ca();
            std::fs::write(&cert_path, ca_pem).unwrap();

            let client = store
                .client_for(&reference)
                .await
                .expect("client_for must retry and succeed once SSL_CERT_FILE recovers");
            let cached = store.client_for(&reference).await.unwrap();
            assert!(Arc::ptr_eq(&client, &cached));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::client_for_retries_after_system_trust_error_recovers",
                "--nocapture",
            ])
            .env(CHILD_CERT_FILE_ENV, &cert_path)
            .env("SSL_CERT_FILE", &cert_path)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated client_for retry test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated client_for retry test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn refresh_falls_back_to_cache_on_system_trust_error_and_errors_without_cache() {
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_ENV: &str = "BOXLITE_TEST_REFRESH_SYSTEM_TRUST_FALLBACK";
        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(&dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(dir.path().join("images"), db, vec![], None).unwrap();
            let cached_ref = "quay.io/acme/app:v1";
            let seeded = seed_cached_image(&store, cached_ref).await;

            // Warm verified cache via pull (CacheUse::First does not build a registry client).
            let warmed = store.pull(cached_ref).await.unwrap();
            assert!(warmed.verified_config.is_some());

            // With system_trust failing, refresh (CacheUse::Fallback) must fall back to local cache.
            let refreshed = store
                .refresh(cached_ref)
                .await
                .expect("refresh must fall back to verified local cache when system_trust fails");
            assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);

            // Without a local cache entry, refresh must surface the original system_trust error.
            let missing_err = store
                .refresh("quay.io/acme/missing:v1")
                .await
                .expect_err("refresh without local cache must fail when system_trust fails");
            assert!(
                missing_err
                    .to_string()
                    .contains("could not read the system certificate store"),
                "expected system_trust error, got: {missing_err}"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let missing_cert = dir.path().join("missing-ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::refresh_falls_back_to_cache_on_system_trust_error_and_errors_without_cache",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env("SSL_CERT_FILE", &missing_cert)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated refresh system_trust fallback test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated refresh system_trust fallback test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn refresh_does_not_fall_back_to_cache_on_client_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let bad_proxy = ImageRegistryProxy {
            http_proxy: None,
            https_proxy: Some("http://[::1".to_string()),
            no_proxy: None,
        };
        let store = ImageStore::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            Some(bad_proxy),
        )
        .unwrap();
        let cached_ref = "127.0.0.1:1/acme/app:v1";
        seed_cached_image(&store, cached_ref).await;

        let err = store
            .refresh(cached_ref)
            .await
            .expect_err("Client::try_from config error must remain Failed and not fall back");
        assert!(
            err.to_string().contains("failed to create registry client"),
            "expected client creation error, got: {err}"
        );
    }

    #[tokio::test]
    async fn client_for_http_registry_uses_uncached_fallback_until_system_trust_recovers() {
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_HTTP_ENV: &str = "BOXLITE_TEST_CLIENT_FOR_HTTP_FALLBACK_RETRY";
        if let Some(cert_file) = std::env::var_os(CHILD_HTTP_ENV) {
            let cert_path = std::path::PathBuf::from(cert_file);
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(&dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(
                dir.path().join("images"),
                db,
                vec![ImageRegistry::http("registry.local:5000")],
                None,
            )
            .unwrap();
            let reference: Reference = "registry.local:5000/acme/app:v1".parse().unwrap();

            let first = store.client_for(&reference).await.expect(
                "HTTP registry must still build a fallback client when system trust store is unreadable",
            );
            assert!(
                store.registry_clients.lock().entries.is_empty(),
                "fallback HTTP client without system roots must not be cached"
            );
            let second = store.client_for(&reference).await.unwrap();
            assert!(
                !Arc::ptr_eq(&first, &second),
                "subsequent call while roots are unreadable must retry instead of reusing fallback client"
            );
            assert!(store.registry_clients.lock().entries.is_empty());

            let (ca_pem, _) = tls_issued_by_a_private_ca();
            std::fs::write(&cert_path, ca_pem).unwrap();

            let recovered = store.client_for(&reference).await.unwrap();
            let cached = store.client_for(&reference).await.unwrap();
            assert!(
                Arc::ptr_eq(&recovered, &cached),
                "HTTP client built after system roots recover must be cached and reused"
            );
            assert_eq!(store.registry_clients.lock().entries.len(), 1);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("does-not-exist-ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::client_for_http_registry_uses_uncached_fallback_until_system_trust_recovers",
                "--nocapture",
            ])
            .env(CHILD_HTTP_ENV, &cert_path)
            .env("SSL_CERT_FILE", &cert_path)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated HTTP client_for fallback retry test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated HTTP client_for fallback retry test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn client_for_http_registry_keeps_recovered_waiter_client_pooled() {
        use std::future::Future;
        use std::task::Poll;
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_HTTP_WAITER_ENV: &str = "BOXLITE_TEST_CLIENT_FOR_HTTP_FALLBACK_WAITER";
        if let Some(cert_file) = std::env::var_os(CHILD_HTTP_WAITER_ENV) {
            let cert_path = std::path::PathBuf::from(cert_file);
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(&dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(
                dir.path().join("images"),
                db,
                vec![ImageRegistry::http("registry.local:5000")],
                None,
            )
            .unwrap();
            let reference: Reference = "registry.local:5000/acme/app:v1".parse().unwrap();

            let mut first_fut = Box::pin(store.client_for(&reference));
            let mut second_fut = Box::pin(store.client_for(&reference));

            let first_poll =
                std::future::poll_fn(|cx| Poll::Ready(first_fut.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "first client_for must be in-flight while the waiter queues on the shared cell"
            );
            let second_poll =
                std::future::poll_fn(|cx| Poll::Ready(second_fut.as_mut().poll(cx))).await;
            assert!(
                second_poll.is_pending(),
                "second client_for must queue behind the first call on the shared cell"
            );

            let first = first_fut.await.expect(
                "first HTTP client_for must return a one-off fallback client while CA is missing",
            );

            let (ca_pem, _) = tls_issued_by_a_private_ca();
            std::fs::write(&cert_path, ca_pem).unwrap();

            let recovered = second_fut
                .await
                .expect("waiting client_for must build a healthy client once CA recovers");
            assert!(
                !Arc::ptr_eq(&first, &recovered),
                "waiter must build a fresh healthy client instead of reusing the fallback client"
            );

            let third = store.client_for(&reference).await.unwrap();
            assert!(
                Arc::ptr_eq(&recovered, &third),
                "subsequent client_for must reuse the waiter's recovered pooled client"
            );
            assert_eq!(store.registry_clients.lock().entries.len(), 1);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("does-not-exist-ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::client_for_http_registry_keeps_recovered_waiter_client_pooled",
                "--nocapture",
            ])
            .env(CHILD_HTTP_WAITER_ENV, &cert_path)
            .env("SSL_CERT_FILE", &cert_path)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated HTTP client_for waiter recovery test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated HTTP client_for waiter recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn client_for_https_registry_keeps_recovered_waiter_client_pooled() {
        use std::future::Future;
        use std::task::Poll;
        use std::time::Duration;
        use tokio::time::timeout;

        const CHILD_HTTPS_WAITER_ENV: &str = "BOXLITE_TEST_CLIENT_FOR_HTTPS_FAILED_WAITER";
        if let Some(cert_file) = std::env::var_os(CHILD_HTTPS_WAITER_ENV) {
            let cert_path = std::path::PathBuf::from(cert_file);
            let dir = tempfile::tempdir().unwrap();
            let store = store_with_tmp(dir.path());
            let reference: Reference = "quay.io/acme/app:v1".parse().unwrap();

            let mut first_fut = Box::pin(store.client_for(&reference));
            let mut second_fut = Box::pin(store.client_for(&reference));

            let first_poll =
                std::future::poll_fn(|cx| Poll::Ready(first_fut.as_mut().poll(cx))).await;
            assert!(
                first_poll.is_pending(),
                "first client_for must be in-flight while the waiter queues on the shared cell"
            );
            let second_poll =
                std::future::poll_fn(|cx| Poll::Ready(second_fut.as_mut().poll(cx))).await;
            assert!(
                second_poll.is_pending(),
                "second client_for must queue behind the first call on the shared cell"
            );

            assert!(
                first_fut.await.is_err(),
                "first HTTPS client_for must fail while SSL_CERT_FILE is unreadable"
            );

            let (ca_pem, _) = tls_issued_by_a_private_ca();
            std::fs::write(&cert_path, ca_pem).unwrap();

            let recovered = second_fut
                .await
                .expect("waiting HTTPS client_for must build a healthy client once CA recovers");
            let third = store.client_for(&reference).await.unwrap();
            assert!(
                Arc::ptr_eq(&recovered, &third),
                "subsequent HTTPS client_for must reuse the waiter's recovered pooled client"
            );
            assert_eq!(store.registry_clients.lock().entries.len(), 1);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("does-not-exist-ca.pem");
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::client_for_https_registry_keeps_recovered_waiter_client_pooled",
                "--nocapture",
            ])
            .env(CHILD_HTTPS_WAITER_ENV, &cert_path)
            .env("SSL_CERT_FILE", &cert_path)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated HTTPS client_for waiter recovery test must finish")
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated HTTPS client_for waiter recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn search_registries_preserves_search_order_and_deduplicates() {
        let registries = search_registries(&[
            ImageRegistry::https("ghcr.io").with_search(true),
            ImageRegistry::https("quay.io"),
            ImageRegistry::http("registry.local:5000").with_search(true),
            ImageRegistry::https("ghcr.io").with_search(true),
        ]);

        assert_eq!(
            registries,
            vec!["ghcr.io".to_string(), "registry.local:5000".to_string()]
        );
    }

    #[test]
    fn validate_image_registries_rejects_invalid_hosts() {
        let invalid = [
            ImageRegistry::https(""),
            ImageRegistry::https("   "),
            ImageRegistry::http("http://registry.local:5000"),
            ImageRegistry::https("registry.local:5000/ns"),
        ];

        for registry in invalid {
            assert!(validate_image_registries(&[registry]).is_err());
        }
    }

    #[test]
    fn validate_image_registries_accepts_host_and_host_port() {
        validate_image_registries(&[
            ImageRegistry::https("docker.io"),
            ImageRegistry::http("registry.local:5000"),
        ])
        .unwrap();
    }

    /// Helper to create a minimal OCI bundle for testing
    fn create_test_oci_bundle(bundle_dir: &Path) -> String {
        use sha2::Digest;

        // Create OCI layout
        std::fs::create_dir_all(bundle_dir.join("blobs/sha256")).unwrap();

        let oci_layout = r#"{"imageLayoutVersion": "1.0.0"}"#;
        std::fs::write(bundle_dir.join("oci-layout"), oci_layout).unwrap();

        // Create a minimal layer tarball with a single file
        let layer_content = create_minimal_tarball();
        let layer_digest = format!(
            "sha256:{}",
            sha2::Sha256::digest(&layer_content)
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>()
        );
        let layer_path = bundle_dir.join("blobs/sha256").join(&layer_digest[7..]);
        std::fs::write(&layer_path, &layer_content).unwrap();

        // Create config
        let config = r#"{
            "architecture": "amd64",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/local/bin:/usr/bin:/bin"],
                "WorkingDir": "/"
            },
            "rootfs": {
                "type": "layers",
                "diff_ids": []
            }
        }"#;
        let config_bytes = config.as_bytes();
        let config_digest = format!(
            "sha256:{}",
            sha2::Sha256::digest(config_bytes)
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>()
        );
        let config_path = bundle_dir.join("blobs/sha256").join(&config_digest[7..]);
        std::fs::write(&config_path, config_bytes).unwrap();

        // Create manifest
        let manifest = format!(
            r#"{{
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {{
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": "{}",
                "size": {}
            }},
            "layers": [
                {{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": "{}",
                    "size": {}
                }}
            ]
        }}"#,
            config_digest,
            config_bytes.len(),
            layer_digest,
            layer_content.len()
        );
        let manifest_bytes = manifest.as_bytes();
        let manifest_digest = format!(
            "sha256:{}",
            sha2::Sha256::digest(manifest_bytes)
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect::<String>()
        );
        let manifest_path = bundle_dir.join("blobs/sha256").join(&manifest_digest[7..]);
        std::fs::write(&manifest_path, manifest_bytes).unwrap();

        // Create index.json
        let index = format!(
            r#"{{
            "schemaVersion": 2,
            "manifests": [
                {{
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": "{}",
                    "size": {}
                }}
            ]
        }}"#,
            manifest_digest,
            manifest_bytes.len()
        );
        std::fs::write(bundle_dir.join("index.json"), index).unwrap();

        layer_digest
    }

    /// Create a minimal tar archive with a single file
    fn create_minimal_tarball() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());

        // Add a simple file
        let content = b"Hello from test layer!";
        let mut header = tar::Header::new_gnu();
        header.set_path("test.txt").unwrap();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &content[..]).unwrap();

        builder.into_inner().unwrap()
    }

    #[tokio::test]
    async fn test_load_from_local_basic() {
        let temp_dir = tempfile::tempdir().unwrap();
        let bundle_dir = temp_dir.path().join("bundle");
        let images_dir = temp_dir.path().join("images");
        let db_path = temp_dir.path().join("test.db");

        // Create test bundle
        let layer_digest = create_test_oci_bundle(&bundle_dir);

        // Create store
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(images_dir.clone(), db, vec![], None).unwrap();

        // Load from local
        let manifest = store.load_from_local(bundle_dir.clone()).await.unwrap();

        // Verify manifest
        assert_eq!(manifest.layers.len(), 1);
        assert_eq!(manifest.layers[0].digest, layer_digest);
        assert!(!manifest.config_digest.is_empty());
        assert!(!manifest.manifest_digest.is_empty());
    }

    /// Removing an image forgets its tag and its digest alias together. If the
    /// database refuses partway, both must stay: losing only the tag leaves the
    /// image listed with no name a caller would pull it by.
    #[tokio::test]
    async fn forget_matching_keeps_every_reference_when_one_cannot_be_removed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store =
            ImageStore::new(temp_dir.path().join("images"), db.clone(), vec![], None).unwrap();
        let tag = "quay.io/acme/app:v1".to_string();
        let manifest = seed_cached_image(&store, &tag).await;
        let alias = format!("quay.io/acme/app@{}", manifest.manifest_digest);
        seed_cached_build(&store, &alias, &manifest.manifest_digest).await;
        store.pull(&tag).await.unwrap();
        store.pull(&alias).await.unwrap();
        // Stands in for a delete the database fails, such as on a full disk.
        // The tag is the older entry, so it is dropped second, after the alias.
        db.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_tag BEFORE DELETE ON image_index \
                 WHEN OLD.reference = '{tag}' BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();

        let error = store
            .forget_matching(|reference| reference == tag || reference == alias)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("refused"), "{error}");
        {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(&tag));
            assert!(inner.verified.contains_key(&alias));
        }
        let mut held: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|(reference, _)| reference)
            .collect();
        held.sort();
        assert_eq!(held, [tag, alias]);
    }

    /// A tag a pull indexes while a remove of its image waits for the index
    /// goes with the remove: what to drop is chosen once the remove holds the
    /// index, not before it starts waiting.
    ///
    /// This guards the locked remove; it cannot replay the old race. Before
    /// the fix a remove never waited for the index at all, so there was no
    /// moment for the test to wedge a pull into.
    #[tokio::test]
    async fn remove_takes_a_tag_indexed_while_it_waited() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let images =
            crate::images::ImageManager::new(temp_dir.path().join("images"), db, vec![], None)
                .unwrap();
        let store = images.store();
        let manifest = seed_cached_image(store, "quay.io/acme/app:v1").await;

        // A pull part-way through indexing holds the write lock.
        let mut pull = store.inner.write().await;
        let mut remove = std::pin::pin!(images.remove("quay.io/acme/app"));
        assert!(futures::poll!(&mut remove).is_pending());
        pull.upsert("quay.io/acme/app:v2", &manifest).unwrap();
        drop(pull);

        remove.await.unwrap();

        let left: Vec<String> = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|(reference, _)| reference)
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn verified_cache_is_invalidated_on_overwrite_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let host = registry_answering(404).await;
        let (store, tag, first) = store_with_cached_image(&dir, &host).await;
        let other_tag = format!("{host}/acme/other:v1");
        seed_cached_image(&store, &other_tag).await;
        store.pull(&other_tag).await.unwrap();

        assert_eq!(
            store.pull(&tag).await.unwrap().manifest_digest,
            first.manifest_digest
        );
        let first_alias = format!("{host}/acme/app@{}", first.manifest_digest);
        store.pull(&first_alias).await.unwrap();
        // A warm hit only needs a read lock, even when another reader holds it.
        {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(&tag));
            assert!(inner.verified.contains_key(&first_alias));
            let mut hit = std::pin::pin!(store.pull(&tag));
            assert!(futures::poll!(&mut hit).is_ready());
        }

        let next_digest = format!("sha256:{}", "f".repeat(64));
        seed_cached_build(&store, &tag, &next_digest).await;
        assert_eq!(store.pull(&tag).await.unwrap().manifest_digest, next_digest);
        assert_eq!(
            store.pull(&first_alias).await.unwrap().manifest_digest,
            first.manifest_digest
        );
        let next_alias = format!("{host}/acme/app@{next_digest}");
        store.pull(&next_alias).await.unwrap();

        assert_eq!(store.forget_matching(|r| r == next_alias).await.unwrap(), 1);
        {
            let inner = store.inner.read().await;
            assert!(!inner.verified.contains_key(&next_alias));
            assert!(!inner.verified.contains_key(&tag));
            assert!(inner.verified.contains_key(&other_tag));
        }
        assert!(store.pull(&next_alias).await.is_err());
        // The tag still exists; serving it must restore the missing alias.
        assert_eq!(store.pull(&tag).await.unwrap().manifest_digest, next_digest);
        assert_eq!(
            store.pull(&next_alias).await.unwrap().manifest_digest,
            next_digest
        );
        assert_eq!(store.forget_matching(|r| r == tag).await.unwrap(), 1);
        assert!(store.pull(&tag).await.is_err());
    }

    /// Build a cache entry the store will actually accept: the manifest, its
    /// config blob (whose bytes have to hash to the digest the manifest names)
    /// and the layer file, plus the index row that points at them.
    async fn seed_cached_image(store: &ImageStore, image_ref: &str) -> ImageManifest {
        seed_cached_build(
            store,
            image_ref,
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0",
        )
        .await
    }

    /// [`seed_cached_image`] with the manifest digest chosen, so two builds of
    /// one ref can sit in the cache side by side.
    pub(crate) async fn seed_cached_build(
        store: &ImageStore,
        image_ref: &str,
        manifest_digest: &str,
    ) -> ImageManifest {
        seed_cached_build_with_layer(store, image_ref, manifest_digest, b"").await
    }

    async fn seed_cached_build_with_layer(
        store: &ImageStore,
        image_ref: &str,
        manifest_digest: &str,
        layer_bytes: &[u8],
    ) -> ImageManifest {
        use sha2::{Digest, Sha256};

        let config_bytes =
            br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(config_bytes)));
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)));
        let layer_size = layer_bytes.len() as i64;
        let manifest_digest = manifest_digest.to_string();

        let storage = store.storage().await;
        for path in [
            storage.config_path(&config_digest),
            storage.layer_tarball_path(&layer_digest),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::write(storage.config_path(&config_digest), config_bytes).unwrap();
        std::fs::write(storage.layer_tarball_path(&layer_digest), layer_bytes).unwrap();

        let oci = oci_client::manifest::OciImageManifest {
            schema_version: 2,
            media_type: Some("application/vnd.oci.image.manifest.v1+json".to_string()),
            config: oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                digest: config_digest.clone(),
                size: config_bytes.len() as i64,
                ..Default::default()
            },
            layers: vec![oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                digest: layer_digest.clone(),
                size: layer_size,
                ..Default::default()
            }],
            ..Default::default()
        };
        storage
            .save_manifest(
                &oci_client::manifest::OciManifest::Image(oci),
                &manifest_digest,
            )
            .unwrap();

        let manifest = ImageManifest {
            manifest_digest,
            layers: vec![LayerInfo {
                digest: layer_digest,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                size: layer_size,
            }],
            config_digest,
            verified_config: None,
            diff_ids: vec![],
        };
        store
            .inner
            .write()
            .await
            .upsert(image_ref, &manifest)
            .unwrap();
        manifest
    }

    /// A registry that answers every request with one status and an empty
    /// body, so a refresh can be shown an answer and a non-answer without a
    /// network. The version probe gets the same status: with no
    /// `WWW-Authenticate` header the client treats it as needing no auth and
    /// goes on to the manifest request, which is the exchange being sorted.
    pub(crate) async fn registry_answering(status: u16) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        host
    }

    /// A registry that answers each path in `routes` and 404s the rest, so a
    /// test can let the first exchanges of a pull through and fail a later one.
    /// Every body is sent with its own digest, as a registry would.
    pub(crate) async fn registry_serving(
        routes: Vec<(String, u16, &'static str, Vec<u8>)>,
    ) -> String {
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let routes = std::sync::Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut req_line = String::new();
                    let _ = BufReader::new(&mut socket).read_line(&mut req_line).await;
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();
                    let (status, content_type, body) = routes
                        .iter()
                        .find(|(route, ..)| route == path)
                        .map(|(_, status, kind, body)| (*status, *kind, body.clone()))
                        .unwrap_or((404, "text/plain", Vec::new()));
                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        host
    }

    /// A registry that sends every request to the token service at `realm`, the
    /// way Docker Hub sends it to auth.docker.io, and refuses it without a token.
    async fn registry_behind_a_token_service(realm: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\n\
             WWW-Authenticate: Bearer realm=\"{realm}\",service=\"registry\"\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        host
    }

    /// The routes of a registry whose `acme/app:v1` is a multi-platform index,
    /// with the platform manifest this host would pick answered by `status`.
    fn index_whose_platform_manifest_answers(
        status: u16,
    ) -> Vec<(String, u16, &'static str, Vec<u8>)> {
        let (os, architecture) = ImageStore::detect_platform();
        let platform = format!("sha256:{}", "a".repeat(64));
        let index = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": platform,
                "size": 100,
                "platform": { "os": os, "architecture": architecture },
            }],
        });
        vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.index.v1+json",
                index.to_string().into_bytes(),
            ),
            (
                format!("/v2/acme/app/manifests/{platform}"),
                status,
                "application/json",
                Vec::new(),
            ),
        ]
    }

    /// A registry that accepts every connection and never answers — the shape of
    /// a stalled registry or a proxy holding the socket open.
    async fn registry_that_stalls() -> String {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    drop(socket);
                });
            }
        });
        host
    }

    /// A store whose one registry is `host`, configured so the pull gets past
    /// the address check and reaches the registry, with `app:v1` cached.
    async fn store_with_cached_image(
        temp_dir: &tempfile::TempDir,
        host: &str,
    ) -> (ImageStore, String, ImageManifest) {
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(host)],
            None,
        )
        .unwrap();
        let image_ref = format!("{host}/acme/app:v1");
        let seeded = seed_cached_image(&store, &image_ref).await;
        (store, image_ref, seeded)
    }

    /// A restart reads its disk's build by the digest it resolved to, whatever
    /// build the tag's entry names, and must find it with no
    /// registry. Recorded through the call a pull makes; the registry refuses
    /// connections, so only the index can answer.
    #[tokio::test]
    async fn a_pull_is_found_again_by_the_digest_it_resolved_to() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        store
            .record_in_index(&reference, &seeded, evict_gen)
            .await
            .unwrap();

        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{}", seeded.manifest_digest))
            .await
            .expect("indexed under its digest, so no registry is needed");
        assert_eq!(by_digest.manifest_digest, seeded.manifest_digest);
    }

    /// A box made before builds were recorded restarts by reading its ref, so a
    /// refresh that brings in a newer build must leave the ref's entry on the
    /// build this host first cached — the one that box's disk was made from.
    #[tokio::test]
    async fn a_newer_build_leaves_the_ref_on_the_first_one_cached() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        store
            .record_in_index(&reference, &newer, evict_gen)
            .await
            .unwrap();

        let by_ref = store
            .pull(&image_ref)
            .await
            .expect("the ref is still cached");
        assert_eq!(by_ref.manifest_digest, first.manifest_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .expect("the newer build is found by its digest");
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn concurrent_refreshes_share_only_the_in_flight_resolution() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = String::new();
                BufReader::new(&mut socket)
                    .read_line(&mut request)
                    .await
                    .unwrap();
                let status = if request.starts_with("GET /v2/acme/app/manifests/v1 ") {
                    // The second round receives an authoritative error instead of falling back.
                    if count.fetch_add(1, Ordering::Relaxed) == 1 {
                        404
                    } else {
                        503
                    }
                } else {
                    200
                };
                let response = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

        let (first, second) = tokio::join!(store.refresh(&image_ref), store.refresh(&image_ref));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(first.unwrap().manifest_digest, seeded.manifest_digest);
        assert_eq!(second.unwrap().manifest_digest, seeded.manifest_digest);

        let (first, second, cached) = tokio::join!(
            store.refresh(&image_ref),
            store.refresh(&image_ref),
            store.pull(&image_ref),
        );
        assert_eq!(cached.unwrap().manifest_digest, seeded.manifest_digest);
        let first = first.unwrap_err();
        let second = second.unwrap_err();
        assert!(matches!(second, BoxliteError::Storage(_)));
        assert_eq!(first.to_string(), second.to_string());
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        let refreshed = store.refresh(&image_ref).await.unwrap();
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
        assert_eq!(requests.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_waiter_retries_when_the_resolution_leader_is_cancelled() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let locked = store.inner.write().await;
        let mut leader = Box::pin(store.pull(&image_ref));
        let mut waiter = Box::pin(store.pull(&image_ref));
        assert!(futures::poll!(&mut leader).is_pending());
        assert!(futures::poll!(&mut waiter).is_pending());
        drop(leader);
        assert!(store.in_flight.lock().is_empty());
        drop(locked);

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("waiter stalled after cancellation")
            .unwrap();
        assert_eq!(result.manifest_digest, seeded.manifest_digest);
    }

    /// Offline is the case the fallback exists for: a host that has the image
    /// must still start it. Port 1 refuses the connection, so the registry
    /// gives no answer at all.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_the_registry_cannot_be_reached() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;

        let refreshed = store
            .refresh(&image_ref)
            .await
            .expect("an unreachable registry must leave the cached image usable");
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
    }

    /// A cache written before digests were indexed holds only the tag. Served
    /// from there while the registry is down, the tag reports a digest that the
    /// next box is pinned to — a curated pin, a catalog hit — and that pull has
    /// to find the build too, with the same registry still silent.
    #[tokio::test]
    async fn a_build_refreshed_from_an_old_cache_is_found_again_by_its_digest() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;

        store
            .refresh(&image_ref)
            .await
            .expect("served from the cache");

        let pinned = store
            .pull(&format!("127.0.0.1:1/acme/app@{}", seeded.manifest_digest))
            .await
            .expect("the build it served must be found by its digest without a registry");
        assert_eq!(pinned.manifest_digest, seeded.manifest_digest);
    }

    #[tokio::test]
    async fn a_build_pulled_from_an_old_cache_is_found_again_by_its_digest() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;

        store.pull(&image_ref).await.expect("served from the cache");

        let pinned = store
            .pull(&format!("127.0.0.1:1/acme/app@{}", seeded.manifest_digest))
            .await
            .expect("the build it served must be found by its digest without a registry");
        assert_eq!(pinned.manifest_digest, seeded.manifest_digest);
    }

    /// Most public images are multi-platform: the tag answers with an index and
    /// the build is a second request. A registry that answers the first and
    /// fails or throttles the second has still said nothing about the build.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_a_platform_manifest_gets_no_answer() {
        for status in [503, 429] {
            let host = registry_serving(index_whose_platform_manifest_answers(status)).await;
            let temp_dir = tempfile::tempdir().unwrap();
            let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

            let refreshed = store
                .refresh(&image_ref)
                .await
                .unwrap_or_else(|e| panic!("status {status} on the platform manifest: {e}"));
            assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
        }
    }

    #[tokio::test]
    async fn a_throttled_platform_manifest_with_nothing_cached_reports_the_rate_limit() {
        let host = registry_serving(index_whose_platform_manifest_answers(429)).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let error = store
            .refresh(&format!("{host}/acme/app:v1"))
            .await
            .expect_err("nothing cached, so a throttled pull cannot succeed");
        assert!(
            matches!(error, BoxliteError::ResourceExhausted(_)),
            "a rate limit must be reported as one, got {error:?}"
        );
    }

    /// Docker Hub hands out tokens from a separate service. When that service
    /// cannot be reached or fails, the registry has said nothing about the
    /// image, and the client would otherwise go on to a 401 that reads as if
    /// the image were private.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_the_token_service_gets_no_answer() {
        let failing = registry_answering(503).await;
        for realm in [
            "http://127.0.0.1:1/token".to_string(),
            format!("http://{failing}/token"),
        ] {
            let host = registry_behind_a_token_service(&realm).await;
            let temp_dir = tempfile::tempdir().unwrap();
            let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

            let refreshed = store
                .refresh(&image_ref)
                .await
                .unwrap_or_else(|e| panic!("token service at {realm}: {e}"));
            assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
        }
    }

    /// A token service that refuses the pull outright — the repository is
    /// private now — has answered, and the cached copy must not stand in for
    /// a build this caller may no longer read. The message names the code, as
    /// a manifest refusal does: it is what tells a refusal from a missing image.
    #[tokio::test]
    async fn refresh_reports_a_refused_token() {
        for (status, code) in [(401, "UNAUTHORIZED"), (403, "DENIED")] {
            let refusal = format!(r#"{{"errors":[{{"code":"{code}","message":"no"}}]}}"#);
            let tokens = registry_serving(vec![(
                "/token".into(),
                status,
                "application/json",
                refusal.into_bytes(),
            )])
            .await;
            let host = registry_behind_a_token_service(&format!("http://{tokens}/token")).await;
            let temp_dir = tempfile::tempdir().unwrap();
            let (store, image_ref, _seeded) = store_with_cached_image(&temp_dir, &host).await;

            let error = store
                .refresh(&image_ref)
                .await
                .expect_err("a refused token is the registry's answer, not a gap");
            assert!(
                !matches!(error, BoxliteError::ResourceExhausted(_))
                    && error
                        .to_string()
                        .contains(&format!("failed to pull a registry token [{code}]: ")),
                "{code}: {error}"
            );
        }
    }

    /// A proxy that answers for the token service with its own error page has
    /// told nothing about the image, even when the page says access is denied.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_a_proxy_answers_for_the_token_service() {
        let tokens = registry_serving(vec![(
            "/token".into(),
            403,
            "text/html",
            b"<html><body>Access denied</body></html>".to_vec(),
        )])
        .await;
        let host = registry_behind_a_token_service(&format!("http://{tokens}/token")).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

        let refreshed = store
            .refresh(&image_ref)
            .await
            .expect("a proxy page is not the registry's answer");
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
    }

    /// Throttling pages are rarely well-formed envelopes, so a rate limit is
    /// read from the code wherever it appears in the body.
    #[tokio::test]
    async fn a_throttled_token_service_with_nothing_cached_reports_the_rate_limit() {
        for (kind, body) in [
            (
                "application/json",
                br#"{"errors":[{"code":"TOOMANYREQUESTS","message":"rate limited"}]}"#.to_vec(),
            ),
            ("text/plain", b"toomanyrequests: slow down".to_vec()),
        ] {
            assert_throttled_token_service_reports_the_rate_limit(kind, body).await;
        }
    }

    async fn assert_throttled_token_service_reports_the_rate_limit(
        kind: &'static str,
        body: Vec<u8>,
    ) {
        let tokens = registry_serving(vec![("/token".into(), 429, kind, body)]).await;
        let host = registry_behind_a_token_service(&format!("http://{tokens}/token")).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let error = store
            .refresh(&format!("{host}/acme/app:v1"))
            .await
            .expect_err("nothing cached, so a throttled pull cannot succeed");
        assert!(
            matches!(error, BoxliteError::ResourceExhausted(_)),
            "a rate limit must be reported as one, got {error:?}"
        );
    }

    /// Docker Hub throttles with a 429 whose body is an error envelope coded
    /// `TOOMANYREQUESTS`, which the client surfaces as a registry error rather
    /// than a bare status. It is still a rate limit.
    #[tokio::test]
    async fn a_rate_limit_envelope_is_reported_as_a_rate_limit() {
        let envelope = br#"{"errors":[{"code":"TOOMANYREQUESTS","message":"You have reached your pull rate limit."}]}"#;
        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                429,
                "application/json",
                envelope.to_vec(),
            ),
        ])
        .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let error = store
            .refresh(&format!("{host}/acme/app:v1"))
            .await
            .expect_err("nothing cached, so a throttled pull cannot succeed");
        assert!(
            matches!(error, BoxliteError::ResourceExhausted(_)),
            "a rate limit must be reported as one, got {error:?}"
        );
    }

    /// The registry's error code survives into the pull's message, where the
    /// control plane reads it. The free-text message beside it is each
    /// registry's own wording; the code is what says the image is gone, or that
    /// this caller may not read it.
    #[tokio::test]
    async fn a_failed_pull_names_the_code_the_registry_answered_with() {
        for (status, body, code) in [
            (
                404,
                r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#,
                "[MANIFEST_UNKNOWN]",
            ),
            (
                404,
                r#"{"errors":[{"code":"NAME_UNKNOWN","message":"repository name not known to registry"}]}"#,
                "[NAME_UNKNOWN]",
            ),
            (
                403,
                r#"{"errors":[{"code":"DENIED","message":"requested access to the resource is denied"}]}"#,
                "[DENIED]",
            ),
            // The client keeps no body for a 401, so the status stands for it.
            (401, "", "[UNAUTHORIZED]"),
        ] {
            let message = manifest_refusal(status, body).await;
            assert!(
                message.contains(&format!("failed to pull manifest {code}: ")),
                "a {status} must name {code}, got {message}"
            );
        }
    }

    /// No envelope, no code. A web server's error page is not the registry
    /// saying the image is unknown, and a code read into a bare status would
    /// report it as gone.
    #[tokio::test]
    async fn a_failed_pull_without_an_error_envelope_names_no_code() {
        let message = manifest_refusal(404, "not found").await;

        assert!(
            message.contains("failed to pull manifest: "),
            "a bare 404 must carry no code, got {message}"
        );
    }

    /// The message a refresh fails with when the registry answers the version
    /// probe and then refuses the manifest with `status` and `body`.
    async fn manifest_refusal(status: u16, body: &'static str) -> String {
        let content_type = if body.starts_with('{') {
            "application/json"
        } else {
            "text/plain"
        };
        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                status,
                content_type,
                body.as_bytes().to_vec(),
            ),
        ])
        .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        store
            .refresh(&format!("{host}/acme/app:v1"))
            .await
            .expect_err("the registry refused the manifest and nothing is cached")
            .to_string()
    }

    /// A tag that moved to a new build is fetched layer by layer. A registry
    /// that fails one of those downloads has not delivered the build, and the
    /// cached one still stands in.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_a_layer_gets_no_answer() {
        layer_failure(false).await;
    }

    #[tokio::test]
    async fn layer_refusal_prevents_fallback_after_an_earlier_503() {
        layer_failure(true).await;
    }

    async fn layer_failure(refusal: bool) {
        let layer = format!("sha256:{}", "b".repeat(64));
        let mut manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": format!("sha256:{}", "c".repeat(64)),
                "size": 2,
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer,
                "size": 10,
            }],
        });
        let denied = format!("sha256:{}", "d".repeat(64));
        if refusal {
            let mut second = manifest["layers"][0].clone();
            second["digest"] = denied.clone().into();
            manifest["layers"].as_array_mut().unwrap().push(second);
        }
        let host = registry_serving(vec![
            (
                format!("/v2/acme/app/blobs/{denied}"),
                401,
                "text/plain",
                Vec::new(),
            ),
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest.to_string().into_bytes(),
            ),
            (
                format!("/v2/acme/app/blobs/{layer}"),
                503,
                "text/plain",
                Vec::new(),
            ),
        ])
        .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

        if refusal {
            let error = store.refresh(&image_ref).await.unwrap_err();
            assert!(error.to_string().contains("401"), "{error}");
            return;
        }
        let refreshed = store
            .refresh(&image_ref)
            .await
            .expect("a layer the registry failed to deliver leaves the cached build usable");
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
    }

    /// A refused address has not been contacted, so the registry has said
    /// nothing either: behind a resolver that answers with a proxy's fake
    /// address, a host that has the image must still start it, as it did when
    /// the cache answered first. Unconfigured, so the address check applies;
    /// with nothing cached the same pull is refused, which
    /// `pull_refuses_an_address_inside_the_deployment` pins.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_the_registry_address_is_refused() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(temp_dir.path().join("images"), db, vec![], None).unwrap();
        let image_ref = "127.0.0.1:1/acme/app:v1";
        let seeded = seed_cached_image(&store, image_ref).await;

        let refreshed = store
            .refresh(image_ref)
            .await
            .expect("a refused address contacts nothing, so the cache still answers");
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
    }

    /// A registry that holds the connection and never answers has not answered
    /// either. The read bound is what turns it into no answer; without one the
    /// refresh would wait on the socket and the box would never start.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_the_registry_stalls() {
        let temp_dir = tempfile::tempdir().unwrap();
        let host = registry_that_stalls().await;
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

        let refreshed = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            store.refresh(&image_ref),
        )
        .await
        .expect("a stalled registry must be given up on, not waited on")
        .expect("a stalled registry must leave the cached image usable");
        assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
    }

    /// A registry that fails on its side or throttles has not said anything
    /// about the image either, so the cached copy is still the best answer.
    #[tokio::test]
    async fn refresh_uses_the_cache_when_the_registry_fails_or_throttles() {
        for status in [503, 500, 429] {
            let temp_dir = tempfile::tempdir().unwrap();
            let host = registry_answering(status).await;
            let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

            let refreshed = store
                .refresh(&image_ref)
                .await
                .unwrap_or_else(|e| panic!("status {status} must fall back to the cache: {e}"));
            assert_eq!(refreshed.manifest_digest, seeded.manifest_digest);
        }
    }

    /// With nothing cached there is nothing to stand in, and a throttled pull
    /// must say so: the caller is told to retry later, as a rate limit, not
    /// that the pull failed. Both calls, since a cached pull that misses goes
    /// to the registry the same way.
    #[tokio::test]
    async fn a_throttled_pull_with_nothing_cached_reports_the_rate_limit() {
        let temp_dir = tempfile::tempdir().unwrap();
        let host = registry_answering(429).await;
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        let image_ref = format!("{host}/acme/app:v1");

        for (call, result) in [
            ("refresh", store.refresh(&image_ref).await),
            ("pull", store.pull(&image_ref).await),
        ] {
            let error = result.expect_err("nothing cached, so a throttled pull cannot succeed");
            assert!(
                matches!(error, BoxliteError::ResourceExhausted(_)),
                "{call}: a rate limit must be reported as one, got {error:?}"
            );
            assert!(error.to_string().contains("retry later"), "{call}: {error}");
        }
    }

    /// The other half, and the reason a refresh asks the registry at all: an
    /// answer — the image is gone, or not this caller's to read — must reach
    /// the caller, not be covered by a build the cache happens to hold. `pull`
    /// on the same store still answers from the cache, which is what shows the
    /// refresh went to the registry first.
    #[tokio::test]
    async fn refresh_reports_what_the_registry_answered() {
        for status in [404, 401] {
            let temp_dir = tempfile::tempdir().unwrap();
            let host = registry_answering(status).await;
            let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

            let cached = store
                .pull(&image_ref)
                .await
                .expect("a complete cache entry answers without a registry");
            assert_eq!(cached.manifest_digest, seeded.manifest_digest);

            store.refresh(&image_ref).await.expect_err(&format!(
                "status {status} is the registry's answer, not a gap"
            ));
        }
    }

    #[tokio::test]
    async fn test_load_from_local_no_blob_import() {
        let temp_dir = tempfile::tempdir().unwrap();
        let bundle_dir = temp_dir.path().join("bundle");
        let images_dir = temp_dir.path().join("images");
        let db_path = temp_dir.path().join("test.db");

        // Create test bundle
        let layer_digest = create_test_oci_bundle(&bundle_dir);

        // Create store
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(images_dir.clone(), db, vec![], None).unwrap();

        // Load from local
        let _manifest = store.load_from_local(bundle_dir.clone()).await.unwrap();

        // Verify blobs were NOT imported to storage
        // (This is the key behavior change - LocalBundleBlobSource reads from bundle)
        let layer_path = images_dir
            .join("layers")
            .join(format!("{}.tar.gz", layer_digest.replace(':', "-")));
        assert!(
            !layer_path.exists(),
            "Layer should NOT be imported to storage"
        );

        // The original bundle should still have the layer
        let bundle_layer_path = bundle_dir
            .join("blobs")
            .join(layer_digest.replace(':', "/"));
        assert!(bundle_layer_path.exists(), "Bundle should still have layer");
    }

    #[tokio::test]
    async fn test_load_from_local_missing_oci_layout() {
        let temp_dir = tempfile::tempdir().unwrap();
        let bundle_dir = temp_dir.path().join("bundle");
        let images_dir = temp_dir.path().join("images");
        let db_path = temp_dir.path().join("test.db");

        // Create incomplete bundle (missing oci-layout)
        std::fs::create_dir_all(&bundle_dir).unwrap();
        std::fs::write(bundle_dir.join("index.json"), "{}").unwrap();

        // Create store
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(images_dir.clone(), db, vec![], None).unwrap();

        // Load should fail
        let result = store.load_from_local(bundle_dir).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("oci-layout"));
    }

    #[tokio::test]
    async fn test_load_from_local_missing_index() {
        let temp_dir = tempfile::tempdir().unwrap();
        let bundle_dir = temp_dir.path().join("bundle");
        let images_dir = temp_dir.path().join("images");
        let db_path = temp_dir.path().join("test.db");

        // Create incomplete bundle (missing index.json)
        std::fs::create_dir_all(&bundle_dir).unwrap();
        std::fs::write(
            bundle_dir.join("oci-layout"),
            r#"{"imageLayoutVersion": "1.0.0"}"#,
        )
        .unwrap();

        // Create store
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(images_dir.clone(), db, vec![], None).unwrap();

        // Load should fail
        let result = store.load_from_local(bundle_dir).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("index.json"));
    }

    // ========================================================================
    // Foreign Layer URL Rejection Tests (Phase 1B)
    // ========================================================================

    #[test]
    fn test_layers_from_image_rejects_nondistributable_media_type() {
        let manifest = ClientOciImageManifest {
            schema_version: 2,
            config: OciDescriptor {
                digest: "sha256:config".into(),
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                size: 100,
                urls: None,
                annotations: None,
            },
            layers: vec![OciDescriptor {
                digest: "sha256:layer1".into(),
                media_type: "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip".into(),
                size: 1000,
                urls: None,
                annotations: None,
            }],
            media_type: None,
            annotations: None,
            artifact_type: None,
            subject: None,
        };

        let result = ImageStore::layers_from_image(&manifest);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("nondistributable"),
            "error should mention nondistributable: {err}"
        );
    }

    #[test]
    fn test_layers_from_image_rejects_foreign_urls() {
        let manifest = ClientOciImageManifest {
            schema_version: 2,
            config: OciDescriptor {
                digest: "sha256:config".into(),
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                size: 100,
                urls: None,
                annotations: None,
            },
            layers: vec![OciDescriptor {
                digest: "sha256:layer1".into(),
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                size: 1000,
                urls: Some(vec!["https://evil.example.com/blob".into()]),
                annotations: None,
            }],
            media_type: None,
            annotations: None,
            artifact_type: None,
            subject: None,
        };

        let result = ImageStore::layers_from_image(&manifest);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("foreign"),
            "error should mention foreign URLs: {err}"
        );
    }

    #[test]
    fn test_layers_from_image_accepts_normal_layers() {
        let manifest = ClientOciImageManifest {
            schema_version: 2,
            config: OciDescriptor {
                digest: "sha256:config".into(),
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                size: 100,
                urls: None,
                annotations: None,
            },
            layers: vec![
                OciDescriptor {
                    digest: "sha256:layer1".into(),
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                    size: 1000,
                    urls: None,
                    annotations: None,
                },
                OciDescriptor {
                    digest: "sha256:layer2".into(),
                    media_type: "application/vnd.docker.image.rootfs.diff.tar.gzip".into(),
                    size: 2000,
                    urls: None,
                    annotations: None,
                },
            ],
            media_type: None,
            annotations: None,
            artifact_type: None,
            subject: None,
        };

        let result = ImageStore::layers_from_image(&manifest).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].digest, "sha256:layer1");
        assert_eq!(result[0].size, 1000);
        assert_eq!(result[1].digest, "sha256:layer2");
        assert_eq!(result[1].size, 2000);
    }

    #[test]
    fn test_layers_from_image_accepts_empty_urls() {
        let manifest = ClientOciImageManifest {
            schema_version: 2,
            config: OciDescriptor {
                digest: "sha256:config".into(),
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                size: 100,
                urls: None,
                annotations: None,
            },
            layers: vec![OciDescriptor {
                digest: "sha256:layer1".into(),
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
                size: 500,
                urls: Some(vec![]), // Empty URLs vec should be OK
                annotations: None,
            }],
            media_type: None,
            annotations: None,
            artifact_type: None,
            subject: None,
        };

        let result = ImageStore::layers_from_image(&manifest).unwrap();
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn test_layers_from_image_rejects_docker_foreign_media_type() {
        let manifest = ClientOciImageManifest {
            schema_version: 2,
            config: OciDescriptor {
                digest: "sha256:config".into(),
                media_type: "application/vnd.oci.image.config.v1+json".into(),
                size: 100,
                urls: None,
                annotations: None,
            },
            layers: vec![OciDescriptor {
                digest: "sha256:layer1".into(),
                media_type: "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip".into(),
                size: 1000,
                urls: None,
                annotations: None,
            }],
            media_type: None,
            annotations: None,
            artifact_type: None,
            subject: None,
        };

        let result = ImageStore::layers_from_image(&manifest);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("foreign") || err.contains("nondistributable"),
            "error should indicate rejection: {err}"
        );
    }

    /// A minimal, valid OCI image config JSON declaring the given diff_ids.
    fn image_config_with_diff_ids(diff_ids: &[&str]) -> String {
        let ids = diff_ids
            .iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"{{
                "architecture": "amd64",
                "os": "linux",
                "rootfs": {{ "type": "layers", "diff_ids": [{ids}] }}
            }}"#
        )
    }

    fn store_with_tmp(temp_dir: &Path) -> ImageStore {
        let db = Database::open(&temp_dir.join("test.db")).unwrap();
        ImageStore::new(temp_dir.join("images"), db, vec![], None).unwrap()
    }

    /// Store `bytes` as a content-addressed config blob and return the digest
    /// they hash to — mirrors how a real (untampered) config is stored, so
    /// `load_diff_ids_from_config`'s digest check passes.
    fn write_config_blob(inner: &ImageStoreInner, bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
        let path = inner.storage.config_path(&digest);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        digest
    }

    // A config blob whose bytes hash to its digest but aren't valid JSON must
    // surface as an error, not an empty diff_ids list. The old code logged at
    // debug and returned Vec::new(), which downstream `verify_diff_ids` would
    // treat as "nothing to verify" — silently disabling DiffID verification for
    // a config we merely failed to parse. With the fix reverted to
    // `return Vec::new()` this returns Ok(empty) and `expect_err` panics.
    #[tokio::test]
    async fn load_diff_ids_from_config_errors_on_unparseable_config() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(temp_dir.path());

        let inner = store.inner.read().await;
        // Honestly-stored bytes (digest matches) that aren't valid JSON, so the
        // failure is the parse step rather than the digest check.
        let config_digest = write_config_blob(&inner, b"{ not valid json");

        let err = store
            .load_diff_ids_from_config(&inner, &config_digest)
            .expect_err("unparseable config must error, not yield empty diff_ids");
        assert!(
            err.to_string().contains("parse"),
            "error should name the parse failure, got: {err}"
        );
    }

    // A config whose on-disk bytes do NOT hash to the requested digest must be
    // rejected — a corrupted/tampered cache blob must not supply DiffIDs.
    // Without the digest check the valid JSON parses fine and returns Ok, so
    // `expect_err` panics.
    #[tokio::test]
    async fn load_diff_ids_from_config_errors_on_digest_mismatch() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(temp_dir.path());
        let wrong_digest =
            "sha256:0000000000000000000000000000000000000000000000000000000000000000";

        let inner = store.inner.read().await;
        // Valid config bytes deliberately stored under a digest they don't hash to.
        let path = inner.storage.config_path(wrong_digest);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            image_config_with_diff_ids(&[
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ]),
        )
        .unwrap();

        let err = store
            .load_diff_ids_from_config(&inner, wrong_digest)
            .expect_err("config whose bytes don't match its digest must be rejected");
        assert!(
            err.to_string().contains("digest mismatch"),
            "error should name the digest mismatch, got: {err}"
        );
    }

    // A missing config blob is likewise a load failure, not "no diff_ids".
    // Reverting the fix makes this return Ok(empty) and `expect_err` panics.
    #[tokio::test]
    async fn load_diff_ids_from_config_errors_on_missing_config() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(temp_dir.path());
        let config_digest =
            "sha256:2222222222222222222222222222222222222222222222222222222222222222";

        let inner = store.inner.read().await;
        let err = store
            .load_diff_ids_from_config(&inner, config_digest)
            .expect_err("missing config must error, not yield empty diff_ids");
        assert!(
            err.to_string().contains("read"),
            "error should name the read failure, got: {err}"
        );
    }

    // The happy path: a valid config's declared diff_ids round-trip back through
    // the digest check + oci_spec parse (the value crosses a real boundary, not
    // built by the test body).
    #[tokio::test]
    async fn load_diff_ids_from_config_returns_declared_diff_ids() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(temp_dir.path());
        let want = [
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ];

        let inner = store.inner.read().await;
        let config_digest = write_config_blob(&inner, image_config_with_diff_ids(&want).as_bytes());

        let got = store
            .load_diff_ids_from_config(&inner, &config_digest)
            .unwrap();
        let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
        assert_eq!(got, want);
    }

    // A config that genuinely declares no DiffIDs parses successfully and yields
    // an empty list — Ok, NOT Err. This is the distinction the fix preserves:
    // "config says none" stays lenient, only "couldn't read/verify/parse" fails.
    #[tokio::test]
    async fn load_diff_ids_from_config_allows_genuinely_empty() {
        let temp_dir = tempfile::tempdir().unwrap();
        let store = store_with_tmp(temp_dir.path());

        let inner = store.inner.read().await;
        let config_digest = write_config_blob(&inner, image_config_with_diff_ids(&[]).as_bytes());

        let got = store
            .load_diff_ids_from_config(&inner, &config_digest)
            .unwrap();
        assert!(
            got.is_empty(),
            "genuinely-empty diff_ids must be Ok, got {got:?}"
        );
    }

    #[tokio::test]
    async fn download_layers_reuses_valid_cache_preserves_shared_cache_on_size_mismatch_and_recovers_truncated()
     {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let layer_bytes = b"valid-shared-layer-tarball-content".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
        let layer_size = layer_bytes.len() as i64;

        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let config_size = config_bytes.len() as i64;

        let make_manifest = |declared_layer_size: i64| {
            serde_json::json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": config_digest,
                    "size": config_size,
                },
                "layers": [{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": layer_digest,
                    "size": declared_layer_size,
                }],
            })
            .to_string()
            .into_bytes()
        };

        let routes: Vec<(String, &'static str, Vec<u8>)> = vec![
            ("/v2/".into(), "application/json", b"{}".to_vec()),
            (
                "/v2/acme/cached/manifests/v1".into(),
                "application/vnd.oci.image.manifest.v1+json",
                make_manifest(layer_size),
            ),
            (
                "/v2/acme/badsize/manifests/v1".into(),
                "application/vnd.oci.image.manifest.v1+json",
                make_manifest(layer_size + 10),
            ),
            (
                "/v2/acme/truncated/manifests/v1".into(),
                "application/vnd.oci.image.manifest.v1+json",
                make_manifest(layer_size),
            ),
        ];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let layer_blob_gets = Arc::new(AtomicUsize::new(0));
        let gets_counter = Arc::clone(&layer_blob_gets);
        let routes = Arc::new(routes);
        let layer_digest_clone = layer_digest.clone();
        let config_digest_clone = config_digest.clone();
        let layer_bytes_clone = layer_bytes.clone();
        let config_bytes_clone = config_bytes.clone();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                let gets_counter = Arc::clone(&gets_counter);
                let layer_digest = layer_digest_clone.clone();
                let config_digest = config_digest_clone.clone();
                let layer_bytes = layer_bytes_clone.clone();
                let config_bytes = config_bytes_clone.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 8192];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&request[..read]).to_string();
                    let mut parts = head.split_whitespace();
                    let method = parts.next().unwrap_or_default();
                    let target = parts.next().unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();

                    let (status, content_type, body) =
                        if let Some((_, kind, body)) = routes.iter().find(|(r, ..)| r == path) {
                            (200, *kind, body.clone())
                        } else if path.ends_with(&format!("/blobs/{config_digest}")) {
                            (200, "application/octet-stream", config_bytes)
                        } else if path.ends_with(&format!("/blobs/{layer_digest}")) {
                            if method == "GET" {
                                gets_counter.fetch_add(1, Ordering::Relaxed);
                            }
                            (200, "application/octet-stream", layer_bytes)
                        } else {
                            (404, "text/plain", Vec::new())
                        };

                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let layer_path = {
            let inner = store.inner.read().await;
            let path = inner.storage.layer_tarball_path(&layer_digest);
            std::fs::write(&path, &layer_bytes).unwrap();
            path
        };

        // 1. Cached layer size matches -> reused with zero blob GETs.
        store.pull(&format!("{host}/acme/cached:v1")).await.unwrap();
        assert_eq!(layer_blob_gets.load(Ordering::Relaxed), 0);

        // 2. Wrong positive descriptor size fails pull, but must NOT delete valid shared cache.
        let err = store
            .pull(&format!("{host}/acme/badsize:v1"))
            .await
            .unwrap_err();
        assert!(matches!(err, BoxliteError::Storage(_)));
        assert_eq!(
            std::fs::read(&layer_path).unwrap(),
            layer_bytes,
            "shared valid layer file must not be deleted on size mismatch"
        );

        // 3. Truncated cached layer is re-downloaded and atomically overwritten.
        let gets_before = layer_blob_gets.load(Ordering::Relaxed);
        std::fs::write(&layer_path, &layer_bytes[..3]).unwrap();
        store
            .pull(&format!("{host}/acme/truncated:v1"))
            .await
            .unwrap();
        assert!(layer_blob_gets.load(Ordering::Relaxed) > gets_before);
        assert_eq!(std::fs::read(&layer_path).unwrap(), layer_bytes);
    }

    #[tokio::test]
    async fn refresh_does_not_fall_back_to_truncated_cached_layer_on_503() {
        let manifest_digest = format!("sha256:{}", "e".repeat(64));
        let layer_bytes = b"valid-layer-payload";
        let layer_digest = {
            use sha2::{Digest, Sha256};
            format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)))
        };
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = {
            use sha2::{Digest, Sha256};
            format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)))
        };
        let oci_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        });

        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                oci_manifest.to_string().into_bytes(),
            ),
            (
                format!("/v2/acme/app/blobs/{layer_digest}"),
                503,
                "text/plain",
                Vec::new(),
            ),
        ])
        .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        let image_ref = format!("{host}/acme/app:v1");

        // Seed valid image in index and storage, then truncate the cached layer.
        let manifest = {
            let inner = store.inner.write().await;
            let storage = &inner.storage;
            for path in [
                storage.config_path(&config_digest),
                storage.layer_tarball_path(&layer_digest),
            ] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            std::fs::write(storage.config_path(&config_digest), &config_bytes).unwrap();
            std::fs::write(storage.layer_tarball_path(&layer_digest), &layer_bytes[..4]).unwrap();
            let oci: oci_client::manifest::OciImageManifest =
                serde_json::from_value(oci_manifest).unwrap();
            storage
                .save_manifest(
                    &oci_client::manifest::OciManifest::Image(oci),
                    &manifest_digest,
                )
                .unwrap();
            ImageManifest {
                manifest_digest: manifest_digest.clone(),
                layers: vec![LayerInfo {
                    digest: layer_digest.clone(),
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                    size: layer_bytes.len() as i64,
                }],
                config_digest: config_digest.clone(),
                verified_config: None,
                diff_ids: vec![layer_digest.clone()],
            }
        };
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &manifest)
            .unwrap();

        let err = store
            .refresh(&image_ref)
            .await
            .expect_err("refresh must not fall back to a truncated cached layer");
        assert!(matches!(err, BoxliteError::Storage(_)));
    }

    #[tokio::test]
    async fn two_waiters_coalesce_into_single_flight_after_leader_cancellation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let manifest_requests = Arc::new(AtomicUsize::new(0));
        let manifest_counter = Arc::clone(&manifest_requests);
        let leader_at_registry = Arc::new(tokio::sync::Notify::new());
        let leader_notify = Arc::clone(&leader_at_registry);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let manifest_counter = Arc::clone(&manifest_counter);
                let leader_notify = Arc::clone(&leader_notify);
                tokio::spawn(async move {
                    let mut request = String::new();
                    BufReader::new(&mut socket)
                        .read_line(&mut request)
                        .await
                        .unwrap();
                    if request.starts_with("GET /v2/acme/app/manifests/v1 ") {
                        let n = manifest_counter.fetch_add(1, Ordering::Relaxed);
                        if n == 0 {
                            leader_notify.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                            return;
                        }
                        let response =
                            "HTTP/1.1 503 Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(response.as_bytes()).await;
                    } else {
                        let response = "HTTP/1.1 200 Status\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                });
            }
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, seeded) = store_with_cached_image(&temp_dir, &host).await;

        let mut leader = Box::pin(store.refresh(&image_ref));
        tokio::select! {
            res = &mut leader => panic!("leader finished unexpectedly: {res:?}"),
            _ = leader_at_registry.notified() => {}
        }

        let mut waiter1 = Box::pin(store.refresh(&image_ref));
        let mut waiter2 = Box::pin(store.refresh(&image_ref));
        assert!(futures::poll!(&mut waiter1).is_pending());
        assert!(futures::poll!(&mut waiter2).is_pending());

        drop(leader);
        assert!(store.in_flight.lock().is_empty());

        let (res1, res2) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(waiter1, waiter2)
        })
        .await
        .expect("waiters must finish after leader cancellation");

        assert_eq!(res1.unwrap().manifest_digest, seeded.manifest_digest);
        assert_eq!(res2.unwrap().manifest_digest, seeded.manifest_digest);
        assert_eq!(
            manifest_requests.load(Ordering::Relaxed),
            2,
            "two waiters must coalesce into a single new flight (1 cancelled + 1 coalesced)"
        );
    }

    #[tokio::test]
    async fn cache_first_pull_after_failed_refresh_verifies_and_recovers_truncated_layer() {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let manifest_digest = format!("sha256:{}", "e".repeat(64));
        let layer_bytes = b"valid-layer-payload-for-recovery";
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let oci_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        });

        let blob_503 = Arc::new(AtomicBool::new(true));
        let blob_503_srv = Arc::clone(&blob_503);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let manifest_body = oci_manifest.to_string().into_bytes();
        let layer_digest_srv = layer_digest.clone();
        let config_digest_srv = config_digest.clone();
        let config_bytes_srv = config_bytes.clone();
        let layer_bytes_srv = layer_bytes.to_vec();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let blob_503 = Arc::clone(&blob_503_srv);
                let manifest_body = manifest_body.clone();
                let layer_digest = layer_digest_srv.clone();
                let config_digest = config_digest_srv.clone();
                let config_bytes = config_bytes_srv.clone();
                let layer_bytes = layer_bytes_srv.clone();
                tokio::spawn(async move {
                    let mut req_line = String::new();
                    let _ = BufReader::new(&mut socket).read_line(&mut req_line).await;
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();

                    let (status, content_type, body) = if path == "/v2/" {
                        (200, "application/json", b"{}".to_vec())
                    } else if path == "/v2/acme/app/manifests/v1" {
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            manifest_body,
                        )
                    } else if path.ends_with(&format!("/blobs/{config_digest}")) {
                        (200, "application/octet-stream", config_bytes)
                    } else if path.ends_with(&format!("/blobs/{layer_digest}")) {
                        if blob_503.load(Ordering::SeqCst) {
                            (503, "text/plain", Vec::new())
                        } else {
                            (200, "application/octet-stream", layer_bytes)
                        }
                    } else {
                        (404, "text/plain", Vec::new())
                    };

                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        let image_ref = format!("{host}/acme/app:v1");

        let (manifest, layer_path) = {
            let inner = store.inner.write().await;
            let storage = &inner.storage;
            let layer_path = storage.layer_tarball_path(&layer_digest);
            for path in [storage.config_path(&config_digest), layer_path.clone()] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            std::fs::write(storage.config_path(&config_digest), &config_bytes).unwrap();
            std::fs::write(&layer_path, &layer_bytes[..4]).unwrap();
            let oci: oci_client::manifest::OciImageManifest =
                serde_json::from_value(oci_manifest).unwrap();
            storage
                .save_manifest(
                    &oci_client::manifest::OciManifest::Image(oci),
                    &manifest_digest,
                )
                .unwrap();
            let manifest = ImageManifest {
                manifest_digest: manifest_digest.clone(),
                layers: vec![LayerInfo {
                    digest: layer_digest.clone(),
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                    size: layer_bytes.len() as i64,
                }],
                config_digest: config_digest.clone(),
                verified_config: None,
                diff_ids: vec![layer_digest.clone()],
            };
            (manifest, layer_path)
        };
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &manifest)
            .unwrap();

        // 1. refresh fails on truncated layer + 503.
        let err = store
            .refresh(&image_ref)
            .await
            .expect_err("refresh must fail on truncated layer + 503");
        assert!(matches!(err, BoxliteError::Storage(_)));

        // 2. While registry still returns 503, cache-first pull must also fail (not serve truncated).
        let err = store.pull(&image_ref).await.expect_err(
            "cache-first pull must not serve truncated cached layer when registry returns 503",
        );
        assert!(matches!(err, BoxliteError::Storage(_)));

        // 3. When registry recovers, cache-first pull re-downloads and atomically replaces the layer.
        blob_503.store(false, Ordering::SeqCst);
        store
            .pull(&image_ref)
            .await
            .expect("cache-first pull must recover truncated layer once registry is healthy");
        assert_eq!(std::fs::read(&layer_path).unwrap(), layer_bytes);
    }

    #[tokio::test]
    async fn cancelling_leader_during_pull_blob_cleans_downloading_file_and_waiter_succeeds() {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let layer_bytes = b"valid-layer-payload-for-cancel-test";
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let oci_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        });
        let manifest_body = oci_manifest.to_string().into_bytes();
        let expected_manifest_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(&manifest_body)));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let layer_gets = Arc::new(AtomicUsize::new(0));
        let layer_gets_srv = Arc::clone(&layer_gets);
        let leader_in_blob_pull = Arc::new(tokio::sync::Notify::new());
        let leader_notify_srv = Arc::clone(&leader_in_blob_pull);
        let layer_digest_srv = layer_digest.clone();
        let config_digest_srv = config_digest.clone();
        let config_bytes_srv = config_bytes.clone();
        let layer_bytes_srv = layer_bytes.to_vec();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let layer_gets = Arc::clone(&layer_gets_srv);
                let leader_notify = Arc::clone(&leader_notify_srv);
                let manifest_body = manifest_body.clone();
                let layer_digest = layer_digest_srv.clone();
                let config_digest = config_digest_srv.clone();
                let config_bytes = config_bytes_srv.clone();
                let layer_bytes = layer_bytes_srv.clone();
                tokio::spawn(async move {
                    let mut req_line = String::new();
                    let _ = BufReader::new(&mut socket).read_line(&mut req_line).await;
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();

                    if path.ends_with(&format!("/blobs/{layer_digest}")) {
                        let attempt = layer_gets.fetch_add(1, Ordering::SeqCst);
                        let digest = hex::encode(Sha256::digest(&layer_bytes));
                        let headers = format!(
                            "HTTP/1.1 200 Status\r\nContent-Type: application/octet-stream\r\n\
                             Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n",
                            layer_bytes.len()
                        );
                        if attempt == 0 {
                            let _ = socket.write_all(headers.as_bytes()).await;
                            let _ = socket.write_all(&layer_bytes[..4]).await;
                            let _ = socket.flush().await;
                            leader_notify.notify_one();
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                            return;
                        }
                        let _ = socket.write_all(headers.as_bytes()).await;
                        let _ = socket.write_all(&layer_bytes).await;
                        return;
                    }

                    let (status, content_type, body) = if path == "/v2/" {
                        (200, "application/json", b"{}".to_vec())
                    } else if path == "/v2/acme/app/manifests/v1" {
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            manifest_body,
                        )
                    } else if path.ends_with(&format!("/blobs/{config_digest}")) {
                        (200, "application/octet-stream", config_bytes)
                    } else {
                        (404, "text/plain", Vec::new())
                    };

                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        let image_ref = format!("{host}/acme/app:v1");
        let layer_path = store.storage().await.layer_tarball_path(&layer_digest);
        let layers_dir = layer_path.parent().unwrap().to_path_buf();

        let mut leader = Box::pin(store.pull(&image_ref));
        tokio::select! {
            res = &mut leader => panic!("leader finished unexpectedly: {res:?}"),
            _ = leader_in_blob_pull.notified() => {}
        }

        let has_downloading = |dir: &std::path::Path| -> bool {
            std::fs::read_dir(dir).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".downloading")
            })
        };
        assert!(
            has_downloading(&layers_dir),
            "stage_layer_download should have created a .downloading file"
        );

        let mut waiter = Box::pin(store.pull(&image_ref));
        assert!(futures::poll!(&mut waiter).is_pending());

        drop(leader);

        assert!(
            !has_downloading(&layers_dir),
            "cancelling leader must clean up .downloading temp file"
        );

        let manifest = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("waiter must finish after leader cancellation")
            .expect("waiter must succeed");
        assert_eq!(manifest.manifest_digest, expected_manifest_digest);
        assert!(!has_downloading(&layers_dir));
        assert_eq!(std::fs::read(&layer_path).unwrap(), layer_bytes);
    }

    #[tokio::test]
    async fn registry_clients_isolate_credentials_across_hosts_stores_and_repositories() {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        const CHILD_ENV: &str = "BOXLITE_TEST_CREDENTIAL_ISOLATION_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            // Isolate proxy settings without changing another test's environment.
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "images::store::tests::registry_clients_isolate_credentials_across_hosts_stores_and_repositories",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .kill_on_drop(true);
            for name in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
            ] {
                command.env_remove(name);
            }
            command
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost");
            let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
                .await
                .expect("isolated credential isolation test must finish")
                .unwrap();
            assert!(
                output.status.success(),
                "isolated credential isolation test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        let make_image = |layer_payload: &[u8]| {
            let layer_bytes = layer_payload.to_vec();
            let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
            let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
            let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
            let manifest_body = serde_json::json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": config_digest,
                    "size": config_bytes.len(),
                },
                "layers": [{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": layer_digest,
                    "size": layer_bytes.len(),
                }],
            })
            .to_string()
            .into_bytes();
            (
                manifest_body,
                config_digest,
                config_bytes,
                layer_digest,
                layer_bytes,
            )
        };

        let (manifest_org_a, cfg_digest_a, cfg_a, layer_digest_a, layer_a) =
            make_image(b"layer-for-org-a-auth-isolation");
        let (manifest_org_b, cfg_digest_b, cfg_b, layer_digest_b, layer_b) =
            make_image(b"layer-for-org-b-auth-isolation");
        let (manifest_host_b, cfg_digest_hb, cfg_hb, layer_digest_hb, layer_hb) =
            make_image(b"layer-for-host-b-auth-isolation");

        // Spawn a proxy-style server that challenges each repository with a bearer
        // realm requiring Basic auth on token exchange and interleaves org-a and org-b:
        // org-a's manifest response waits until org-b has authenticated and minted its
        // token, so org-a's subsequent blob requests prove per-repository TokenCache
        // isolation on the shared host client.
        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_a = listener_a.local_addr().unwrap().to_string();
        let host_a_srv = host_a.clone();
        let (org_b_authed_tx, org_b_authed_rx) = watch::channel(false);
        let org_a_blob_gets = Arc::new(AtomicUsize::new(0));
        let org_b_blob_gets = Arc::new(AtomicUsize::new(0));
        let org_a_blob_gets_srv = Arc::clone(&org_a_blob_gets);
        let org_b_blob_gets_srv = Arc::clone(&org_b_blob_gets);
        let exchanges = Arc::new(AtomicUsize::new(0));
        let issued = exchanges.clone();
        let manifests = Arc::new(AtomicUsize::new(0));
        let served = manifests.clone();
        let rejections = Arc::new(AtomicUsize::new(0));
        let refuse = rejections.clone();

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener_a.accept().await {
                let host_a = host_a_srv.clone();
                let manifest_org_a = manifest_org_a.clone();
                let manifest_org_b = manifest_org_b.clone();
                let cfg_digest_a = cfg_digest_a.clone();
                let cfg_a = cfg_a.clone();
                let layer_digest_a = layer_digest_a.clone();
                let layer_a = layer_a.clone();
                let cfg_digest_b = cfg_digest_b.clone();
                let cfg_b = cfg_b.clone();
                let layer_digest_b = layer_digest_b.clone();
                let layer_b = layer_b.clone();
                let org_b_authed_tx = org_b_authed_tx.clone();
                let mut org_b_authed_rx = org_b_authed_rx.clone();
                let org_a_blob_gets = Arc::clone(&org_a_blob_gets_srv);
                let org_b_blob_gets = Arc::clone(&org_b_blob_gets_srv);
                let issued = issued.clone();
                let served = served.clone();
                let refuse = refuse.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut socket);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut auth_header = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, val)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("authorization")
                        {
                            auth_header = Some(val.trim().to_string());
                        }
                    }

                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));

                    if path == "/token" {
                        issued.fetch_add(1, Ordering::Relaxed);
                        // Only Basic("alice", "secret") may mint a repo-scoped token.
                        if auth_header.as_deref() != Some("Basic YWxpY2U6c2VjcmV0") {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                        let token = if query.contains("org-a%2F") || query.contains("org-a/") {
                            "tok-org-a"
                        } else if query.contains("org-b%2F") || query.contains("org-b/") {
                            "tok-org-b"
                        } else {
                            "tok-other"
                        };
                        let body = format!(r#"{{"token":"{token}"}}"#).into_bytes();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.write_all(&body).await;
                        return;
                    }

                    if path == "/v2/" {
                        let response = format!(
                            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"http://{host_a}/token\",service=\"registry\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }

                    let expected_repo_token = if path.starts_with("/v2/org-a/") {
                        Some("Bearer tok-org-a")
                    } else if path.starts_with("/v2/org-b/") {
                        Some("Bearer tok-org-b")
                    } else {
                        None
                    };
                    if expected_repo_token.is_some()
                        && auth_header.as_deref() != expected_repo_token
                    {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }

                    if path == "/v2/org-a/ghcr.io/team/app/manifests/v1" {
                        served.fetch_add(1, Ordering::Relaxed);
                        let remaining = refuse.load(Ordering::Relaxed);
                        if remaining > 0
                            && refuse
                                .compare_exchange(
                                    remaining,
                                    remaining - 1,
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                )
                                .is_ok()
                        {
                            socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                            return;
                        }
                        let _ = org_b_authed_rx.wait_for(|&authed| authed).await;
                    }

                    let (status, content_type, body) = if path
                        == "/v2/org-a/ghcr.io/team/app/manifests/v1"
                    {
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            manifest_org_a,
                        )
                    } else if path == "/v2/org-b/ghcr.io/team/app/manifests/v1" {
                        // Signal only after org-b has stored and presented its Bearer token.
                        let _ = org_b_authed_tx.send(true);
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            manifest_org_b,
                        )
                    } else if path == format!("/v2/org-a/ghcr.io/team/app/blobs/{cfg_digest_a}") {
                        (200, "application/octet-stream", cfg_a)
                    } else if path == format!("/v2/org-a/ghcr.io/team/app/blobs/{layer_digest_a}") {
                        org_a_blob_gets.fetch_add(1, Ordering::Relaxed);
                        (200, "application/octet-stream", layer_a)
                    } else if path == format!("/v2/org-b/ghcr.io/team/app/blobs/{cfg_digest_b}") {
                        (200, "application/octet-stream", cfg_b)
                    } else if path == format!("/v2/org-b/ghcr.io/team/app/blobs/{layer_digest_b}") {
                        org_b_blob_gets.fetch_add(1, Ordering::Relaxed);
                        (200, "application/octet-stream", layer_b)
                    } else {
                        (404, "text/plain", Vec::new())
                    };
                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        // Second host expecting a distinct Bearer credential directly.
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_b = listener_b.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener_b.accept().await {
                let manifest_body = manifest_host_b.clone();
                let config_bytes = cfg_hb.clone();
                let layer_bytes = layer_hb.clone();
                let config_digest = cfg_digest_hb.clone();
                let layer_digest = layer_digest_hb.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut socket);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let mut auth_header = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, val)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("authorization")
                        {
                            auth_header = Some(val.trim().to_string());
                        }
                    }
                    let expected_bearer = format!("Bearer {}", test_bearer_token());
                    if auth_header.as_deref() != Some(expected_bearer.as_str()) {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();
                    let (status, content_type, body) = if path == "/v2/" {
                        (200, "application/json", b"{}".to_vec())
                    } else if path == "/v2/team/app/manifests/v1" {
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            manifest_body,
                        )
                    } else if path.ends_with(&format!("/blobs/{config_digest}")) {
                        (200, "application/octet-stream", config_bytes)
                    } else if path.ends_with(&format!("/blobs/{layer_digest}")) {
                        (200, "application/octet-stream", layer_bytes)
                    } else {
                        (404, "text/plain", Vec::new())
                    };
                    let digest = hex::encode(Sha256::digest(&body));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });

        let dir1 = tempfile::tempdir().unwrap();
        let store1 = ImageStore::new(
            dir1.path().join("images"),
            Database::open(&dir1.path().join("test.db")).unwrap(),
            vec![
                ImageRegistry::http(&host_a).with_basic_auth("alice", test_registry_password()),
                ImageRegistry::http(&host_b).with_bearer_auth(test_bearer_token()),
            ],
            None,
        )
        .unwrap();

        let ref_a1 = format!("{host_a}/org-a/ghcr.io/team/app:v1");
        let ref_a2 = format!("{host_a}/org-b/ghcr.io/team/app:v1");
        let ref_b = format!("{host_b}/team/app:v1");

        // Same host reuses client while isolating per-repository scoped bearer tokens.
        assert!(Arc::ptr_eq(
            &store1.client_for(&ref_a1.parse().unwrap()).await.unwrap(),
            &store1.client_for(&ref_a2.parse().unwrap()).await.unwrap(),
        ));
        // Different hosts get distinct clients and distinct credentials.
        assert!(!Arc::ptr_eq(
            &store1.client_for(&ref_a1.parse().unwrap()).await.unwrap(),
            &store1.client_for(&ref_b.parse().unwrap()).await.unwrap(),
        ));

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(
                store1.pull(&ref_a1),
                store1.pull(&ref_a2),
                store1.pull(&ref_b)
            )
        })
        .await
        .expect("interleaved multi-repo and multi-host pulls must complete")
        .unwrap();
        assert_eq!(org_a_blob_gets.load(Ordering::Relaxed), 1);
        assert_eq!(org_b_blob_gets.load(Ordering::Relaxed), 1);
        assert_eq!(exchanges.load(Ordering::Relaxed), 2);
        store1.refresh(&ref_a1).await.unwrap();
        assert_eq!(manifests.load(Ordering::Relaxed), 2);
        assert_eq!(exchanges.load(Ordering::Relaxed), 2);
        // A revoked bearer gets one fresh exchange. A second 401 must not
        // return the image already present on disk.
        rejections.store(1, Ordering::Relaxed);
        store1.refresh(&ref_a1).await.unwrap();
        assert_eq!(exchanges.load(Ordering::Relaxed), 3);
        rejections.store(2, Ordering::Relaxed);
        let error = store1.refresh(&ref_a1).await.unwrap_err();
        assert!(error.to_string().contains("UNAUTHORIZED"));
        assert_eq!(exchanges.load(Ordering::Relaxed), 4);
        assert_eq!(manifests.load(Ordering::Relaxed), 6);
        let (client, auth) = store1
            .registry_client(&ref_a1.parse().unwrap())
            .await
            .unwrap();
        auth.lock().deadline = Some(0);
        store1.refresh(&ref_a1).await.unwrap();
        assert_eq!(exchanges.load(Ordering::Relaxed), 5);

        // Multiple tags can reject the same token. They share one exchange,
        // including a late rejection after it completes.
        let generation = auth.lock().generation;
        let reference = ref_a1.parse().unwrap();
        let credentials = registry_auth_for(&host_a, &store1.image_registries);
        let refresh =
            || authenticate_pull(&client, &reference, &credentials, &auth, Some(generation));
        tokio::try_join!(refresh(), refresh(), refresh()).unwrap();
        assert!(refresh().await.unwrap().is_some());
        assert_eq!(exchanges.load(Ordering::Relaxed), 6);

        // A second ImageStore for host_a with wrong credentials does not reuse store1's client.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = ImageStore::new(
            dir2.path().join("images"),
            Database::open(&dir2.path().join("test.db")).unwrap(),
            vec![ImageRegistry::http(&host_a).with_basic_auth(
                "alice",
                String::from_utf8(vec![119, 114, 111, 110, 103]).unwrap(),
            )],
            None,
        )
        .unwrap();
        assert!(!Arc::ptr_eq(
            &store1.client_for(&ref_a1.parse().unwrap()).await.unwrap(),
            &store2.client_for(&ref_a1.parse().unwrap()).await.unwrap(),
        ));
        assert!(store2.pull(&ref_a1).await.is_err());
    }

    #[tokio::test]
    async fn failed_layer_verification_evicts_verified_cache_without_deleting_shared_layer() {
        use sha2::{Digest, Sha256};

        let layer_bytes = b"valid-shared-layer-tarball-content".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
        let layer_size = layer_bytes.len() as i64;
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let config_size = config_bytes.len() as i64;

        let make_manifest = |declared_size: i64| {
            serde_json::json!({
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": config_digest,
                    "size": config_size,
                },
                "layers": [{
                    "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": layer_digest,
                    "size": declared_size,
                }],
            })
            .to_string()
            .into_bytes()
        };

        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/cached/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                make_manifest(layer_size),
            ),
            (
                "/v2/acme/badsize/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                make_manifest(layer_size + 10),
            ),
            (
                format!("/v2/acme/cached/blobs/{config_digest}"),
                200,
                "application/octet-stream",
                config_bytes.clone(),
            ),
            (
                format!("/v2/acme/badsize/blobs/{config_digest}"),
                200,
                "application/octet-stream",
                config_bytes,
            ),
            (
                format!("/v2/acme/cached/blobs/{layer_digest}"),
                200,
                "application/octet-stream",
                layer_bytes.clone(),
            ),
            (
                format!("/v2/acme/badsize/blobs/{layer_digest}"),
                200,
                "application/octet-stream",
                layer_bytes.clone(),
            ),
        ])
        .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let cached_tag = format!("{host}/acme/cached:v1");
        store.pull(&cached_tag).await.unwrap();
        assert!(store.inner.read().await.verified.contains_key(&cached_tag));

        let err = store
            .pull(&format!("{host}/acme/badsize:v1"))
            .await
            .unwrap_err();
        assert!(matches!(err, BoxliteError::Storage(_)));

        // The in-memory entry referencing the layer was evicted, while the valid shared file stays.
        assert!(!store.inner.read().await.verified.contains_key(&cached_tag));
        let layer_path = store.storage().await.layer_tarball_path(&layer_digest);
        assert_eq!(std::fs::read(&layer_path).unwrap(), layer_bytes);

        // Next pull of the valid image re-verifies on disk and repopulates the memory cache.
        store.pull(&cached_tag).await.unwrap();
        assert!(store.inner.read().await.verified.contains_key(&cached_tag));
    }

    #[tokio::test]
    async fn cold_ref_missing_or_corrupt_layer_evicts_warm_sibling_even_on_503() {
        use sha2::{Digest, Sha256};

        let host = registry_answering(503).await;
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let layer_bytes = b"shared-layer-bytes-for-sibling-eviction".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let manifest_digest = format!("sha256:{}", "a".repeat(64));

        let oci = oci_client::manifest::OciImageManifest {
            schema_version: 2,
            media_type: Some("application/vnd.oci.image.manifest.v1+json".to_string()),
            config: oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                digest: config_digest.clone(),
                size: config_bytes.len() as i64,
                ..Default::default()
            },
            layers: vec![oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                digest: layer_digest.clone(),
                size: layer_bytes.len() as i64,
                ..Default::default()
            }],
            ..Default::default()
        };

        let storage = store.storage().await;
        let layer_path = storage.layer_tarball_path(&layer_digest);
        for path in [storage.config_path(&config_digest), layer_path.clone()] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::write(storage.config_path(&config_digest), &config_bytes).unwrap();
        std::fs::write(&layer_path, &layer_bytes).unwrap();
        storage
            .save_manifest(
                &oci_client::manifest::OciManifest::Image(oci),
                &manifest_digest,
            )
            .unwrap();

        let manifest = ImageManifest {
            manifest_digest,
            layers: vec![LayerInfo {
                digest: layer_digest.clone(),
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                size: layer_bytes.len() as i64,
            }],
            config_digest,
            verified_config: None,
            diff_ids: vec![layer_digest],
        };

        let warm_a = format!("{host}/acme/a:v1");
        let cold_b = format!("{host}/acme/b:v1");
        {
            let mut inner = store.inner.write().await;
            inner.upsert(&warm_a, &manifest).unwrap();
            inner.upsert(&cold_b, &manifest).unwrap();
        }

        // Warm `warm_a` into memory while leaving `cold_b` cold on disk.
        store.pull(&warm_a).await.unwrap();
        assert!(store.inner.read().await.verified.contains_key(&warm_a));
        assert!(!store.inner.read().await.verified.contains_key(&cold_b));

        // 1. Corrupt (truncate) the shared layer; pulling `cold_b` hits 503 on manifest
        //    pull, yet must still evict `warm_a` from memory.
        std::fs::write(&layer_path, &layer_bytes[..4]).unwrap();
        assert!(store.pull(&cold_b).await.is_err());
        assert!(!store.inner.read().await.verified.contains_key(&warm_a));
        assert!(store.pull(&warm_a).await.is_err());

        // 2. Restore the layer, re-warm `warm_a`, then remove the layer file;
        //    pulling `cold_b` detects the missing layer and evicts `warm_a`.
        std::fs::write(&layer_path, &layer_bytes).unwrap();
        store.pull(&warm_a).await.unwrap();
        assert!(store.inner.read().await.verified.contains_key(&warm_a));

        std::fs::remove_file(&layer_path).unwrap();
        assert!(store.pull(&cold_b).await.is_err());
        assert!(!store.inner.read().await.verified.contains_key(&warm_a));
        assert!(store.pull(&warm_a).await.is_err());
    }

    #[tokio::test]
    async fn forget_matching_during_layer_verification_prevents_stale_publish_and_alias_resurrection()
     {
        let dir = tempfile::tempdir().unwrap();
        let host = registry_answering(404).await;
        let (store, tag, seeded) = store_with_cached_image(&dir, &host).await;
        let alias = format!("{host}/acme/app@{}", seeded.manifest_digest);

        // Start a cold cache-first pull: first poll reads the disk snapshot, drops the
        // read lock, and suspends inside async `verify_cached_layers`.
        let mut pull = std::pin::pin!(store.pull(&tag));
        assert!(futures::poll!(&mut pull).is_pending());

        // Concurrent `forget_matching` must acquire the write lock without blocking on
        // layer verification and drop the index row before `cached_manifest` publishes.
        let removed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            store.forget_matching(|reference| reference == tag || reference == alias),
        )
        .await
        .expect("forget_matching must not be blocked by layer verification")
        .unwrap();
        assert_eq!(removed, 1);

        // Once verification completes, generation mismatch prevents publishing stale
        // memory entries or resurrecting the digest alias, so the pull falls through to 404.
        assert!(pull.await.is_err());
        assert!(store.list().await.unwrap().is_empty());
        let inner = store.inner.read().await;
        assert!(!inner.verified.contains_key(&tag));
        assert!(!inner.verified.contains_key(&alias));
    }

    #[tokio::test]
    async fn same_digest_refresh_preserves_warm_tag_in_verified_cache() {
        use sha2::{Digest, Sha256};

        let layer_bytes = b"layer-for-same-digest-refresh".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let manifest_body = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        })
        .to_string()
        .into_bytes();

        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest_body,
            ),
            (
                format!("/v2/acme/app/blobs/{config_digest}"),
                200,
                "application/octet-stream",
                config_bytes,
            ),
            (
                format!("/v2/acme/app/blobs/{layer_digest}"),
                200,
                "application/octet-stream",
                layer_bytes,
            ),
        ])
        .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let tag = format!("{host}/acme/app:v1");
        let pulled = store.pull(&tag).await.unwrap();
        let config_before = pulled.verified_config.clone().unwrap();
        assert!(store.inner.read().await.verified.contains_key(&tag));

        // Refreshing the same manifest digest must keep the warm tag hot in memory.
        let refreshed = store.refresh(&tag).await.unwrap();
        assert_eq!(refreshed.manifest_digest, pulled.manifest_digest);
        {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(&tag));
            let mut hit = std::pin::pin!(store.pull(&tag));
            let warm = match futures::poll!(&mut hit) {
                std::task::Poll::Ready(res) => res.unwrap(),
                std::task::Poll::Pending => panic!("warm tag should remain a memory hit"),
            };
            assert!(Arc::ptr_eq(
                &config_before,
                warm.verified_config.as_ref().unwrap()
            ));
        }
    }

    #[tokio::test]
    async fn unrelated_layer_eviction_during_record_in_index_does_not_overwrite_first_tag() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        // First poll loads `first` from disk, drops the read lock, and suspends inside
        // async `verify_cached_layers`.
        assert!(futures::poll!(&mut record).is_pending());

        // Simulate an unrelated layer eviction while `record_in_index` verifies `first`.
        store
            .inner
            .write()
            .await
            .invalidate_verified_for_layer(&format!("sha256:{}", "0".repeat(64)));

        record.await.unwrap();

        // The unrelated eviction triggers a re-check instead of overwriting the valid tag.
        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, first.manifest_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_preserves_warm_tag_after_layer_eviction_when_disk_is_valid() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        // Warm the tag in `inner.verified`.
        assert_eq!(
            store.pull(&image_ref).await.unwrap().manifest_digest,
            first.manifest_digest
        );
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee2";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        // First poll sees `inner.verified[&by_ref]` is warm and yields before acquiring write lock.
        assert!(futures::poll!(&mut record).is_pending());

        // Evict the layer from `inner.verified` while disk files remain intact.
        store
            .inner
            .write()
            .await
            .invalidate_verified_for_layer(&first.layers[0].digest);

        record.await.unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, first.manifest_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_preserves_warm_tag_and_does_not_resurrect_deleted_digest_alias() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let first_alias = format!("127.0.0.1:1/acme/app@{}", first.manifest_digest);
        assert_eq!(
            store.pull(&image_ref).await.unwrap().manifest_digest,
            first.manifest_digest
        );
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee3";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        assert!(futures::poll!(&mut record).is_pending());

        // Delete only A's digest alias, which also invalidates the warm tag in `inner.verified`.
        let removed = store.forget_matching(|r| r == first_alias).await.unwrap();
        assert_eq!(removed, 1);

        record.await.unwrap();

        {
            let inner = store.inner.read().await;
            assert_eq!(
                inner
                    .index
                    .get(&image_ref)
                    .unwrap()
                    .unwrap()
                    .manifest_digest,
                first.manifest_digest
            );
            assert!(
                inner.index.get(&first_alias).unwrap().is_none(),
                "deleted digest alias must not be resurrected in index"
            );
            assert!(
                !inner.verified.contains_key(&first_alias),
                "deleted digest alias must not be resurrected in verified cache"
            );
        }

        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_binds_tag_to_new_build_when_tag_is_deleted_mid_flight() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, _first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        store.pull(&image_ref).await.unwrap();
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee4";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        assert!(futures::poll!(&mut record).is_pending());

        // Delete the tag itself between the read and write locks.
        let removed = store.forget_matching(|r| r == image_ref).await.unwrap();
        assert_eq!(removed, 1);

        record.await.unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_preserves_tag_written_by_concurrent_cold_miss() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(temp_dir.path().join("images"), db, vec![], None).unwrap();
        let image_ref = "127.0.0.1:1/acme/app:v1".to_string();
        let reference: Reference = image_ref.parse().unwrap();

        let first_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0";
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee5";
        let first =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-first", first_digest).await;
        let newer =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-newer", newer_digest).await;

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        // First poll observes cold miss for `image_ref` and yields before acquiring write lock.
        assert!(futures::poll!(&mut record).is_pending());

        // Simulate a concurrent cold pull writing the complete tag row without publishing
        // `verified[tag]` (e.g. because layer eviction bumped `layer_eviction_gen`).
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &first)
            .unwrap();

        record.await.unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, first_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_replaces_tag_when_disk_manifest_is_missing_without_spinning() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee6";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        // Remove A's manifest file on disk while keeping its complete index row.
        let manifest_path = store
            .inner
            .read()
            .await
            .storage
            .manifest_path(&first.manifest_digest);
        std::fs::remove_file(&manifest_path).unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.record_in_index(&reference, &newer, evict_gen),
        )
        .await
        .expect("record_in_index must not spin when disk manifest is missing")
        .unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn registry_clients_lru_evicts_least_recently_used_and_keeps_cloned_clients_valid() {
        let host2 = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let mut store = ImageStore::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host2)],
            None,
        )
        .unwrap();
        store.registry_clients = Mutex::new(RegistryClientCache::new(2));

        let ref1: Reference = "quay.io/acme/app:v1".parse().unwrap();
        let ref2: Reference = format!("{host2}/acme/app:v1").parse().unwrap();
        let ref3: Reference = "ghcr.io/acme/app:v1".parse().unwrap();

        let c1 = store.client_for(&ref1).await.unwrap();
        let c2 = store.client_for(&ref2).await.unwrap();
        // Cache hit on ref1 refreshes host1 as MRU, making host2 LRU.
        let c1_hit = store.client_for(&ref1).await.unwrap();
        assert!(Arc::ptr_eq(&c1, &c1_hit));

        // Inserting host3 evicts host2.
        let _c3 = store.client_for(&ref3).await.unwrap();
        assert_eq!(store.registry_clients.lock().entries.len(), 2);

        // host1 is still cached; host2 was evicted from the cache.
        assert!(Arc::ptr_eq(&c1, &store.client_for(&ref1).await.unwrap()));
        // Evicted Arc<Client> held by a caller remains valid and completes an HTTP round-trip.
        let err = c2
            .pull_manifest_raw(
                &ref2,
                &oci_client::secrets::RegistryAuth::Anonymous,
                &["application/vnd.oci.image.manifest.v1+json"],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                oci_client::errors::OciDistributionError::ImageManifestNotFoundError(_)
                    | oci_client::errors::OciDistributionError::ServerError { code: 404, .. }
            ),
            "expected HTTP 404 / manifest-not-found error, got: {err}"
        );

        let c2_new = store.client_for(&ref2).await.unwrap();
        assert!(!Arc::ptr_eq(&c2, &c2_new));
    }

    #[tokio::test]
    async fn registry_client_cache_removes_uninitialized_cell_on_failure() {
        let mut cache = RegistryClientCache::new(2);
        let cell_a = cache.get_or_insert("a.example.com", "acme/app");
        assert_eq!(cache.entries.len(), 1);

        // Replaced cell must not be removed by an older ptr.
        let stale_cell: RegistryClientCell = Arc::new(OnceCell::new());
        cache.remove_if_uninitialized("a.example.com", stale_cell);
        assert_eq!(cache.entries.len(), 1);

        // Uninitialized matching cell is removed so failed builds do not occupy slots.
        cache.remove_if_uninitialized("a.example.com", cell_a);
        assert_eq!(cache.entries.len(), 0);

        // Initialized cell must be retained.
        let cell_b = cache.get_or_insert("b.example.com", "acme/app");
        let client = oci_client::Client::try_from(oci_client::client::ClientConfig::default())
            .map(Arc::new)
            .unwrap();
        assert!(cell_b.set(client).is_ok());
        cache.remove_if_uninitialized("b.example.com", cell_b);
        assert_eq!(cache.entries.len(), 1);
    }

    #[tokio::test]
    async fn registry_client_cache_keeps_uninitialized_cell_while_waiter_holds_reference() {
        let mut cache = RegistryClientCache::new(2);
        let first = cache.get_or_insert("a.example.com", "acme/app");
        let waiter = cache.get_or_insert("a.example.com", "acme/app");
        assert!(Arc::ptr_eq(&first, &waiter));

        // First caller fails while waiter still holds the shared cell: slot stays pooled.
        cache.remove_if_uninitialized("a.example.com", first);
        assert_eq!(cache.entries.len(), 1);
        assert!(Arc::ptr_eq(
            &waiter,
            &cache.get_or_insert("a.example.com", "acme/app")
        ));

        // Once the last waiter also fails without initializing, the empty slot is reclaimed.
        cache.remove_if_uninitialized("a.example.com", waiter);
        assert_eq!(cache.entries.len(), 0);

        // If the waiter initializes and drops before the first caller cleans up, the slot stays.
        let first_b = cache.get_or_insert("b.example.com", "acme/app");
        let waiter_b = cache.get_or_insert("b.example.com", "acme/app");
        let client = oci_client::Client::try_from(oci_client::client::ClientConfig::default())
            .map(Arc::new)
            .unwrap();
        assert!(waiter_b.set(client).is_ok());
        drop(waiter_b);
        cache.remove_if_uninitialized("b.example.com", first_b);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn registry_client_cache_rotates_cell_when_repository_limit_reached() {
        let mut cache = RegistryClientCache::with_limits(2, 2);

        let c1 = cache.get_or_insert("a.example.com", "acme/repo1");
        let c1_repeat = cache.get_or_insert("a.example.com", "acme/repo1");
        assert!(Arc::ptr_eq(&c1, &c1_repeat));

        let c2 = cache.get_or_insert("a.example.com", "acme/repo2");
        assert!(Arc::ptr_eq(&c1, &c2));
        assert_eq!(cache.entries.len(), 1);

        // Third distinct repository exceeds max_repositories (2), rotating the cell
        // while keeping the host slot.
        let c3 = cache.get_or_insert("a.example.com", "acme/repo3");
        assert!(!Arc::ptr_eq(&c1, &c3));
        assert_eq!(cache.entries.len(), 1);

        // A failure on the old uninitialized cell must not evict the rotated cell.
        cache.remove_if_uninitialized("a.example.com", c1);
        assert_eq!(cache.entries.len(), 1);
        assert!(Arc::ptr_eq(
            &c3,
            &cache.get_or_insert("a.example.com", "acme/repo3")
        ));
    }

    #[tokio::test]
    async fn http_registry_trusts_system_ca_for_https_bearer_token_endpoint() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;

        const CHILD_ENV: &str = "BOXLITE_TEST_HTTP_REGISTRY_HTTPS_TOKEN_CA";
        if let Some(http_host) = std::env::var_os(CHILD_ENV) {
            let http_host = http_host.to_str().unwrap().to_string();
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(&dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(
                dir.path().join("images"),
                db,
                vec![ImageRegistry::http(&http_host)],
                None,
            )
            .unwrap();
            let reference: Reference = format!("{http_host}/acme/app:v1").parse().unwrap();
            let client = store.client_for(&reference).await.unwrap();
            timeout(
                Duration::from_secs(5),
                client.pull_manifest_raw(
                    &reference,
                    &OciRegistryAuth::Anonymous,
                    &["application/vnd.oci.image.manifest.v1+json"],
                ),
            )
            .await
            .expect("pull_manifest_raw must finish")
            .expect(
                "HTTP registry client must trust SSL_CERT_FILE CA for HTTPS bearer token endpoint",
            );
            return;
        }

        let (token_ca, tls) = tls_issued_by_a_private_ca();
        let ca_dir = tempfile::tempdir().unwrap();
        let ca_file = ca_dir.path().join("token-ca.pem");
        std::fs::write(&ca_file, token_ca).unwrap();

        let token_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let token_server = tokio::spawn(async move {
            while let Ok((tcp, _)) = token_listener.accept().await {
                let tls = tls.clone();
                tokio::spawn(async move {
                    let Ok(mut stream) = tls.accept(tcp).await else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n")
                        && stream.read(&mut byte).await.ok() == Some(1)
                    {
                        buf.push(byte[0]);
                    }
                    let body = r#"{"token":"test-bearer-token"}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_host = http_listener.local_addr().unwrap().to_string();
        let authorized_manifest_seen = Arc::new(AtomicBool::new(false));
        let authorized_flag = Arc::clone(&authorized_manifest_seen);
        let http_server = tokio::spawn(async move {
            use sha2::{Digest, Sha256};
            let manifest_body = b"{}";
            let digest = hex::encode(Sha256::digest(manifest_body));
            while let Ok((mut socket, _)) = http_listener.accept().await {
                let authorized_flag = Arc::clone(&authorized_flag);
                let digest = digest.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n")
                        && socket.read(&mut byte).await.ok() == Some(1)
                    {
                        buf.push(byte[0]);
                    }
                    let req = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let request_line = req.lines().next().unwrap_or_default();
                    if request_line.contains("/v2/acme/app/manifests/v1")
                        && req.contains("authorization: bearer test-bearer-token")
                    {
                        authorized_flag.store(true, Ordering::SeqCst);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\nDocker-Content-Digest: sha256:{digest}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.write_all(manifest_body).await;
                    } else {
                        let response = format!(
                            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"https://localhost:{token_port}/token\",service=\"registry\",scope=\"repository:acme/app:pull\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                });
            }
        });

        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::http_registry_trusts_system_ca_for_https_bearer_token_endpoint",
                "--nocapture",
            ])
            .env(CHILD_ENV, &http_host)
            .env("SSL_CERT_FILE", &ca_file)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            command.env_remove(name);
        }
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated HTTP+HTTPS token test must finish")
            .unwrap();
        token_server.abort();
        http_server.abort();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated HTTP+HTTPS token test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            authorized_manifest_seen.load(Ordering::SeqCst),
            "HTTP registry must receive authorized manifest request after HTTPS token exchange"
        );
    }

    #[tokio::test]
    async fn http_registry_refresh_retries_system_ca_after_missing_ssl_cert_file_recovers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;

        const CHILD_HOST_ENV: &str = "BOXLITE_TEST_HTTP_REFRESH_CA_RETRY_HOST";
        const CHILD_CA_SRC_ENV: &str = "BOXLITE_TEST_HTTP_REFRESH_CA_RETRY_SRC";
        if let (Some(http_host), Some(ca_src)) = (
            std::env::var_os(CHILD_HOST_ENV),
            std::env::var_os(CHILD_CA_SRC_ENV),
        ) {
            let http_host = http_host.to_str().unwrap().to_string();
            let ca_dest = std::path::PathBuf::from(std::env::var_os("SSL_CERT_FILE").unwrap());
            assert!(
                !ca_dest.exists(),
                "child must start with missing SSL_CERT_FILE"
            );

            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(&dir.path().join("test.db")).unwrap();
            let store = ImageStore::new(
                dir.path().join("images"),
                db,
                vec![ImageRegistry::http(&http_host)],
                None,
            )
            .unwrap();
            let tag_ref = format!("{http_host}/acme/app:v1");
            let seeded = seed_cached_image(&store, &tag_ref).await;

            // First refresh: SSL_CERT_FILE is missing, so HTTP uses an uncached fallback client
            // without system roots, fails TLS handshake to the private-CA token endpoint, and
            // falls back to the cached image without retaining the degraded client.
            let first = store
                .refresh(&tag_ref)
                .await
                .expect("refresh should fall back to cached image when token TLS handshake fails");
            assert_eq!(first.manifest_digest, seeded.manifest_digest);
            assert!(
                store.registry_clients.lock().entries.is_empty(),
                "fallback HTTP client without system roots must not remain cached"
            );

            // Restore SSL_CERT_FILE and refresh the same host again.
            std::fs::copy(&ca_src, &ca_dest).unwrap();

            // Second refresh must retry loading system roots, trust the private token CA,
            // authenticate, and reach the registry's authoritative 404 instead of falling back
            // to the cached image.
            let err = store
                .refresh(&tag_ref)
                .await
                .expect_err("refresh after restoring SSL_CERT_FILE must reach authoritative 404");
            assert!(
                err.to_string().contains("MANIFEST_UNKNOWN"),
                "expected authoritative MANIFEST_UNKNOWN 404 after CA recovery, got: {err}"
            );
            assert_eq!(
                store.registry_clients.lock().entries.len(),
                1,
                "recovered HTTP client with system roots must be cached"
            );
            let reference: Reference = tag_ref.parse().unwrap();
            let c1 = store.client_for(&reference).await.unwrap();
            let c2 = store.client_for(&reference).await.unwrap();
            assert!(Arc::ptr_eq(&c1, &c2));
            return;
        }

        let (token_ca, tls) = tls_issued_by_a_private_ca();
        let ca_dir = tempfile::tempdir().unwrap();
        let ca_source = ca_dir.path().join("token-ca-source.pem");
        let ca_file = ca_dir.path().join("token-ca.pem");
        std::fs::write(&ca_source, token_ca).unwrap();

        let token_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let token_server = tokio::spawn(async move {
            while let Ok((tcp, _)) = token_listener.accept().await {
                let tls = tls.clone();
                tokio::spawn(async move {
                    let Ok(mut stream) = tls.accept(tcp).await else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n")
                        && stream.read(&mut byte).await.ok() == Some(1)
                    {
                        buf.push(byte[0]);
                    }
                    let body = r#"{"token":"test-bearer-token"}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_host = http_listener.local_addr().unwrap().to_string();
        let authorized_manifest_seen = Arc::new(AtomicBool::new(false));
        let authorized_flag = Arc::clone(&authorized_manifest_seen);
        let http_server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = http_listener.accept().await {
                let authorized_flag = Arc::clone(&authorized_flag);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n")
                        && socket.read(&mut byte).await.ok() == Some(1)
                    {
                        buf.push(byte[0]);
                    }
                    let req = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let request_line = req.lines().next().unwrap_or_default();
                    if request_line.contains("/v2/acme/app/manifests/v1")
                        && req.contains("authorization: bearer test-bearer-token")
                    {
                        authorized_flag.store(true, Ordering::SeqCst);
                        let body = r#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"manifest unknown"}]}"#;
                        let response = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    } else {
                        let response = format!(
                            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"https://localhost:{token_port}/token\",service=\"registry\",scope=\"repository:acme/app:pull\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "images::store::tests::http_registry_refresh_retries_system_ca_after_missing_ssl_cert_file_recovers",
                "--nocapture",
            ])
            .env(CHILD_HOST_ENV, &http_host)
            .env(CHILD_CA_SRC_ENV, &ca_source)
            .env("SSL_CERT_FILE", &ca_file)
            .env_remove("SSL_CERT_DIR")
            .kill_on_drop(true);
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            command.env_remove(name);
        }
        let output = timeout(Duration::from_secs(10), command.output())
            .await
            .expect("isolated HTTP refresh CA retry test must finish")
            .unwrap();
        token_server.abort();
        http_server.abort();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated HTTP refresh CA retry test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            authorized_manifest_seen.load(Ordering::SeqCst),
            "second HTTP refresh must authenticate with recovered CA and reach the manifest endpoint"
        );
    }

    #[tokio::test]
    async fn client_for_rotates_cached_client_after_max_repositories_per_host() {
        let host = registry_answering(404).await;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let ref_0: Reference = format!("{host}/acme/repo-0:v1").parse().unwrap();
        let c0 = store.client_for(&ref_0).await.unwrap();
        for i in 1..64 {
            let ref_i: Reference = format!("{host}/acme/repo-{i}:v1").parse().unwrap();
            let ci = store.client_for(&ref_i).await.unwrap();
            assert!(
                Arc::ptr_eq(&c0, &ci),
                "repositories within limit should reuse the cached client (i={i})"
            );
        }

        // Revisiting an already-seen repository must continue reusing the same client.
        assert!(Arc::ptr_eq(&c0, &store.client_for(&ref_0).await.unwrap()));

        // Accessing the 65th distinct repository must rotate to a fresh client.
        let ref_64: Reference = format!("{host}/acme/repo-64:v1").parse().unwrap();
        let c64 = store.client_for(&ref_64).await.unwrap();
        assert!(
            !Arc::ptr_eq(&c0, &c64),
            "exceeding per-host repository limit must rotate to a new client"
        );
        assert!(Arc::ptr_eq(&c64, &store.client_for(&ref_64).await.unwrap()));

        // Previously held old Arc<Client> remains valid.
        let err = c0
            .pull_manifest_raw(
                &ref_0,
                &OciRegistryAuth::Anonymous,
                &["application/vnd.oci.image.manifest.v1+json"],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                oci_client::errors::OciDistributionError::ImageManifestNotFoundError(_)
                    | oci_client::errors::OciDistributionError::ServerError { code: 404, .. }
            ),
            "expected HTTP 404 / manifest-not-found error, got: {err}"
        );
    }

    #[tokio::test]
    async fn cold_store_refresh_same_digest_shares_config_arc_across_tag_and_digest() {
        use sha2::{Digest, Sha256};

        let layer_bytes = b"layer-for-cold-refresh-arc-sharing".to_vec();
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));
        let manifest_body = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        })
        .to_string()
        .into_bytes();
        let manifest_digest = format!("sha256:{}", hex::encode(Sha256::digest(&manifest_body)));

        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest_body,
            ),
            (
                format!("/v2/acme/app/blobs/{config_digest}"),
                200,
                "application/octet-stream",
                config_bytes,
            ),
            (
                format!("/v2/acme/app/blobs/{layer_digest}"),
                200,
                "application/octet-stream",
                layer_bytes,
            ),
        ])
        .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let images_dir = temp_dir.path().join("images");
        let db_path = temp_dir.path().join("test.db");
        let tag = format!("{host}/acme/app:v1");
        let digest_ref = format!("{host}/acme/app@{manifest_digest}");

        {
            let db = Database::open(&db_path).unwrap();
            let store = ImageStore::new(
                images_dir.clone(),
                db,
                vec![ImageRegistry::http(&host)],
                None,
            )
            .unwrap();
            store.pull(&tag).await.unwrap();
        }

        // Reopen a cold store and refresh the unchanged tag.
        let db = Database::open(&db_path).unwrap();
        let manager = crate::images::ImageManager::new(
            images_dir,
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();
        manager.store().refresh(&tag).await.unwrap();

        let by_tag = manager.pull(&tag).await.unwrap();
        let by_digest = manager.pull(&digest_ref).await.unwrap();
        assert!(Arc::ptr_eq(
            &by_tag.load_config_shared().await.unwrap(),
            &by_digest.load_config_shared().await.unwrap(),
        ));
    }

    #[tokio::test]
    async fn record_in_index_hit_preserves_concurrent_cold_build_c() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, _first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee7";
        let third_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee8";
        let newer =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-newer", newer_digest).await;
        let third =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-third", third_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        // First poll observes Hit(A) on disk and yields before acquiring write lock.
        assert!(futures::poll!(&mut record).is_pending());

        // Simulate a concurrent cold pull replacing A with complete build C in index
        // without publishing `verified[image_ref]`.
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &third)
            .unwrap();

        record.await.unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, third_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_missing_layers_preserves_concurrent_cold_build_c() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee9";
        let third_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeea";
        let newer =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-newer", newer_digest).await;
        let third =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-third", third_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        // Remove A's layer file on disk so `load_cached_from_disk` returns `MissingLayers`.
        let layer_path = store
            .inner
            .read()
            .await
            .storage
            .layer_tarball_path(&first.layers[0].digest);
        std::fs::remove_file(&layer_path).unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        assert!(futures::poll!(&mut record).is_pending());

        // Restore the shared layer file (since `seed_cached_build` uses the same empty layer)
        // and replace A with C in the index while `record_in_index` is yielded.
        std::fs::write(&layer_path, b"").unwrap();
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &third)
            .unwrap();

        record.await.unwrap();

        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, third_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn record_in_index_bad_layer_preserves_concurrent_cold_build_c() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(temp_dir.path().join("images"), db, vec![], None).unwrap();
        let image_ref = "127.0.0.1:1/acme/app:v1".to_string();
        let reference: Reference = image_ref.parse().unwrap();

        let first_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0";
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeb";
        let third_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeec";
        // Give A, B, and C distinct layer blobs so A's corrupted layer stays corrupted throughout.
        let first = seed_cached_build_with_layer(
            &store,
            &image_ref,
            first_digest,
            b"layer-a-valid-content",
        )
        .await;
        let newer = seed_cached_build_with_layer(
            &store,
            "127.0.0.1:1/acme/app:seed-newer",
            newer_digest,
            b"layer-b-valid-content",
        )
        .await;
        let third = seed_cached_build_with_layer(
            &store,
            "127.0.0.1:1/acme/app:seed-third",
            third_digest,
            b"layer-c-valid-content",
        )
        .await;

        // Permanently corrupt A's layer file size so `verify_cached_layers` fails on A.
        let layer_a_path = store
            .inner
            .read()
            .await
            .storage
            .layer_tarball_path(&first.layers[0].digest);
        std::fs::write(&layer_a_path, b"corrupt").unwrap();

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        assert!(futures::poll!(&mut record).is_pending());

        // Replace A with C in the index while `record_in_index` is in flight; A's layer remains bad.
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &third)
            .unwrap();

        record.await.unwrap();

        assert!(
            store.inner.read().await.layer_eviction_gen > evict_gen,
            "bad layer on A must trigger layer eviction before rechecking C"
        );
        let by_ref = store.pull(&image_ref).await.unwrap();
        assert_eq!(by_ref.manifest_digest, third_digest);
        let by_digest = store
            .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
            .await
            .unwrap();
        assert_eq!(by_digest.manifest_digest, newer_digest);
    }

    #[tokio::test]
    async fn cached_manifest_reloads_when_concurrent_cold_build_c_replaces_tag() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, _first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let third_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeed";
        let third =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-third", third_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        let mut cached = std::pin::pin!(store.cached_manifest(&reference, &image_ref));
        assert!(futures::poll!(&mut cached).is_pending());

        // Replace A with complete build C in the index before `cached_manifest` acquires write lock.
        store
            .inner
            .write()
            .await
            .upsert(&image_ref, &third)
            .unwrap();

        let result = cached
            .await
            .unwrap()
            .expect("cached_manifest must reload and return C");
        assert_eq!(result.manifest_digest, third_digest);
    }

    #[tokio::test]
    async fn concurrent_cold_cached_manifest_tag_and_digest_share_config_arc() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, tag_ref_str, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let digest_ref_str = format!("127.0.0.1:1/acme/app@{}", first.manifest_digest);
        store
            .inner
            .write()
            .await
            .upsert(&digest_ref_str, &first)
            .unwrap();
        let tag_ref: Reference = tag_ref_str.parse().unwrap();
        let digest_ref: Reference = digest_ref_str.parse().unwrap();

        // Both cold lookups read and parse config from disk while `inner.verified` is empty,
        // then suspend in `verify_cached_layers` before publishing under the write lock.
        let mut fut_tag = std::pin::pin!(store.cached_manifest(&tag_ref, &tag_ref_str));
        assert!(futures::poll!(&mut fut_tag).is_pending());

        let mut fut_digest = std::pin::pin!(store.cached_manifest(&digest_ref, &digest_ref_str));
        assert!(futures::poll!(&mut fut_digest).is_pending());

        let (m_tag, m_digest) = tokio::join!(fut_tag, fut_digest);
        let m_tag = m_tag.unwrap().unwrap();
        let m_digest = m_digest.unwrap().unwrap();

        assert!(Arc::ptr_eq(
            m_tag.verified_config.as_ref().unwrap(),
            m_digest.verified_config.as_ref().unwrap(),
        ));
    }

    #[tokio::test]
    async fn load_manifest_from_disk_rejects_index_config_digest_mismatch() {
        use sha2::{Digest, Sha256};
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeef";
        let mut newer =
            seed_cached_build(&store, "127.0.0.1:1/acme/app:seed-newer", newer_digest).await;
        let newer_config: ImageConfiguration = serde_json::from_slice(
            br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#,
        )
        .unwrap();
        let newer_config_arc = Arc::new(newer_config);
        newer.verified_config = Some(Arc::clone(&newer_config_arc));
        let reference: Reference = image_ref.parse().unwrap();

        // Write a second valid config blob Y on disk and rewrite A's manifest file to point to Y,
        // while keeping the SQLite index row pointing to A's original config digest X.
        let other_config_bytes =
            br#"{"architecture":"arm64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
        let other_config_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(other_config_bytes)));
        assert_ne!(other_config_digest, first.config_digest);

        let storage = store.storage().await;
        let other_config_path = storage.config_path(&other_config_digest);
        std::fs::create_dir_all(other_config_path.parent().unwrap()).unwrap();
        std::fs::write(&other_config_path, other_config_bytes).unwrap();

        let mismatched_oci = oci_client::manifest::OciImageManifest {
            schema_version: 2,
            media_type: Some("application/vnd.oci.image.manifest.v1+json".to_string()),
            config: oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                digest: other_config_digest,
                size: other_config_bytes.len() as i64,
                ..Default::default()
            },
            layers: vec![oci_client::manifest::OciDescriptor {
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                digest: first.layers[0].digest.clone(),
                size: first.layers[0].size,
                ..Default::default()
            }],
            ..Default::default()
        };
        std::fs::remove_file(storage.manifest_path(&first.manifest_digest)).unwrap();
        storage
            .save_manifest(
                &oci_client::manifest::OciManifest::Image(mismatched_oci),
                &first.manifest_digest,
            )
            .unwrap();

        // Neither `cached_manifest` nor `record_in_index` may spin; both must report Storage error.
        let cached_err = tokio::time::timeout(
            Duration::from_secs(2),
            store.cached_manifest(&reference, &image_ref),
        )
        .await
        .expect("cached_manifest must not spin on index/manifest config_digest mismatch")
        .unwrap_err();
        assert!(
            matches!(cached_err, BoxliteError::Storage(_)),
            "expected Storage error, got: {cached_err}"
        );

        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let record_err = tokio::time::timeout(
            Duration::from_secs(2),
            store.record_in_index(&reference, &newer, evict_gen),
        )
        .await
        .expect("record_in_index must not spin on index/manifest config_digest mismatch")
        .unwrap_err();
        assert!(
            matches!(record_err, BoxliteError::Storage(_)),
            "expected Storage error, got: {record_err}"
        );

        let digest_ref_str = format!("127.0.0.1:1/acme/app@{}", newer.manifest_digest);
        let digest_ref: Reference = digest_ref_str.parse().unwrap();
        let cached_digest = store
            .cached_manifest(&digest_ref, &digest_ref_str)
            .await
            .unwrap()
            .expect("newly pulled digest must remain indexed when old tag disk cache is corrupt");
        assert_eq!(cached_digest.manifest_digest, newer.manifest_digest);
        assert!(Arc::ptr_eq(
            cached_digest.verified_config.as_ref().unwrap(),
            &newer_config_arc,
        ));
    }

    #[tokio::test]
    async fn record_in_index_returns_deduped_config_arc_shared_with_verified_cache() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, tag_ref_str, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let digest_ref_str = format!("127.0.0.1:1/acme/app@{}", first.manifest_digest);

        // Warm `tag_ref_str` in `inner.verified` first.
        let warm_tag = store.pull(&tag_ref_str).await.unwrap();
        let warm_arc = Arc::clone(warm_tag.verified_config.as_ref().unwrap());

        // Simulate a concurrent registry pull by digest that already parsed its own distinct Arc.
        let distinct_arc = Arc::new((**warm_tag.verified_config.as_ref().unwrap()).clone());
        assert!(!Arc::ptr_eq(&warm_arc, &distinct_arc));
        let mut pulled_by_digest = warm_tag.clone();
        pulled_by_digest.verified_config = Some(Arc::clone(&distinct_arc));

        let digest_ref: Reference = digest_ref_str.parse().unwrap();
        let evict_gen = store.inner.read().await.layer_eviction_gen;
        let returned_arc = store
            .record_in_index(&digest_ref, &pulled_by_digest, evict_gen)
            .await
            .unwrap()
            .expect("record_in_index must return the cached config Arc");

        assert!(Arc::ptr_eq(&returned_arc, &warm_arc));
        assert!(!Arc::ptr_eq(&returned_arc, &distinct_arc));

        let cached_digest = store.pull(&digest_ref_str).await.unwrap();
        assert!(Arc::ptr_eq(
            &returned_arc,
            cached_digest.verified_config.as_ref().unwrap(),
        ));
    }

    #[tokio::test]
    async fn verified_manifest_cache_is_bounded_and_evicted_digests_fall_back_to_disk_index() {
        use sha2::{Digest, Sha256};

        let host = "127.0.0.1:1";
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(host)],
            None,
        )
        .unwrap();

        let layer_bytes = b"shared-layer-payload-for-bounded-cache";
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)));
        let config_json = image_config_with_diff_ids(&[&layer_digest]);
        let config_bytes = config_json.as_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(config_bytes)));
        let parsed_config: Arc<ImageConfiguration> =
            Arc::new(serde_json::from_str(&config_json).unwrap());

        let storage = store.storage().await;
        for path in [
            storage.config_path(&config_digest),
            storage.layer_tarball_path(&layer_digest),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::write(storage.config_path(&config_digest), config_bytes).unwrap();
        std::fs::write(storage.layer_tarball_path(&layer_digest), layer_bytes).unwrap();

        let tag_ref = format!("{host}/acme/app:latest");
        let tag_reference: Reference = tag_ref.parse().unwrap();
        let total_revisions = MAX_VERIFIED_MANIFESTS + 7;
        let mut digests = Vec::with_capacity(total_revisions);

        for seq in 0..total_revisions {
            let mut annotations = std::collections::BTreeMap::new();
            annotations.insert("org.boxlite.test.seq".to_string(), seq.to_string());
            let oci = oci_client::manifest::OciImageManifest {
                schema_version: 2,
                media_type: Some("application/vnd.oci.image.manifest.v1+json".to_string()),
                config: oci_client::manifest::OciDescriptor {
                    media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                    digest: config_digest.clone(),
                    size: config_bytes.len() as i64,
                    ..Default::default()
                },
                layers: vec![oci_client::manifest::OciDescriptor {
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                    digest: layer_digest.clone(),
                    size: layer_bytes.len() as i64,
                    ..Default::default()
                }],
                annotations: Some(annotations),
                ..Default::default()
            };
            let manifest_bytes = serde_json::to_vec(&oci).unwrap();
            let manifest_digest =
                format!("sha256:{}", hex::encode(Sha256::digest(&manifest_bytes)));
            storage
                .save_manifest(
                    &oci_client::manifest::OciManifest::Image(oci),
                    &manifest_digest,
                )
                .unwrap();

            let manifest = ImageManifest {
                manifest_digest: manifest_digest.clone(),
                layers: vec![LayerInfo {
                    digest: layer_digest.clone(),
                    media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
                    size: layer_bytes.len() as i64,
                }],
                config_digest: config_digest.clone(),
                verified_config: Some(Arc::clone(&parsed_config)),
                diff_ids: vec![layer_digest.clone()],
            };
            let evict_gen = store.inner.read().await.layer_eviction_gen;
            store
                .record_in_index(&tag_reference, &manifest, evict_gen)
                .await
                .unwrap();
            digests.push(manifest_digest);
        }

        let evicted_digest = &digests[1];
        let evicted_digest_ref = format!("{host}/acme/app@{evicted_digest}");
        {
            let inner = store.inner.read().await;
            assert_eq!(
                inner.verified.len(),
                MAX_VERIFIED_MANIFESTS,
                "verified manifest cache must stay bounded at {MAX_VERIFIED_MANIFESTS}"
            );
            assert!(
                inner.verified.contains_key(&tag_ref),
                "frequently touched tag ref must remain in verified cache"
            );
            assert!(
                !inner.verified.contains_key(&evicted_digest_ref),
                "older digest entry must be evicted from in-memory verified cache"
            );
            assert!(
                inner.index.get(&evicted_digest_ref).unwrap().is_some(),
                "evicted digest must remain in disk index"
            );
        }

        // Host 127.0.0.1:1 has no listener, so pull succeeding proves disk-index reload.
        let pulled_evicted = store.pull(&evicted_digest_ref).await.unwrap();
        assert_eq!(pulled_evicted.manifest_digest, *evicted_digest);

        {
            let inner = store.inner.read().await;
            assert!(
                inner.verified.contains_key(&evicted_digest_ref),
                "disk-index fallback must repopulate verified cache"
            );
            assert_eq!(inner.verified.len(), MAX_VERIFIED_MANIFESTS);
            assert!(inner.verified.contains_key(&tag_ref));
        }

        let pulled_tag = store.pull(&tag_ref).await.unwrap();
        assert_eq!(pulled_tag.manifest_digest, digests[0]);
    }

    #[tokio::test]
    async fn refresh_keeps_first_tag_binding_and_caches_refreshed_digests() {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let layer_bytes = b"shared-layer-payload-for-refresh-cache";
        let layer_digest = format!("sha256:{}", hex::encode(Sha256::digest(layer_bytes)));
        let config_bytes = image_config_with_diff_ids(&[&layer_digest]).into_bytes();
        let config_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_bytes)));

        let manifests: Vec<(String, Vec<u8>)> = (0..3usize)
            .map(|seq| {
                let manifest_json = serde_json::json!({
                    "schemaVersion": 2,
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "config": {
                        "mediaType": "application/vnd.oci.image.config.v1+json",
                        "digest": config_digest,
                        "size": config_bytes.len(),
                    },
                    "layers": [{
                        "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                        "digest": layer_digest,
                        "size": layer_bytes.len(),
                    }],
                    "annotations": {
                        "org.boxlite.test.seq": seq.to_string(),
                    },
                })
                .to_string()
                .into_bytes();
                let manifest_digest =
                    format!("sha256:{}", hex::encode(Sha256::digest(&manifest_json)));
                (manifest_digest, manifest_json)
            })
            .collect();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let manifest_requests = Arc::new(AtomicUsize::new(0));
        let total_requests = Arc::new(AtomicUsize::new(0));

        let manifests_srv = manifests.clone();
        let manifest_requests_srv = Arc::clone(&manifest_requests);
        let total_requests_srv = Arc::clone(&total_requests);
        let config_digest_srv = config_digest.clone();
        let config_bytes_srv = config_bytes.clone();
        let layer_digest_srv = layer_digest.clone();
        let layer_bytes_srv = layer_bytes.to_vec();

        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let manifests = manifests_srv.clone();
                let manifest_requests = Arc::clone(&manifest_requests_srv);
                let total_requests = Arc::clone(&total_requests_srv);
                let config_digest = config_digest_srv.clone();
                let config_bytes = config_bytes_srv.clone();
                let layer_digest = layer_digest_srv.clone();
                let layer_bytes = layer_bytes_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while !buf.ends_with(b"\r\n\r\n")
                        && socket.read(&mut byte).await.ok() == Some(1)
                    {
                        buf.push(byte[0]);
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let req_line = req.lines().next().unwrap_or_default();
                    let target = req_line.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();
                    total_requests.fetch_add(1, Ordering::SeqCst);

                    let (status, content_type, digest_header, body) = if path == "/v2/" {
                        (200, "application/json", None, b"{}".to_vec())
                    } else if path == "/v2/acme/app/manifests/latest" {
                        let idx = manifest_requests.fetch_add(1, Ordering::SeqCst);
                        let (digest, body) = &manifests[idx.min(manifests.len() - 1)];
                        (
                            200,
                            "application/vnd.oci.image.manifest.v1+json",
                            Some(digest.clone()),
                            body.clone(),
                        )
                    } else if path.ends_with(&format!("/blobs/{config_digest}")) {
                        (
                            200,
                            "application/octet-stream",
                            Some(config_digest),
                            config_bytes,
                        )
                    } else if path.ends_with(&format!("/blobs/{layer_digest}")) {
                        (
                            200,
                            "application/octet-stream",
                            Some(layer_digest),
                            layer_bytes,
                        )
                    } else {
                        (404, "text/plain", None, Vec::new())
                    };

                    let computed_digest = digest_header.unwrap_or_else(|| {
                        format!("sha256:{}", hex::encode(Sha256::digest(&body)))
                    });
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\n\
                         Docker-Content-Digest: {computed_digest}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http(&host)],
            None,
        )
        .unwrap();

        let tag_ref = format!("{host}/acme/app:latest");
        for (expected_digest, _) in &manifests {
            let refreshed = store.refresh(&tag_ref).await.unwrap();
            assert_eq!(&refreshed.manifest_digest, expected_digest);
        }

        let requests_before_pull = total_requests.load(Ordering::SeqCst);
        let pulled_tag = store.pull(&tag_ref).await.unwrap();
        assert_eq!(pulled_tag.manifest_digest, manifests[0].0);
        for (digest, _) in &manifests {
            let digest_ref = format!("{host}/acme/app@{digest}");
            let pulled = store.pull(&digest_ref).await.unwrap();
            assert_eq!(&pulled.manifest_digest, digest);
        }
        assert_eq!(
            total_requests.load(Ordering::SeqCst),
            requests_before_pull,
            "warm tag and refreshed digest pulls must not hit the registry"
        );
        server.abort();
    }

    #[test]
    fn verified_manifest_cache_bounds_capacity_touches_and_retains() {
        let make_entry = |digest: &str| VerifiedCachedImage {
            manifest: ImageManifest {
                manifest_digest: digest.to_string(),
                layers: Vec::new(),
                config_digest: format!("sha256:{}", "c".repeat(64)),
                verified_config: None,
                diff_ids: Vec::new(),
            },
            digest_ref: format!("example.com/acme/app@{digest}"),
        };

        let mut cache = VerifiedManifestCache::new(2);
        assert!(cache.is_empty());

        cache.insert("k1".to_string(), make_entry("d1"));
        cache.insert("k2".to_string(), make_entry("d2"));
        assert_eq!(cache.len(), 2);
        assert!(!cache.is_empty());

        // Reinserting k1 refreshes its recency, so inserting k3 evicts k2.
        cache.insert("k1".to_string(), make_entry("d1b"));
        cache.insert("k3".to_string(), make_entry("d3"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("k1").unwrap().manifest.manifest_digest, "d1b");
        assert!(!cache.contains_key("k2"));
        assert!(cache.contains_key("k3"));

        // Touching k1 refreshes its recency, so inserting k4 evicts k3.
        assert!(cache.touch("k1"));
        assert!(!cache.touch("missing"));
        cache.insert("k4".to_string(), make_entry("d4"));
        assert!(cache.contains_key("k1"));
        assert!(!cache.contains_key("k3"));
        assert!(cache.contains_key("k4"));

        // Retain removes entries cleanly.
        cache.retain(|k, _| k == "k4");
        assert_eq!(cache.len(), 1);
        assert!(!cache.contains_key("k1"));
        assert!(cache.contains_key("k4"));
    }

    #[test]
    fn verified_manifest_cache_counts_reads_toward_lru_eviction() {
        let make_entry = |seq: usize| {
            let digest = format!("sha256:{seq:064x}");
            VerifiedCachedImage {
                manifest: ImageManifest {
                    manifest_digest: digest.clone(),
                    layers: Vec::new(),
                    config_digest: format!("sha256:{}", "c".repeat(64)),
                    verified_config: None,
                    diff_ids: Vec::new(),
                },
                digest_ref: format!("example.com/acme/app@{digest}"),
            }
        };

        let mut cache = VerifiedManifestCache::new(MAX_VERIFIED_MANIFESTS);
        for i in 0..MAX_VERIFIED_MANIFESTS {
            cache.insert(format!("k{i}"), make_entry(i));
        }
        assert_eq!(cache.len(), MAX_VERIFIED_MANIFESTS);

        // Read the oldest entry 100 times; read recency must protect it from eviction.
        for _ in 0..100 {
            assert_eq!(
                cache.get("k0").unwrap().manifest.manifest_digest,
                format!("sha256:{:064x}", 0)
            );
        }

        // Inserting one more entry must evict the untouched oldest entry (k1), not k0.
        cache.insert(
            format!("k{MAX_VERIFIED_MANIFESTS}"),
            make_entry(MAX_VERIFIED_MANIFESTS),
        );
        assert_eq!(cache.len(), MAX_VERIFIED_MANIFESTS);
        assert!(
            cache.contains_key("k0"),
            "frequently read oldest entry must survive eviction"
        );
        assert!(
            !cache.contains_key("k1"),
            "least recently used untouched entry must be evicted"
        );
        assert!(cache.contains_key(&format!("k{MAX_VERIFIED_MANIFESTS}")));
    }

    #[tokio::test]
    async fn verified_manifest_cache_pull_reads_keep_oldest_entry_warm_across_eviction() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        let mut refs = Vec::with_capacity(MAX_VERIFIED_MANIFESTS + 1);
        for i in 0..=MAX_VERIFIED_MANIFESTS {
            let digest = format!("sha256:{i:064x}");
            let digest_ref = format!("127.0.0.1:1/acme/app@{digest}");
            seed_cached_build(&store, &digest_ref, &digest).await;
            refs.push(digest_ref);
        }

        // Fill the 128-entry verified cache in insertion order via cache-first pulls.
        for image_ref in &refs[..MAX_VERIFIED_MANIFESTS] {
            store.pull(image_ref).await.unwrap();
        }
        assert_eq!(
            store.inner.read().await.verified.len(),
            MAX_VERIFIED_MANIFESTS
        );

        // Repeatedly read the oldest entry through the read-locked warm path.
        for _ in 0..100 {
            let hit = store.pull(&refs[0]).await.unwrap();
            assert_eq!(hit.manifest_digest, format!("sha256:{:064x}", 0));
        }

        // Pull one more entry to trigger capacity eviction.
        store.pull(&refs[MAX_VERIFIED_MANIFESTS]).await.unwrap();
        {
            let inner = store.inner.read().await;
            assert_eq!(inner.verified.len(), MAX_VERIFIED_MANIFESTS);
            assert!(
                inner.verified.contains_key(&refs[0]),
                "frequently read oldest entry must stay warm in verified cache"
            );
            assert!(
                !inner.verified.contains_key(&refs[1]),
                "untouched older entry must be evicted"
            );
            assert!(inner.verified.contains_key(&refs[MAX_VERIFIED_MANIFESTS]));
        }
    }

    #[tokio::test]
    async fn record_in_index_preserves_warm_tag_after_verified_cache_capacity_eviction() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        let other_digest =
            "sha256:ddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd1";
        let other_digest_ref = format!("127.0.0.1:1/acme/app@{other_digest}");
        let _other = seed_cached_build(&store, &other_digest_ref, other_digest).await;
        let newer_digest =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee4";
        let newer = seed_cached_build(&store, "127.0.0.1:1/acme/app:unused", newer_digest).await;
        let reference: Reference = image_ref.parse().unwrap();

        // Use capacity 1 so a single disk-index warm lookup evicts `image_ref` from `verified`.
        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        assert_eq!(
            store.pull(&image_ref).await.unwrap().manifest_digest,
            first.manifest_digest
        );

        let (gen_before, evict_gen) = {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(&image_ref));
            (inner.generation, inner.layer_eviction_gen)
        };

        let mut record = std::pin::pin!(store.record_in_index(&reference, &newer, evict_gen));
        // First poll sees `inner.verified.contains_key(&by_ref)` and yields before write lock.
        assert!(futures::poll!(&mut record).is_pending());

        // Concurrently pull an already-indexed digest from disk: evicts `image_ref` from
        // `inner.verified` via capacity without incrementing `inner.generation`.
        assert_eq!(
            store.pull(&other_digest_ref).await.unwrap().manifest_digest,
            other_digest
        );
        {
            let inner = store.inner.read().await;
            assert_eq!(
                inner.generation, gen_before,
                "disk-index cache refill must not bump generation"
            );
            assert!(
                !inner.verified.contains_key(&image_ref),
                "capacity eviction must remove the warm tag from in-memory verified cache"
            );
            assert!(inner.verified.contains_key(&other_digest_ref));
        }

        record.await.unwrap();

        {
            let inner = store.inner.read().await;
            assert_eq!(
                inner
                    .index
                    .get(&image_ref)
                    .unwrap()
                    .unwrap()
                    .manifest_digest,
                first.manifest_digest,
                "first cached tag binding in SQLite index must survive capacity eviction during record_in_index"
            );
        }
        assert_eq!(
            store.pull(&image_ref).await.unwrap().manifest_digest,
            first.manifest_digest
        );
        assert_eq!(
            store
                .pull(&format!("127.0.0.1:1/acme/app@{newer_digest}"))
                .await
                .unwrap()
                .manifest_digest,
            newer_digest
        );
    }

    async fn spawn_blob_server(blobs: Vec<(String, Vec<u8>)>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let blobs = Arc::new(blobs);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let blobs = Arc::clone(&blobs);
                tokio::spawn(async move {
                    let mut request = [0u8; 8192];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&request[..read]).to_string();
                    let target = head.split_whitespace().nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();

                    let body = blobs
                        .iter()
                        .find(|(digest, _)| path.ends_with(&format!("/blobs/{digest}")))
                        .map(|(_, data)| data.clone());

                    let (status, payload) = match body {
                        Some(data) => ("200 OK", data),
                        None => ("404 Not Found", b"not found".to_vec()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                });
            }
        });

        host
    }

    #[tokio::test]
    async fn download_layers_missing_digests_without_verified_hits_skips_eviction_and_gen_bumps() {
        use sha2::{Digest, Sha256};

        let temp_dir = tempfile::tempdir().unwrap();
        let (store, image_ref, _first) = store_with_cached_image(&temp_dir, "127.0.0.1:1").await;
        store.pull(&image_ref).await.unwrap();

        let (gen_before, evict_gen_before) = {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(&image_ref));
            (inner.generation, inner.layer_eviction_gen)
        };

        let missing_a = b"missing-layer-a".to_vec();
        let digest_a = format!("sha256:{}", hex::encode(Sha256::digest(&missing_a)));
        let missing_b = b"missing-layer-b".to_vec();
        let digest_b = format!("sha256:{}", hex::encode(Sha256::digest(&missing_b)));
        let host = spawn_blob_server(vec![
            (digest_a.clone(), missing_a.clone()),
            (digest_b.clone(), missing_b.clone()),
        ])
        .await;

        let client = oci_client::Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let reference: Reference = format!("{host}/acme/other:latest").parse().unwrap();
        let layers = vec![
            LayerInfo {
                digest: digest_a,
                size: missing_a.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
            LayerInfo {
                digest: digest_b,
                size: missing_b.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
        ];

        let returned_evict_gen = store
            .download_layers(&client, &reference, &layers)
            .await
            .unwrap();

        let inner = store.inner.read().await;
        assert_eq!(returned_evict_gen, evict_gen_before);
        assert_eq!(inner.generation, gen_before);
        assert_eq!(inner.layer_eviction_gen, evict_gen_before);
        assert!(inner.verified.contains_key(&image_ref));
    }

    #[tokio::test]
    async fn download_layers_missing_digests_evicts_only_affected_verified_entries() {
        use sha2::{Digest, Sha256};

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        let affected_a_bytes = b"affected-layer-a-payload".to_vec();
        let affected_a_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(&affected_a_bytes)));
        let affected_b_bytes = b"affected-layer-b-payload".to_vec();
        let affected_b_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(&affected_b_bytes)));
        let unaffected_bytes = b"unaffected-layer-payload".to_vec();
        let unaffected_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(&unaffected_bytes)));
        let other_missing_bytes = b"other-missing-layer-payload".to_vec();
        let other_missing_digest = format!(
            "sha256:{}",
            hex::encode(Sha256::digest(&other_missing_bytes))
        );

        let affected_a_ref = "127.0.0.1:1/acme/affected-a:v1";
        let affected_b_ref = "127.0.0.1:1/acme/affected-b:v1";
        let unaffected_ref = "127.0.0.1:1/acme/unaffected:v1";
        seed_cached_build_with_layer(
            &store,
            affected_a_ref,
            &format!("sha256:{}", "a".repeat(64)),
            &affected_a_bytes,
        )
        .await;
        seed_cached_build_with_layer(
            &store,
            affected_b_ref,
            &format!("sha256:{}", "c".repeat(64)),
            &affected_b_bytes,
        )
        .await;
        seed_cached_build_with_layer(
            &store,
            unaffected_ref,
            &format!("sha256:{}", "b".repeat(64)),
            &unaffected_bytes,
        )
        .await;

        store.pull(affected_a_ref).await.unwrap();
        store.pull(affected_b_ref).await.unwrap();
        store.pull(unaffected_ref).await.unwrap();

        // Remove both affected layers from disk so `download_layers` treats both as missing.
        let storage = store.storage().await;
        std::fs::remove_file(storage.layer_tarball_path(&affected_a_digest)).unwrap();
        std::fs::remove_file(storage.layer_tarball_path(&affected_b_digest)).unwrap();
        assert!(storage.has_layer(&unaffected_digest));

        let (gen_before, evict_gen_before) = {
            let inner = store.inner.read().await;
            assert!(inner.verified.contains_key(affected_a_ref));
            assert!(inner.verified.contains_key(affected_b_ref));
            assert!(inner.verified.contains_key(unaffected_ref));
            (inner.generation, inner.layer_eviction_gen)
        };

        let host = spawn_blob_server(vec![
            (affected_a_digest.clone(), affected_a_bytes.clone()),
            (affected_b_digest.clone(), affected_b_bytes.clone()),
            (other_missing_digest.clone(), other_missing_bytes.clone()),
        ])
        .await;
        let client = oci_client::Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let reference: Reference = format!("{host}/acme/recheck:latest").parse().unwrap();
        let layers = vec![
            LayerInfo {
                digest: affected_a_digest,
                size: affected_a_bytes.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
            LayerInfo {
                digest: affected_b_digest,
                size: affected_b_bytes.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
            LayerInfo {
                digest: other_missing_digest,
                size: other_missing_bytes.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
        ];

        let returned_evict_gen = store
            .download_layers(&client, &reference, &layers)
            .await
            .unwrap();

        let inner = store.inner.read().await;
        // Multiple missing layers referencing cached manifests perform a single batched eviction (+1).
        assert_eq!(returned_evict_gen, evict_gen_before + 1);
        assert_eq!(inner.generation, gen_before + 1);
        assert_eq!(inner.layer_eviction_gen, evict_gen_before + 1);
        assert!(!inner.verified.contains_key(affected_a_ref));
        assert!(!inner.verified.contains_key(affected_b_ref));
        assert!(inner.verified.contains_key(unaffected_ref));
    }

    #[tokio::test]
    async fn download_layers_singleton_missing_digest_matches_multi_layer_behavior() {
        use sha2::{Digest, Sha256};

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        let affected_bytes = b"singleton-affected-layer-payload".to_vec();
        let affected_digest = format!("sha256:{}", hex::encode(Sha256::digest(&affected_bytes)));
        let unaffected_bytes = b"singleton-unaffected-layer-payload".to_vec();
        let unaffected_digest =
            format!("sha256:{}", hex::encode(Sha256::digest(&unaffected_bytes)));
        let miss_bytes = b"singleton-unreferenced-missing-layer".to_vec();
        let miss_digest = format!("sha256:{}", hex::encode(Sha256::digest(&miss_bytes)));

        let affected_ref = "127.0.0.1:1/acme/singleton-affected:v1";
        let unaffected_ref = "127.0.0.1:1/acme/singleton-unaffected:v1";
        seed_cached_build_with_layer(
            &store,
            affected_ref,
            &format!("sha256:{}", "d".repeat(64)),
            &affected_bytes,
        )
        .await;
        seed_cached_build_with_layer(
            &store,
            unaffected_ref,
            &format!("sha256:{}", "e".repeat(64)),
            &unaffected_bytes,
        )
        .await;

        store.pull(affected_ref).await.unwrap();
        store.pull(unaffected_ref).await.unwrap();

        let host = spawn_blob_server(vec![
            (miss_digest.clone(), miss_bytes.clone()),
            (affected_digest.clone(), affected_bytes.clone()),
        ])
        .await;
        let client = oci_client::Client::new(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let reference: Reference = format!("{host}/acme/singleton:latest").parse().unwrap();

        // 1. Unreferenced singleton missing layer (and duplicate same digest):
        //    must not bump generation/layer_eviction_gen or evict any entry.
        let (gen_before_miss, evict_gen_before_miss) = {
            let inner = store.inner.read().await;
            (inner.generation, inner.layer_eviction_gen)
        };
        let miss_layers = vec![
            LayerInfo {
                digest: miss_digest.clone(),
                size: miss_bytes.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
            LayerInfo {
                digest: miss_digest,
                size: miss_bytes.len() as i64,
                media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
            },
        ];
        let returned_miss_gen = store
            .download_layers(&client, &reference, &miss_layers)
            .await
            .unwrap();
        {
            let inner = store.inner.read().await;
            assert_eq!(returned_miss_gen, evict_gen_before_miss);
            assert_eq!(inner.generation, gen_before_miss);
            assert_eq!(inner.layer_eviction_gen, evict_gen_before_miss);
            assert!(inner.verified.contains_key(affected_ref));
            assert!(inner.verified.contains_key(unaffected_ref));
        }

        // 2. Referenced singleton missing layer:
        //    must evict only affected entry, preserve unaffected entry, and bump both gens by +1.
        let storage = store.storage().await;
        std::fs::remove_file(storage.layer_tarball_path(&affected_digest)).unwrap();
        assert!(storage.has_layer(&unaffected_digest));

        let (gen_before_hit, evict_gen_before_hit) = {
            let inner = store.inner.read().await;
            (inner.generation, inner.layer_eviction_gen)
        };
        let hit_layers = vec![LayerInfo {
            digest: affected_digest,
            size: affected_bytes.len() as i64,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".to_string(),
        }];
        let returned_hit_gen = store
            .download_layers(&client, &reference, &hit_layers)
            .await
            .unwrap();
        let inner = store.inner.read().await;
        assert_eq!(returned_hit_gen, evict_gen_before_hit + 1);
        assert_eq!(inner.generation, gen_before_hit + 1);
        assert_eq!(inner.layer_eviction_gen, evict_gen_before_hit + 1);
        assert!(!inner.verified.contains_key(affected_ref));
        assert!(inner.verified.contains_key(unaffected_ref));
    }

    #[tokio::test]
    async fn has_and_invalidate_verified_for_layers_singleton_matches_multi_layer_behavior() {
        use sha2::{Digest, Sha256};

        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        let layer_a = b"layer-a-direct-helper-test".to_vec();
        let digest_a = format!("sha256:{}", hex::encode(Sha256::digest(&layer_a)));
        let layer_b = b"layer-b-direct-helper-test".to_vec();
        let digest_b = format!("sha256:{}", hex::encode(Sha256::digest(&layer_b)));
        let layer_c = b"layer-c-direct-helper-test".to_vec();
        let missing_digest = format!("sha256:{}", "f".repeat(64));

        let ref_a = "127.0.0.1:1/acme/helper-a:v1";
        let ref_b = "127.0.0.1:1/acme/helper-b:v1";
        let ref_c = "127.0.0.1:1/acme/helper-c:v1";
        seed_cached_build_with_layer(
            &store,
            ref_a,
            &format!("sha256:{}", "1".repeat(64)),
            &layer_a,
        )
        .await;
        seed_cached_build_with_layer(
            &store,
            ref_b,
            &format!("sha256:{}", "2".repeat(64)),
            &layer_b,
        )
        .await;
        seed_cached_build_with_layer(
            &store,
            ref_c,
            &format!("sha256:{}", "3".repeat(64)),
            &layer_c,
        )
        .await;

        store.pull(ref_a).await.unwrap();
        store.pull(ref_b).await.unwrap();
        store.pull(ref_c).await.unwrap();

        let mut inner = store.inner.write().await;
        let single_miss: HashSet<&str> = HashSet::from([missing_digest.as_str()]);
        let multi_miss: HashSet<&str> = HashSet::from([missing_digest.as_str(), "sha256:0000"]);
        assert!(!inner.has_verified_for_any_layer(&single_miss));
        assert!(!inner.has_verified_for_any_layer(&multi_miss));

        let single_hit: HashSet<&str> = HashSet::from([digest_a.as_str()]);
        let multi_hit: HashSet<&str> = HashSet::from([digest_b.as_str(), missing_digest.as_str()]);
        assert!(inner.has_verified_for_any_layer(&single_hit));
        assert!(inner.has_verified_for_any_layer(&multi_hit));

        let (gen0, evict0) = (inner.generation, inner.layer_eviction_gen);
        inner.invalidate_verified_for_layers(&single_hit);
        assert_eq!(inner.generation, gen0 + 1);
        assert_eq!(inner.layer_eviction_gen, evict0 + 1);
        assert!(!inner.verified.contains_key(ref_a));
        assert!(inner.verified.contains_key(ref_b));
        assert!(inner.verified.contains_key(ref_c));

        inner.invalidate_verified_for_layers(&multi_hit);
        assert_eq!(inner.generation, gen0 + 2);
        assert_eq!(inner.layer_eviction_gen, evict0 + 2);
        assert!(!inner.verified.contains_key(ref_b));
        assert!(inner.verified.contains_key(ref_c));
    }

    #[tokio::test]
    async fn refresh_repairs_corrupted_digest_row_layers_json_across_store_instances() {
        use sha2::{Digest, Sha256};

        // Scenario (a): same-digest refresh across store instances repairs damaged digest row.
        let layer_a = b"layer-for-corrupt-digest-repair-a".to_vec();
        let layer_a_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_a)));
        let config_a = image_config_with_diff_ids(&[&layer_a_digest]).into_bytes();
        let config_a_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_a)));
        let manifest_a_body = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_a_digest,
                "size": config_a.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_a_digest,
                "size": layer_a.len(),
            }],
        })
        .to_string()
        .into_bytes();

        let host_a = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest_a_body,
            ),
            (
                format!("/v2/acme/app/blobs/{config_a_digest}"),
                200,
                "application/octet-stream",
                config_a,
            ),
            (
                format!("/v2/acme/app/blobs/{layer_a_digest}"),
                200,
                "application/octet-stream",
                layer_a,
            ),
        ])
        .await;

        let temp_a = tempfile::tempdir().unwrap();
        let db_path_a = temp_a.path().join("test.db");
        let images_dir_a = temp_a.path().join("images");
        let tag_a = format!("{host_a}/acme/app:v1");
        let tag_a_ref: Reference = tag_a.parse().unwrap();

        let digest_a_ref = {
            let store1 = ImageStore::new(
                images_dir_a.clone(),
                Database::open(&db_path_a).unwrap(),
                vec![ImageRegistry::http(&host_a)],
                None,
            )
            .unwrap();
            let pulled = store1.pull(&tag_a).await.unwrap();
            digest_key(&tag_a_ref, &pulled)
        };

        // Corrupt only the digest row's stored layer list between store instances.
        {
            let conn = rusqlite::Connection::open(&db_path_a).unwrap();
            let updated = conn
                .execute(
                    "UPDATE image_index SET layers = 'not-json' WHERE reference = ?1",
                    rusqlite::params![&digest_a_ref],
                )
                .unwrap();
            assert_eq!(updated, 1);
        }

        let store2 = ImageStore::new(
            images_dir_a,
            Database::open(&db_path_a).unwrap(),
            vec![ImageRegistry::http(&host_a)],
            None,
        )
        .unwrap();
        assert!(store2.inner.read().await.index.get(&digest_a_ref).is_err());

        let refreshed_a = store2.refresh(&tag_a).await.unwrap();
        assert_eq!(digest_key(&tag_a_ref, &refreshed_a), digest_a_ref);
        let repaired_row = store2
            .inner
            .read()
            .await
            .index
            .get(&digest_a_ref)
            .unwrap()
            .expect("digest row must be repaired on first refresh");
        assert_eq!(repaired_row.layers, vec![layer_a_digest.clone()]);

        // Scenario (b): tag moved to new build B while old digest row A has corrupted layers JSON.
        let layer_b = b"layer-for-corrupt-digest-repair-b".to_vec();
        let layer_b_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_b)));
        let config_b = image_config_with_diff_ids(&[&layer_b_digest]).into_bytes();
        let config_b_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_b)));
        let manifest_b_body = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_b_digest,
                "size": config_b.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_b_digest,
                "size": layer_b.len(),
            }],
        })
        .to_string()
        .into_bytes();

        let host_b = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest_b_body,
            ),
            (
                format!("/v2/acme/app/blobs/{config_b_digest}"),
                200,
                "application/octet-stream",
                config_b,
            ),
            (
                format!("/v2/acme/app/blobs/{layer_b_digest}"),
                200,
                "application/octet-stream",
                layer_b,
            ),
        ])
        .await;

        let temp_b = tempfile::tempdir().unwrap();
        let db_path_b = temp_b.path().join("test.db");
        let images_dir_b = temp_b.path().join("images");
        let tag_b = format!("{host_b}/acme/app:v1");
        let tag_b_ref: Reference = tag_b.parse().unwrap();

        let old_digest_ref = {
            let store1 = ImageStore::new(
                images_dir_b.clone(),
                Database::open(&db_path_b).unwrap(),
                vec![ImageRegistry::http(&host_b)],
                None,
            )
            .unwrap();
            let old_manifest =
                seed_cached_build(&store1, &tag_b, &format!("sha256:{}", "1".repeat(64))).await;
            let old_digest_ref = digest_key(&tag_b_ref, &old_manifest);
            store1
                .inner
                .write()
                .await
                .upsert(&old_digest_ref, &old_manifest)
                .unwrap();
            old_digest_ref
        };

        {
            let conn = rusqlite::Connection::open(&db_path_b).unwrap();
            let updated = conn
                .execute(
                    "UPDATE image_index SET layers = '{bad' WHERE reference = ?1",
                    rusqlite::params![&old_digest_ref],
                )
                .unwrap();
            assert_eq!(updated, 1);
        }

        let store2_b = ImageStore::new(
            images_dir_b,
            Database::open(&db_path_b).unwrap(),
            vec![ImageRegistry::http(&host_b)],
            None,
        )
        .unwrap();
        let refreshed_b = store2_b.refresh(&tag_b).await.unwrap();
        let new_digest_ref = digest_key(&tag_b_ref, &refreshed_b);
        assert_ne!(new_digest_ref, old_digest_ref);
        let new_row = store2_b
            .inner
            .read()
            .await
            .index
            .get(&new_digest_ref)
            .unwrap()
            .expect("new digest row must be indexed on first refresh");
        assert_eq!(new_row.layers, vec![layer_b_digest]);

        // Tag `cached_manifest` also repairs the corrupted old digest row when serving first build.
        let cached_first = store2_b
            .cached_manifest(&tag_b_ref, &tag_b)
            .await
            .unwrap()
            .expect("cached_manifest should succeed and repair corrupted digest alias");
        assert_eq!(digest_key(&tag_b_ref, &cached_first), old_digest_ref);
        assert!(
            store2_b
                .inner
                .read()
                .await
                .index
                .get(&old_digest_ref)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn upsert_propagates_sqlite_error_instead_of_swallowing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        let tag_ref = "127.0.0.1:1/acme/app:v1";
        let manifest =
            seed_cached_build(&store, tag_ref, &format!("sha256:{}", "2".repeat(64))).await;

        // Store a BLOB in `layers` so SQLite fails decoding TEXT with `InvalidColumnType`.
        // Unlike `DROP TABLE`, if `get_if_valid` swallowed this error, `ON CONFLICT DO UPDATE`
        // would silently overwrite the row and succeed.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let updated = conn
                .execute(
                    "UPDATE image_index SET layers = X'deadbeef' WHERE reference = ?1",
                    rusqlite::params![tag_ref],
                )
                .unwrap();
            assert_eq!(updated, 1);
        }

        let err = store
            .inner
            .write()
            .await
            .upsert(tag_ref, &manifest)
            .unwrap_err();
        assert!(matches!(err, BoxliteError::Database(_)));
    }

    #[tokio::test]
    async fn cached_manifest_digest_pinned_full_cache_uses_read_lock_when_try_write_fails() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "2".repeat(64));
        let extra_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &extra_ref_str, &extra_digest).await;
        let extra_ref: Reference = extra_ref_str.parse().unwrap();

        // Hold a read guard so `try_write()` fails and any `write().await` would deadlock.
        let _read_guard = store.inner.read().await;
        assert!(store.inner.read().await.verified.is_full());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.cached_manifest(&extra_ref, &extra_ref_str),
        )
        .await
        .expect("full-cache digest-pinned lookup must not block on write lock")
        .unwrap()
        .expect("disk hit must return verified manifest");

        assert_eq!(result.manifest_digest, extra_digest);
        assert_eq!(_read_guard.verified.len(), 1);
        assert!(!_read_guard.verified.contains_key(&extra_ref_str));
    }

    #[tokio::test]
    async fn cached_manifest_read_fast_path_retries_on_layer_eviction_gen_bump() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "3".repeat(64));
        let extra_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &extra_ref_str, &extra_digest).await;
        let extra_ref: Reference = extra_ref_str.parse().unwrap();

        let mut fut = std::pin::pin!(store.cached_manifest(&extra_ref, &extra_ref_str));
        assert!(futures::poll!(&mut fut).is_pending());

        // Keep the SQLite index row intact, remove the on-disk manifest blob, and bump
        // `layer_eviction_gen`. Only a true `Retry` re-reads disk (`DiskCacheLookup::Miss`)
        // and returns `None`; skipping the `layer_eviction_gen` check would match the intact
        // SQLite row under `generation != snapshot_gen` and wrongly return `Some(manifest)`.
        let storage = store.storage().await;
        std::fs::remove_file(storage.manifest_path(&extra_digest)).unwrap();
        store
            .inner
            .write()
            .await
            .invalidate_verified_for_layer("sha256:nonexistent");

        let _read_guard = store.inner.read().await;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
            .await
            .expect("retry path must not deadlock under read lock")
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn cached_manifest_read_fast_path_returns_none_when_removed_under_generation_bump() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "4".repeat(64));
        let extra_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &extra_ref_str, &extra_digest).await;
        let extra_ref: Reference = extra_ref_str.parse().unwrap();

        let mut fut = std::pin::pin!(store.cached_manifest(&extra_ref, &extra_ref_str));
        assert!(futures::poll!(&mut fut).is_pending());

        {
            let mut inner = store.inner.write().await;
            inner.index.remove(&extra_ref_str).unwrap();
            inner.generation = inner.generation.wrapping_add(1);
        }

        let _read_guard = store.inner.read().await;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
            .await
            .expect("removed path must not deadlock under read lock")
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn cached_manifest_read_fast_path_returns_published_entry_when_concurrently_inserted() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        // Capacity 2 keeps the cache non-full so completing while `_read_guard` is held
        // strictly proves `VerifiedRecheck::Published` (falling through to `Valid` with
        // `!is_full()` would block waiting for `write().await`).
        store.inner.write().await.verified = VerifiedManifestCache::new(2);
        let extra_digest = format!("sha256:{}", "5".repeat(64));
        let extra_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        let mut published_manifest = seed_cached_build(&store, &extra_ref_str, &extra_digest).await;
        let extra_ref: Reference = extra_ref_str.parse().unwrap();

        let mut fut = std::pin::pin!(store.cached_manifest(&extra_ref, &extra_ref_str));
        assert!(futures::poll!(&mut fut).is_pending());

        let published_arc = Arc::new(
            published_manifest
                .verified_config
                .as_deref()
                .cloned()
                .unwrap_or_default(),
        );
        published_manifest.verified_config = Some(Arc::clone(&published_arc));
        {
            let mut inner = store.inner.write().await;
            inner.verified.insert(
                extra_ref_str.clone(),
                VerifiedCachedImage {
                    manifest: published_manifest,
                    digest_ref: extra_ref_str.clone(),
                },
            );
        }

        let _read_guard = store.inner.read().await;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
            .await
            .expect("published path must not deadlock under read lock")
            .unwrap()
            .expect("must return published entry");
        assert!(Arc::ptr_eq(
            result.verified_config.as_ref().unwrap(),
            &published_arc
        ));
    }

    #[tokio::test]
    async fn cached_manifest_digest_pinned_falls_back_to_write_lock_when_cache_not_full() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(2);
        let extra_digest = format!("sha256:{}", "6".repeat(64));
        let extra_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &extra_ref_str, &extra_digest).await;
        let extra_ref: Reference = extra_ref_str.parse().unwrap();

        let mut fut = std::pin::pin!(store.cached_manifest(&extra_ref, &extra_ref_str));
        assert!(futures::poll!(&mut fut).is_pending());

        // Hold a read guard so `try_write()` fails, read-lock sees `!is_full()`,
        // and `fut` genuinely falls back to waiting on `write().await`.
        let read_guard = store.inner.read().await;
        assert!(!read_guard.verified.is_full());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut)
                .await
                .is_err(),
            "non-full cache must block waiting on write lock when read guard is held"
        );
        // Write-preferring RwLock queues readers behind the waiting writer.
        assert!(store.inner.try_read().is_err());
        drop(read_guard);

        let result = fut.await.unwrap().expect("must return manifest");
        assert_eq!(result.manifest_digest, extra_digest);
        assert!(
            store
                .inner
                .read()
                .await
                .verified
                .contains_key(&extra_ref_str)
        );
    }

    #[tokio::test]
    async fn cached_manifest_tag_hit_reuses_valid_digest_alias_when_cache_full_under_read_lock() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "7".repeat(64));
        let tag_str = "127.0.0.1:1/acme/app:v1".to_string();
        let digest_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &tag_str, &extra_digest).await;
        seed_cached_build(&store, &digest_ref_str, &extra_digest).await;
        let tag_ref: Reference = tag_str.parse().unwrap();

        // Hold a read guard so `try_write()` fails and any `write().await` would deadlock.
        let _read_guard = store.inner.read().await;
        assert!(_read_guard.verified.is_full());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.cached_manifest(&tag_ref, &tag_str),
        )
        .await
        .expect("full-cache tag lookup with valid digest alias must not block on write lock")
        .unwrap()
        .expect("disk hit must return verified manifest");

        assert_eq!(result.manifest_digest, extra_digest);
        assert_eq!(_read_guard.verified.len(), 1);
        assert!(_read_guard.verified.contains_key(&warm_ref));
        assert!(!_read_guard.verified.contains_key(&tag_str));
    }

    #[tokio::test]
    async fn cached_manifest_tag_hit_falls_back_to_write_lock_when_digest_alias_missing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = Database::open(&temp_dir.path().join("test.db")).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "8".repeat(64));
        let tag_str = "127.0.0.1:1/acme/app:missing-alias".to_string();
        let digest_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &tag_str, &extra_digest).await;
        let tag_ref: Reference = tag_str.parse().unwrap();
        assert!(
            store
                .inner
                .read()
                .await
                .index
                .get(&digest_ref_str)
                .unwrap()
                .is_none()
        );

        let mut fut = std::pin::pin!(store.cached_manifest(&tag_ref, &tag_str));
        assert!(futures::poll!(&mut fut).is_pending());

        // Hold a read guard so `try_write()` fails, read-lock sees missing digest alias,
        // and `fut` genuinely falls back to waiting on `write().await`.
        let read_guard = store.inner.read().await;
        assert!(read_guard.verified.is_full());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut)
                .await
                .is_err(),
            "missing digest alias must block waiting on write lock when read guard is held"
        );
        // Write-preferring RwLock queues readers behind the waiting writer.
        assert!(store.inner.try_read().is_err());
        drop(read_guard);

        let result = fut.await.unwrap().expect("must return manifest");
        assert_eq!(result.manifest_digest, extra_digest);
        let created = store
            .inner
            .read()
            .await
            .index
            .get(&digest_ref_str)
            .unwrap()
            .expect("digest alias must be created under write lock");
        assert!(created.complete);
        assert_eq!(created.manifest_digest, extra_digest);
    }

    #[tokio::test]
    async fn cached_manifest_tag_hit_falls_back_to_write_lock_when_digest_alias_corrupted() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let extra_digest = format!("sha256:{}", "9".repeat(64));
        let tag_str = "127.0.0.1:1/acme/app:corrupt-alias".to_string();
        let digest_ref_str = format!("127.0.0.1:1/acme/app@{extra_digest}");
        seed_cached_build(&store, &tag_str, &extra_digest).await;
        seed_cached_build(&store, &digest_ref_str, &extra_digest).await;
        let tag_ref: Reference = tag_str.parse().unwrap();

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let updated = conn
                .execute(
                    "UPDATE image_index SET layers = 'not-json' WHERE reference = ?1",
                    rusqlite::params![&digest_ref_str],
                )
                .unwrap();
            assert_eq!(updated, 1);
        }
        assert!(store.inner.read().await.index.get(&digest_ref_str).is_err());

        let mut fut = std::pin::pin!(store.cached_manifest(&tag_ref, &tag_str));
        assert!(futures::poll!(&mut fut).is_pending());

        // Hold a read guard so `try_write()` fails, read-lock sees corrupted digest alias,
        // and `fut` genuinely falls back to waiting on `write().await`.
        let read_guard = store.inner.read().await;
        assert!(read_guard.verified.is_full());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut)
                .await
                .is_err(),
            "corrupted digest alias must block waiting on write lock when read guard is held"
        );
        // Write-preferring RwLock queues readers behind the waiting writer.
        assert!(store.inner.try_read().is_err());
        drop(read_guard);

        let result = fut.await.unwrap().expect("must return manifest");
        assert_eq!(result.manifest_digest, extra_digest);
        let repaired = store
            .inner
            .read()
            .await
            .index
            .get(&digest_ref_str)
            .unwrap()
            .expect("corrupted digest alias must be repaired under write lock");
        assert!(repaired.complete);
        assert_eq!(repaired.manifest_digest, extra_digest);
    }

    #[tokio::test]
    async fn cached_manifest_tag_hit_falls_back_to_write_lock_when_digest_alias_mismatches_build() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        let store = ImageStore::new(
            temp_dir.path().join("images"),
            db,
            vec![ImageRegistry::http("127.0.0.1:1")],
            None,
        )
        .unwrap();

        store.inner.write().await.verified = VerifiedManifestCache::new(1);
        let warm_digest = format!("sha256:{}", "1".repeat(64));
        let warm_ref = format!("127.0.0.1:1/acme/app@{warm_digest}");
        seed_cached_build(&store, &warm_ref, &warm_digest).await;
        store.pull(&warm_ref).await.unwrap();

        let digest_a = format!("sha256:{}", "a".repeat(64));
        let digest_b = format!("sha256:{}", "b".repeat(64));
        let tag_str = "127.0.0.1:1/acme/app:mismatched-alias".to_string();
        let digest_a_ref_str = format!("127.0.0.1:1/acme/app@{digest_a}");
        let build_a = seed_cached_build(&store, &tag_str, &digest_a).await;
        // Seed the digest_A alias row with valid, complete metadata for build B instead of build A.
        seed_cached_build(&store, &digest_a_ref_str, &digest_b).await;
        let tag_ref: Reference = tag_str.parse().unwrap();

        let existing_alias = store
            .inner
            .read()
            .await
            .index
            .get(&digest_a_ref_str)
            .unwrap()
            .expect("digest_A alias row should exist with build B metadata");
        assert!(existing_alias.complete);
        assert_eq!(existing_alias.manifest_digest, digest_b);

        let mut fut = std::pin::pin!(store.cached_manifest(&tag_ref, &tag_str));
        assert!(futures::poll!(&mut fut).is_pending());

        // Hold a read guard so `try_write()` fails, read-lock sees build-mismatched digest alias,
        // and `fut` genuinely falls back to waiting on `write().await`.
        let read_guard = store.inner.read().await;
        assert!(read_guard.verified.is_full());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut)
                .await
                .is_err(),
            "mismatched digest alias must block waiting on write lock when read guard is held"
        );
        // Write-preferring RwLock queues readers behind the waiting writer.
        assert!(store.inner.try_read().is_err());
        drop(read_guard);

        let result = fut.await.unwrap().expect("must return build A manifest");
        assert_eq!(result.manifest_digest, build_a.manifest_digest);
        assert_eq!(result.config_digest, build_a.config_digest);

        let repaired = store
            .inner
            .read()
            .await
            .index
            .get(&digest_a_ref_str)
            .unwrap()
            .expect("mismatched digest alias must be repaired under write lock");
        assert!(repaired.complete);
        assert_eq!(repaired.manifest_digest, build_a.manifest_digest);
        assert_eq!(repaired.config_digest, build_a.config_digest);

        let pulled_by_digest = store.pull(&digest_a_ref_str).await.unwrap();
        assert_eq!(pulled_by_digest.manifest_digest, build_a.manifest_digest);
        assert_eq!(pulled_by_digest.config_digest, build_a.config_digest);
    }

    #[tokio::test]
    async fn refresh_does_not_cache_retained_tag_with_mismatched_digest_alias_so_tag_pull_repairs_it()
     {
        use sha2::{Digest, Sha256};

        let layer_b = b"layer-for-retained-tag-mismatched-alias-b".to_vec();
        let layer_b_digest = format!("sha256:{}", hex::encode(Sha256::digest(&layer_b)));
        let config_b = image_config_with_diff_ids(&[&layer_b_digest]).into_bytes();
        let config_b_digest = format!("sha256:{}", hex::encode(Sha256::digest(&config_b)));
        let manifest_b_body = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_b_digest,
                "size": config_b.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_b_digest,
                "size": layer_b.len(),
            }],
        })
        .to_string()
        .into_bytes();
        let digest_b = format!("sha256:{}", hex::encode(Sha256::digest(&manifest_b_body)));
        let digest_a = format!("sha256:{}", "a".repeat(64));
        assert_ne!(digest_a, digest_b);

        let host = registry_serving(vec![
            ("/v2/".into(), 200, "application/json", b"{}".to_vec()),
            (
                "/v2/acme/app/manifests/v1".into(),
                200,
                "application/vnd.oci.image.manifest.v1+json",
                manifest_b_body,
            ),
            (
                format!("/v2/acme/app/blobs/{config_b_digest}"),
                200,
                "application/octet-stream",
                config_b,
            ),
            (
                format!("/v2/acme/app/blobs/{layer_b_digest}"),
                200,
                "application/octet-stream",
                layer_b,
            ),
        ])
        .await;

        let tag = format!("{host}/acme/app:v1");
        let digest_a_ref = format!("{host}/acme/app@{digest_a}");

        let setup_cold_store = || async {
            let temp_dir = tempfile::tempdir().unwrap();
            let db_path = temp_dir.path().join("test.db");
            let images_dir = temp_dir.path().join("images");

            let build_a = {
                let store1 = ImageStore::new(
                    images_dir.clone(),
                    Database::open(&db_path).unwrap(),
                    vec![ImageRegistry::http(&host)],
                    None,
                )
                .unwrap();
                let build_a = seed_cached_build(&store1, &tag, &digest_a).await;
                // Seed digest_A alias row with valid, complete metadata for build B.
                seed_cached_build(&store1, &digest_a_ref, &digest_b).await;
                build_a
            };

            let store2 = ImageStore::new(
                images_dir,
                Database::open(&db_path).unwrap(),
                vec![ImageRegistry::http(&host)],
                None,
            )
            .unwrap();
            (temp_dir, store2, build_a)
        };

        // Order 1: refresh tag to B, then pull tag, then pull digest A.
        {
            let (_temp_dir, store2, build_a) = setup_cold_store().await;

            let refreshed = store2.refresh(&tag).await.unwrap();
            assert_eq!(refreshed.manifest_digest, digest_b);
            assert!(
                !store2.inner.read().await.verified.contains_key(&tag),
                "retained tag with mismatched digest alias must not be pre-cached in verified"
            );

            let pulled_tag = store2.pull(&tag).await.unwrap();
            assert_eq!(pulled_tag.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_tag.config_digest, build_a.config_digest);

            let repaired_alias = store2
                .inner
                .read()
                .await
                .index
                .get(&digest_a_ref)
                .unwrap()
                .expect("digest_A alias row must exist after tag pull");
            assert!(repaired_alias.complete);
            assert_eq!(repaired_alias.manifest_digest, build_a.manifest_digest);
            assert_eq!(repaired_alias.config_digest, build_a.config_digest);

            let pulled_digest = store2.pull(&digest_a_ref).await.unwrap();
            assert_eq!(pulled_digest.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_digest.config_digest, build_a.config_digest);
        }

        // Order 2: pull tag, then pull digest A, then refresh tag to B.
        {
            let (_temp_dir, store2, build_a) = setup_cold_store().await;

            let pulled_tag = store2.pull(&tag).await.unwrap();
            assert_eq!(pulled_tag.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_tag.config_digest, build_a.config_digest);

            let repaired_alias = store2
                .inner
                .read()
                .await
                .index
                .get(&digest_a_ref)
                .unwrap()
                .expect("digest_A alias row must exist after tag pull");
            assert!(repaired_alias.complete);
            assert_eq!(repaired_alias.manifest_digest, build_a.manifest_digest);
            assert_eq!(repaired_alias.config_digest, build_a.config_digest);

            let pulled_digest = store2.pull(&digest_a_ref).await.unwrap();
            assert_eq!(pulled_digest.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_digest.config_digest, build_a.config_digest);

            let refreshed = store2.refresh(&tag).await.unwrap();
            assert_eq!(refreshed.manifest_digest, digest_b);

            let pulled_tag_after = store2.pull(&tag).await.unwrap();
            assert_eq!(pulled_tag_after.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_tag_after.config_digest, build_a.config_digest);

            let pulled_digest_after = store2.pull(&digest_a_ref).await.unwrap();
            assert_eq!(pulled_digest_after.manifest_digest, build_a.manifest_digest);
            assert_eq!(pulled_digest_after.config_digest, build_a.config_digest);
        }
    }
}
