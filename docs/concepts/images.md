# Images

BoxLite uses OCI-compatible container images with intelligent caching.

## Startup command overrides

An image's `ENTRYPOINT` and `CMD` form the container's main command.
`BoxOptions.entrypoint` replaces the image's entrypoint; a nonempty override also
discards the image's default CMD.
Use `BoxOptions.cmd` to supply new arguments.

| User entrypoint | User cmd | Main command |
| --- | --- | --- |
| Omitted | Omitted or empty | Image ENTRYPOINT + image CMD |
| Omitted | Nonempty | Image ENTRYPOINT + user cmd |
| Nonempty | Omitted or empty | User entrypoint only |
| Nonempty | Nonempty | User entrypoint + user cmd |

For an image with `CMD ["sleep", "infinity"]`, setting
`entrypoint=["python3", "-m", "http.server", "8080"]` runs that HTTP server
without appending `sleep infinity`. The CLI's `--entrypoint EXEC` and trailing
`COMMAND` use the same override rules.

These rules apply on every start, including existing boxes. Earlier releases
appended the image CMD to nonempty entrypoint overrides. To keep those arguments,
set `cmd` explicitly when creating the box.

## Image pull flow

```text
Registry (Docker Hub, GHCR, ECR, etc.)
           │
           ▼
┌─────────────────────┐
│   OCI Client        │  Pull manifest and layers
└─────────────────────┘
           │
           ▼
┌─────────────────────┐
│   ImageStore        │  Store layers in ~/.boxlite/images/layers/
└─────────────────────┘
           │
           ▼
┌─────────────────────┐
│   Layer Extraction  │  Extract to cached layer directories
└─────────────────────┘
           │
           ▼
┌─────────────────────┐
│   Rootfs Assembly   │  Combine layers for Box rootfs
└─────────────────────┘
```

## Caching strategy

- **Blob-level caching**: Image layers stored by digest, shared across images
- **Layer deduplication**: Common base layers (e.g., debian:slim) extracted once
- **Copy-on-write**: Boxes share base layers, only modifications are per-Box

Layer downloads are checked against their SHA-256 digest before entering the
cache. After fetching a manifest, when `download_layers` reuses a cached layer,
`verify_layer` checks that it is a regular file of the expected size, avoiding a
full rehash (or streams the file to recompute the digest if the expected size is
unknown). Disk-backed whole-image cache hits — both cache-first `pull` and
offline fallbacks during a `refresh` — also verify cached layers with
`verify_layer` before entering the in-memory cache.

## When the registry is asked

A box's disk is built from its image once, at its first start. That build is the one
pull that asks the registry, when the reference can have moved:

| Reference | New box | Restart |
|--|--|--|
| A tag, e.g. `alpine:3.20` (or none, meaning `latest`) | Asks the registry what the tag points to now; reuses every cached layer | Reuses the box's disk and reads its config from the cached build it was made from |
| A digest, e.g. `alpine@sha256:…` | Answered from the cache; a digest this host has not cached is pulled once | Reuses the box's disk |

A restart finds that build by the digest recorded when its disk was built. A box made by a
release that recorded none reads the image by reference instead: a tag's cache entry keeps the
build this host first cached for it, even after a new box follows the tag, and that is the
build such a box was made from.

When the registry gives no answer — offline, unreachable, a server error, or a rate limit
— the new box is built from the build this host first cached for that reference instead.
With nothing cached, a rate limit is reported as a resource-exhausted error that says to
retry later. A registry that answers, for example that the image does not exist, is
reported as an error. `images().pull()` answers from the cache first and does not re-check
a cached tag.

Concurrent calls to `ImageStore::resolve` for the exact same raw image
reference string and cache policy share one in-flight result, avoiding duplicate
manifest lookups and pulls. Cache-first pulls and refreshes do not share a
flight, and a completed flight does not change how later requests use the cache.

## In-memory caches

- **System CA roots** are loaded on first use and shared process-wide, in
  addition to the bundled roots. Restart the process to pick up changes to the
  system trust store, `SSL_CERT_FILE`, or `SSL_CERT_DIR`.
- **Registry clients** are built lazily and reused per registry host in a
  bounded LRU cache (up to 32 hosts) within an image store; a host's pooled
  client also rotates to a fresh client after reaching 64 distinct repositories
  to bound token cache size, failed client builds and plain-HTTP fallback clients
  built while the system trust store is unreadable are not retained (so the next
  pull retries loading system roots), and evicted or rotated clients already in
  use continue unaffected. This reuses connections while keeping registry TLS
  settings, proxy configuration, and auth state separate across hosts and across
  image stores.
- **Verified manifests and parsed image configs** are cached in memory per
  image store in a bounded LRU cache (up to 128 entries, tracking warm reads as
  well as writes). On a ref-cache hit, image resolution skips the on-disk index,
  blob reads, and layer checks. On a ref-cache miss (including entries evicted
  from memory, which remain in the disk index), loading from disk verifies
  cached layers with `verify_layer`, reuses an already-cached parsed config when
  another cached reference resolves to the same manifest and config digest, and
  only on a parsed-config miss reads, digest-checks, and parses the config blob
  before repopulating the memory cache. Tag and digest references to the same
  manifest share that parsed config. Local OCI bundles read their config from
  the bundle instead.

For a new disk using a full reference such as
`docker.io/library/alpine@sha256:<64 hex digits>`, an exact verified-cache hit
uses a nonblocking read before parsing the reference or preparing a shared pull.
It retrieves the manifest and blob storage together, then builds the image
handle after releasing the lock. A busy lock or cache miss follows the usual
resolution path, including its cache recheck inside the shared pull.
Short references still follow registry search order, and tags still refresh.

Verified manifests are immutable shared `Arc` values. The cache, waiting pulls,
and image handles reuse their layer metadata, DiffIDs and strings without deep
copies. Warm reads still update the existing 128-entry cache's LRU order.

Through the image store, removing or replacing an index entry invalidates its
in-memory entry and any cached references that depend on it as a digest alias.
When a cached layer is missing or fails verification during a lookup or pull,
manifests in memory that use it (and their cached configs) are evicted so the
next lookup checks disk again; the layer file on disk is replaced atomically
only after a verified re-download. Direct edits to the files or index outside
the store are not tracked; restart the process to clear the in-memory cache
after such changes.

## Registry tags and catalog aliases

A registry tag is an upstream name for a manifest digest. A BoxLite alias is
an organization-scoped catalog binding to a recorded version. A successful
registry pull seeds an alias using the tag it resolved; later pulls never
silently replace that binding.

REST image handles expose `create_alias(name, alias, digest)` and
`delete_alias(name, alias)`. Creation rejects every existing name with
`AlreadyExists`, including requests for the same digest. Changing a binding
requires explicit deletion followed by creation. Deletion leaves versions and
existing boxes unchanged; neither operation updates the upstream registry.

Registry credentials are managed through `runtime.images.registries` in Python
and Node, `runtime.images()?.registries()?` in Rust and `images.Registries()` in
Go. Embedded runtimes use their configured image registry logins instead.
