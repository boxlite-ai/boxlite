//! OCI images management: pulling, caching, and manifest handling.
//!
//! This module provides:
//! - `ImageManager`: Public facade for image operations
//! - `ImageManifest`, `LayerInfo`: Internal types for manifest data
//!
//! Architecture:
//! - `ImageManager` holds `Arc<ImageStore>` (thread-safe store)
//! - `ImageStore` handles all locking internally
//! - `ImageObject` uses `BlobSource` for blob access

use std::collections::HashSet;
use std::collections::hash_map::{Entry, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use super::blob_source::{BlobSource, LocalBundleBlobSource, StoreBlobSource};
use super::object::ImageObject;
use crate::db::{CachedImage, Database};
use crate::images::store::{ImageStore, SharedImageStore};
use crate::runtime::options::{ImageRegistry, ImageRegistryProxy};
use crate::runtime::types::{ImageDetail, ImageInfo, ImageVersion};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use oci_client::Reference;
use std::str::FromStr;

// ============================================================================
// INTERNAL TYPES
// ============================================================================

#[derive(Debug, Clone)]
pub(super) struct ImageManifest {
    /// Manifest digest of the final image (platform-specific for multi-platform images)
    pub(super) manifest_digest: String,
    pub(super) layers: Vec<LayerInfo>,
    pub(super) config_digest: String,
    /// Parsed from digest-verified bytes; local bundles intentionally bypass this cache.
    pub(super) verified_config: Option<Arc<oci_spec::image::ImageConfiguration>>,
    /// DiffIDs from image config's `rootfs.diff_ids` (SHA256 of uncompressed layers).
    /// Empty if not available (e.g., config not yet downloaded, or empty in config).
    pub(super) diff_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct LayerInfo {
    pub(super) digest: String,
    pub(super) media_type: String,
    /// Expected size from manifest descriptor (bytes).
    /// Values <= 0 mean "unknown" and skip size validation.
    pub(super) size: i64,
}

// ============================================================================
// IMAGE MANAGER (Public Facade)
// ============================================================================

/// Public API for OCI image operations.
///
/// This is a lightweight facade over `Arc<ImageStore>`. It can be cloned
/// cheaply and all clones share the same underlying store.
///
/// Thread Safety: `ImageStore` handles all locking internally. Multiple
/// concurrent pulls are safe and will share downloaded layers.
///
/// # Example
///
/// ```ignore
/// use boxlite::images::ImageManager;
/// use boxlite::db::Database;
/// use std::path::PathBuf;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let db = Database::open(&PathBuf::from("/tmp/boxlite.db"))?;
/// let manager = ImageManager::new(PathBuf::from("/tmp/images"), db, vec![], None)?;
///
/// // Pull an image
/// let image = manager.pull("python:alpine").await?;
///
/// // Access image information
/// println!("Image: {}", image.reference());
/// println!("Layers: {}", image.layer_count());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct ImageManager {
    store: SharedImageStore,
}

impl std::fmt::Debug for ImageManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageManager").finish()
    }
}

impl ImageManager {
    /// Create a new image manager for the given images directory.
    ///
    /// # Arguments
    /// * `images_dir` - Directory for image cache
    /// * `db` - Database for image index
    /// * `image_registries` - Registry transport, TLS, auth, and search settings
    /// * `image_registry_proxy` - Proxy for registry requests, already validated
    pub fn new(
        images_dir: PathBuf,
        db: Database,
        image_registries: Vec<ImageRegistry>,
        image_registry_proxy: Option<ImageRegistryProxy>,
    ) -> BoxliteResult<Self> {
        let store = Arc::new(ImageStore::new(
            images_dir,
            db,
            image_registries,
            image_registry_proxy,
        )?);
        Ok(Self { store })
    }

    /// Pull an OCI image from a registry.
    ///
    /// Checks local cache first. If the image is already cached and complete,
    /// returns immediately without network access. Otherwise pulls from registry.
    ///
    /// Thread Safety: `ImageStore` handles locking internally. Multiple
    /// concurrent pulls of the same image will only download once.
    pub async fn pull(&self, image_ref: &str) -> BoxliteResult<ImageObject> {
        let manifest = self.store.pull(image_ref).await?;
        Ok(self.image_object(image_ref, manifest).await)
    }

    /// Resolve an image reference against its registry, even when it is cached.
    ///
    /// The cache is keyed by the ref string, so a tag answers with whatever it
    /// pointed at when this host first pulled it. This asks the registry again
    /// and reuses every layer already stored. When no answer comes back — the
    /// registry cannot be reached, fails on its side, or throttles — the cached
    /// image stands in, so an offline host still starts what it has.
    pub async fn refresh(&self, image_ref: &str) -> BoxliteResult<ImageObject> {
        let manifest = self.store.refresh(image_ref).await?;
        Ok(self.image_object(image_ref, manifest).await)
    }

    /// Look up a cached OCI image locally without performing any network I/O.
    ///
    /// Returns `Ok(None)` when the image is not cached or its cached layers are
    /// incomplete or corrupted.
    pub(crate) async fn get_cached(&self, image_ref: &str) -> BoxliteResult<Option<ImageObject>> {
        match self.store.get_cached(image_ref).await? {
            Some(manifest) => Ok(Some(self.image_object(image_ref, manifest).await)),
            None => Ok(None),
        }
    }

    #[cfg(test)]
    pub(super) fn store(&self) -> &ImageStore {
        &self.store
    }

    #[cfg(test)]
    pub(crate) async fn seed_cached_build_for_test(&self, reference: &str, manifest_digest: &str) {
        crate::images::store::tests::seed_cached_build(&self.store, reference, manifest_digest)
            .await;
    }

    async fn image_object(&self, image_ref: &str, manifest: ImageManifest) -> ImageObject {
        let storage = self.store.storage().await;
        let blob_source = BlobSource::Store(StoreBlobSource::new(storage));
        ImageObject::new(image_ref.to_string(), manifest, blob_source)
    }

    /// List all cached images.
    ///
    /// A pull indexes its build under its own digest as well as the ref it was
    /// pulled by, so a pinned pull can find it. That `repository@<build>` entry
    /// is not a second image: it is listed only when no other entry of the same
    /// repository names the build — a tag, a tag pinned to it, or the index
    /// digest a multi-platform image was pulled by — and then with no tag.
    pub async fn list(&self) -> BoxliteResult<Vec<ImageInfo>> {
        let raw_images = self.store.list().await?;
        let named: HashSet<(String, String)> = raw_images
            .iter()
            .filter_map(|(reference, cached)| {
                let parsed = Reference::from_str(reference).ok()?;
                (!is_build_alias(&parsed, &cached.manifest_digest))
                    .then(|| (repository_of(&parsed), cached.manifest_digest.clone()))
            })
            .collect();

        let mut images = Vec::with_capacity(raw_images.len());
        for (reference, cached) in raw_images {
            let folded = Reference::from_str(&reference).is_ok_and(|parsed| {
                is_build_alias(&parsed, &cached.manifest_digest)
                    && named.contains(&(repository_of(&parsed), cached.manifest_digest.clone()))
            });
            if folded {
                continue;
            }
            let cached_at = cached_time(&cached.cached_at);

            let (repository, tag) = match Reference::from_str(&reference) {
                Ok(r) => {
                    let tag = match (r.tag(), r.digest()) {
                        (Some(tag), _) => tag,
                        (None, Some(_)) => "<none>",
                        (None, None) => "latest",
                    };
                    (repository_of(&r), tag.to_string())
                }
                Err(_) => {
                    // Fallback if reference stored in DB is invalid
                    (reference.clone(), "<none>".to_string())
                }
            };

            images.push(ImageInfo {
                reference,
                repository,
                tag,
                id: cached.manifest_digest,
                cached_at,
                size: None, // Size calculation is expensive now? omitted for list temporarily
            });
        }

        Ok(images)
    }

    /// Every build the cache holds under `name`, a registry and repository
    /// such as `docker.io/library/alpine` (`alpine` names the same image).
    pub async fn get(&self, name: &str) -> BoxliteResult<ImageDetail> {
        let name = canonical_name(name)?;
        let held = self.held_under(&name).await?;
        if held.is_empty() {
            return Err(BoxliteError::NotFound(format!("image {name}")));
        }

        let mut aliases: Vec<String> = held
            .iter()
            .filter(|entry| !entry.is_alias())
            .filter_map(|entry| entry.parsed.tag().map(str::to_string))
            .collect();
        aliases.sort();
        aliases.dedup();

        Ok(ImageDetail {
            name,
            aliases,
            curated: false,
            versions: versions_of(&held),
            // A cache keeps no record of where a tag pointed before.
            history: Vec::new(),
        })
    }

    /// Forget every reference the cache holds under `name`, digest aliases
    /// included, so the image no longer lists. The layers stay, so pulling a
    /// build again reuses them; but a box built from one now fetches the
    /// image's configuration from the registry when it next starts.
    pub async fn remove(&self, name: &str) -> BoxliteResult<()> {
        let name = canonical_name(name)?;
        let forgotten = self
            .store
            .forget_matching(|reference| parsed_under(reference, &name).is_some())
            .await?;
        if forgotten == 0 {
            return Err(BoxliteError::NotFound(format!("image {name}")));
        }
        Ok(())
    }

    /// The cache entries whose reference resolves to `name`.
    async fn held_under(&self, name: &str) -> BoxliteResult<Vec<HeldReference>> {
        Ok(self
            .store
            .list()
            .await?
            .into_iter()
            .filter_map(|(reference, cached)| {
                let parsed = parsed_under(&reference, name)?;
                Some(HeldReference {
                    reference,
                    parsed,
                    cached,
                })
            })
            .collect())
    }

    /// Load an OCI/Docker image from a local directory.
    ///
    /// Reads image manifest from `manifest.json` and returns an `ImageObject`.
    /// Blobs are read directly from the bundle (not copied to the store).
    ///
    /// Expected structure:
    ///   ```text
    ///   {path}/
    ///     manifest.json     - Docker/OCI manifest with Config and Layers paths
    ///     blobs/sha256/     - Content-addressed blobs
    ///   ```
    ///
    /// # Arguments
    /// * `path` - Path to local image directory
    /// * `reference` - Image reference for display (e.g., "local/redis:latest")
    ///
    /// # Returns
    /// `ImageObject` with access to layers and config
    pub async fn load_from_local(
        &self,
        path: std::path::PathBuf,
        reference: String,
    ) -> BoxliteResult<ImageObject> {
        let manifest = self.store.load_from_local(path.clone()).await?;

        // Let store compute cache dir (layout owns directory structure decisions)
        // Cache dir includes manifest digest for automatic invalidation when bundle changes
        let cache_dir = self
            .store
            .local_bundle_cache_dir(&path, &manifest.manifest_digest)
            .await;
        let blob_source = BlobSource::LocalBundle(LocalBundleBlobSource::new(path, cache_dir));

        Ok(ImageObject::new(reference, manifest, blob_source))
    }
}

/// Whether `reference` is the entry a pull writes under its own build's
/// digest: no tag, and pinned to exactly `build`.
fn is_build_alias(reference: &Reference, build: &str) -> bool {
    reference.tag().is_none() && reference.digest() == Some(build)
}

fn repository_of(reference: &Reference) -> String {
    format!("{}/{}", reference.registry(), reference.repository())
}

/// `reference` parsed, when it resolves to the image `name`.
fn parsed_under(reference: &str, name: &str) -> Option<Reference> {
    let parsed = Reference::from_str(reference).ok()?;
    (repository_of(&parsed) == name).then_some(parsed)
}

/// One cache entry, with its reference parsed.
struct HeldReference {
    reference: String,
    parsed: Reference,
    cached: CachedImage,
}

impl HeldReference {
    fn is_alias(&self) -> bool {
        is_build_alias(&self.parsed, &self.cached.manifest_digest)
    }
}

/// One version per build, newest first, each with the aliases that name it. A
/// build's tag names it ahead of the digest alias a pull also keeps for it.
fn versions_of(held: &[HeldReference]) -> Vec<ImageVersion> {
    let mut by_build: HashMap<&str, ImageVersion> = HashMap::new();
    for entry in held {
        let recorded_at = cached_time(&entry.cached.cached_at);
        let version = match by_build.entry(entry.cached.manifest_digest.as_str()) {
            Entry::Vacant(slot) => slot.insert(ImageVersion {
                digest: entry.cached.manifest_digest.clone(),
                // The cache keeps layer digests, not their sizes.
                size_bytes: None,
                source_ref: entry.reference.clone(),
                recorded_at,
                aliases: Vec::new(),
                // A cache records neither a build's last use nor its registry
                // losing it; only a catalog does.
                last_used_at: None,
                upstream_missing_at: None,
            }),
            Entry::Occupied(slot) => {
                let version = slot.into_mut();
                if !entry.is_alias() {
                    version.source_ref = entry.reference.clone();
                }
                version.recorded_at = version.recorded_at.min(recorded_at);
                version
            }
        };
        if !entry.is_alias()
            && let Some(tag) = entry.parsed.tag()
        {
            version.aliases.push(tag.to_string());
        }
    }
    let mut versions: Vec<ImageVersion> = by_build.into_values().collect();
    for version in &mut versions {
        version.aliases.sort();
        version.aliases.dedup();
    }
    versions.sort_by_key(|version| std::cmp::Reverse(version.recorded_at));
    versions
}

/// The registry and repository `name` resolves to, as the cache keys them.
fn canonical_name(name: &str) -> BoxliteResult<String> {
    let parsed = Reference::from_str(name).map_err(|error| {
        BoxliteError::InvalidArgument(format!("'{name}' is not an image name: {error}"))
    })?;
    Ok(repository_of(&parsed))
}

/// When an entry was cached; the epoch when the stored time does not parse.
fn cached_time(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|time| time.with_timezone(&Utc))
        .unwrap_or_else(|error| {
            tracing::warn!("Invalid cached_at timestamp: {error}, using epoch");
            DateTime::<Utc>::from(std::time::SystemTime::UNIX_EPOCH)
        })
}

#[cfg(test)]
mod tests {
    use super::ImageManager;
    use crate::db::{CachedImage, Database, ImageIndexStore};
    use crate::images::store::tests::seed_cached_build;
    use chrono::{DateTime, Utc};
    use std::sync::Arc;

    const FIRST: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0";
    const NEWER: &str = "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1";

    /// A pulled tag and the digest entry its pull wrote are one image; a build
    /// no tag names still takes disk, so it is listed, with no tag.
    #[tokio::test]
    async fn a_pulled_tag_is_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(dir.path().join("images"), db, vec![], None).unwrap();
        seed_cached_build(images.store(), "quay.io/acme/app:v1", FIRST).await;
        seed_cached_build(images.store(), &format!("quay.io/acme/app@{FIRST}"), FIRST).await;
        seed_cached_build(images.store(), &format!("quay.io/acme/app@{NEWER}"), NEWER).await;

        let listed = images.list().await.unwrap();
        let rows: Vec<(&str, &str)> = listed
            .iter()
            .map(|image| (image.tag.as_str(), image.id.as_str()))
            .collect();

        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.contains(&("v1", FIRST)), "{rows:?}");
        assert!(rows.contains(&("<none>", NEWER)), "{rows:?}");
    }

    /// A multi-platform image pulled by its index digest names one build twice:
    /// by the index the caller asked for and by the platform manifest it
    /// resolved to. Listed once, under what the caller pulled.
    #[tokio::test]
    async fn an_image_pulled_by_its_index_digest_is_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(dir.path().join("images"), db, vec![], None).unwrap();
        let index = format!("sha256:{}", "a".repeat(64));
        let pulled = format!("quay.io/acme/app@{index}");
        seed_cached_build(images.store(), &pulled, FIRST).await;
        seed_cached_build(images.store(), &format!("quay.io/acme/app@{FIRST}"), FIRST).await;

        let listed = images.list().await.unwrap();
        let rows: Vec<&str> = listed
            .iter()
            .map(|image| image.reference.as_str())
            .collect();

        assert_eq!(rows, vec![pulled.as_str()]);
    }

    async fn listed(seeds: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(dir.path().join("images"), db, vec![], None).unwrap();
        for (reference, build) in seeds {
            seed_cached_build(images.store(), reference, build).await;
        }
        let mut rows: Vec<String> = images
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|image| image.reference)
            .collect();
        rows.sort();
        rows
    }

    /// Pinned as `name:tag@digest`, a pull keys its build by that ref and by
    /// the bare digest; the second is the alias.
    #[tokio::test]
    async fn a_tag_pinned_to_a_digest_is_listed_once() {
        let pinned = format!("quay.io/acme/app:v1@{FIRST}");
        let rows = listed(&[
            (&pinned, FIRST),
            (&format!("quay.io/acme/app@{FIRST}"), FIRST),
        ])
        .await;

        assert_eq!(rows, vec![pinned]);
    }

    /// Mirrors share digests. A build another repository names does not hide
    /// the one a caller pulled from here.
    #[tokio::test]
    async fn the_same_build_in_another_repository_is_listed_there_too() {
        let index = format!("sha256:{}", "a".repeat(64));
        let hub = format!("docker.io/library/alpine@{index}");
        let ecr = format!("public.ecr.aws/docker/library/alpine@{FIRST}");
        let rows = listed(&[
            (&hub, FIRST),
            (&format!("docker.io/library/alpine@{FIRST}"), FIRST),
            (&ecr, FIRST),
        ])
        .await;

        assert_eq!(rows, vec![hub, ecr]);
    }

    /// Only the alias is folded away: an index digest the caller pulled stays
    /// listed beside the tag that names the same build.
    #[tokio::test]
    async fn an_index_digest_the_caller_pulled_is_listed_beside_its_tag() {
        let index = format!("sha256:{}", "a".repeat(64));
        let pulled = format!("quay.io/acme/app@{index}");
        let rows = listed(&[
            ("quay.io/acme/app:v1", FIRST),
            (&pulled, FIRST),
            (&format!("quay.io/acme/app@{FIRST}"), FIRST),
        ])
        .await;

        assert_eq!(rows, vec!["quay.io/acme/app:v1".to_string(), pulled]);
    }

    async fn seeded(seeds: &[(&str, &str)]) -> (tempfile::TempDir, ImageManager) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images = ImageManager::new(dir.path().join("images"), db, vec![], None).unwrap();
        for (reference, build) in seeds {
            seed_cached_build(images.store(), reference, build).await;
        }
        (dir, images)
    }

    #[tokio::test]
    async fn tag_and_digest_share_the_parsed_config_until_evicted() {
        let tag = "quay.io/acme/app:v1";
        let digest_ref = format!("quay.io/acme/app@{FIRST}");
        let (_dir, images) = seeded(&[(tag, FIRST)]).await;

        let from_tag = images
            .pull(tag)
            .await
            .unwrap()
            .load_config_shared()
            .await
            .unwrap();
        let from_digest = images
            .pull(&digest_ref)
            .await
            .unwrap()
            .load_config_shared()
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&from_tag, &from_digest));

        // Public `load_config()` returns an owned `ImageConfiguration` so
        // external callers can mutate it without cloning out of an `Arc`.
        let mut owned = images.pull(tag).await.unwrap().load_config().await.unwrap();
        owned.set_author(Some("boxlite-test".to_string()));
        assert_eq!(owned.author().as_deref(), Some("boxlite-test"));
        assert_ne!(from_tag.author().as_deref(), Some("boxlite-test"));

        // Removing the digest alias also invalidates the tag's memory entry.
        assert_eq!(
            images
                .store()
                .forget_matching(|reference| reference == digest_ref)
                .await
                .unwrap(),
            1
        );
        let reloaded = images
            .pull(tag)
            .await
            .unwrap()
            .load_config_shared()
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&from_tag, &reloaded));
    }

    /// A row's repository is the name `get` and `remove` take — registry
    /// included, as a REST runtime lists it — so the same code reads both.
    #[tokio::test]
    async fn a_listed_repository_is_the_name_get_takes() {
        let (_dir, images) = seeded(&[("quay.io/acme/app:v1", FIRST)]).await;

        let listed = images.list().await.unwrap();
        let [row] = listed.as_slice() else {
            panic!("expected one row: {listed:?}");
        };

        assert_eq!(row.repository, "quay.io/acme/app");
        assert_eq!(
            images.get(&row.repository).await.unwrap().name,
            row.repository
        );
    }

    /// Everything a pull of `app` left behind is one image: both aliases, the
    /// digest alias of the first, and nothing from another repository.
    #[tokio::test]
    async fn get_gathers_every_build_held_under_a_name() {
        let alias = format!("quay.io/acme/app@{FIRST}");
        let (_dir, images) = seeded(&[
            ("quay.io/acme/app:v1", FIRST),
            (alias.as_str(), FIRST),
            ("quay.io/acme/app:v2", NEWER),
            ("quay.io/acme/other:v1", FIRST),
        ])
        .await;

        let detail = images.get("quay.io/acme/app").await.unwrap();

        assert_eq!(detail.name, "quay.io/acme/app");
        assert_eq!(detail.aliases, ["v1", "v2"]);
        assert!(!detail.curated);
        let mut versions: Vec<(&str, &str)> = detail
            .versions
            .iter()
            .map(|v| (v.digest.as_str(), v.source_ref.as_str()))
            .collect();
        versions.sort();
        assert_eq!(
            versions,
            [
                (FIRST, "quay.io/acme/app:v1"),
                (NEWER, "quay.io/acme/app:v2")
            ]
        );
    }

    /// Each build names the aliases the cache holds for it, and none of its
    /// digest alias.
    #[tokio::test]
    async fn get_names_the_tags_on_each_build() {
        let alias = format!("quay.io/acme/app@{FIRST}");
        let (_dir, images) = seeded(&[
            ("quay.io/acme/app:v1", FIRST),
            ("quay.io/acme/app:stable", FIRST),
            (alias.as_str(), FIRST),
            ("quay.io/acme/app:v2", NEWER),
        ])
        .await;

        let detail = images.get("quay.io/acme/app").await.unwrap();

        let mut aliases: Vec<(&str, Vec<String>)> = detail
            .versions
            .iter()
            .map(|v| (v.digest.as_str(), v.aliases.clone()))
            .collect();
        aliases.sort();
        assert_eq!(
            aliases,
            [
                (FIRST, vec!["stable".to_string(), "v1".to_string()]),
                (NEWER, vec!["v2".to_string()]),
            ]
        );
        assert!(detail.versions.iter().all(|v| v.last_used_at.is_none()));
        assert!(detail.history.is_empty());
    }

    /// The cache keys `alpine` as it was pulled; asking by its full name finds it.
    #[tokio::test]
    async fn get_finds_a_short_name_by_its_full_one() {
        let (_dir, images) = seeded(&[("alpine:3.20", FIRST)]).await;

        let detail = images.get("docker.io/library/alpine").await.unwrap();

        assert_eq!(detail.name, "docker.io/library/alpine");
        assert_eq!(detail.aliases, ["3.20"]);
    }

    #[tokio::test]
    async fn get_of_a_name_nothing_is_held_under_is_not_found() {
        let (_dir, images) = seeded(&[("quay.io/acme/app:v1", FIRST)]).await;

        let error = images.get("quay.io/acme/missing").await.unwrap_err();

        assert!(matches!(error, crate::BoxliteError::NotFound(_)), "{error}");
    }

    /// Remove takes the alias too, or the image would still list as `<none>`,
    /// and leaves other repositories alone.
    #[tokio::test]
    async fn remove_forgets_every_reference_under_the_name_and_only_those() {
        let alias = format!("quay.io/acme/app@{FIRST}");
        let (_dir, images) = seeded(&[
            ("quay.io/acme/app:v1", FIRST),
            (alias.as_str(), FIRST),
            ("quay.io/acme/other:v1", NEWER),
        ])
        .await;

        images.remove("quay.io/acme/app").await.unwrap();

        let left: Vec<String> = images
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|image| image.reference)
            .collect();
        assert_eq!(left, ["quay.io/acme/other:v1"]);
        assert!(matches!(
            images.remove("quay.io/acme/app").await.unwrap_err(),
            crate::BoxliteError::NotFound(_)
        ));
    }

    /// Capitals are not allowed in a repository, so no pull could have cached
    /// this name: it is the caller's mistake, refused before anything is removed.
    #[tokio::test]
    async fn a_name_no_reference_can_spell_is_an_invalid_argument() {
        let (_dir, images) = seeded(&[("quay.io/acme/app:v1", FIRST)]).await;

        let read = images.get("quay.io/acme/App").await.unwrap_err();
        let removed = images.remove("quay.io/acme/App").await.unwrap_err();

        for error in [read, removed] {
            assert!(
                matches!(error, crate::BoxliteError::InvalidArgument(_)),
                "{error}"
            );
            assert!(error.to_string().contains("quay.io/acme/App"), "{error}");
        }
        assert_eq!(images.list().await.unwrap().len(), 1);
    }

    /// A stored time that does not parse dates its build to the epoch: the
    /// image still reads, with that build as its oldest.
    #[tokio::test]
    async fn a_build_whose_stored_time_does_not_parse_reads_as_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let images =
            ImageManager::new(dir.path().join("images"), db.clone(), vec![], None).unwrap();
        seed_cached_build(images.store(), "quay.io/acme/app:v2", NEWER).await;
        let unreadable_time = CachedImage {
            manifest_digest: FIRST.to_string(),
            config_digest: FIRST.to_string(),
            layers: vec![],
            cached_at: "not a time".to_string(),
            complete: true,
        };
        ImageIndexStore::new(db)
            .upsert("quay.io/acme/app:v1", &unreadable_time)
            .unwrap();

        let detail = images.get("quay.io/acme/app").await.unwrap();

        let versions: Vec<(&str, bool)> = detail
            .versions
            .iter()
            .map(|v| {
                (
                    v.digest.as_str(),
                    v.recorded_at == DateTime::<Utc>::UNIX_EPOCH,
                )
            })
            .collect();
        assert_eq!(versions, [(NEWER, false), (FIRST, true)]);
    }

    #[tokio::test]
    async fn get_cached_returns_local_image_without_network() {
        let (_dir, images) = seeded(&[("quay.io/acme/app:v1", FIRST)]).await;

        let hit = images
            .get_cached("quay.io/acme/app:v1")
            .await
            .unwrap()
            .expect("seeded image must be found in local cache");
        assert_eq!(hit.manifest_digest(), FIRST);

        let miss = images
            .get_cached("127.0.0.1:1/acme/missing:v1")
            .await
            .unwrap();
        assert!(miss.is_none());
    }
}
