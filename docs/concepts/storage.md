# Storage

## Rootfs preparation

The rootfs builder assembles a container filesystem from OCI image layers:

```text
Image Layers          Rootfs Builder              Box Rootfs
┌─────────┐          ┌─────────────┐          ┌─────────────┐
│ Layer 1 │────┐     │             │          │ /bin        │
├─────────┤    │     │  Extract &  │          │ /etc        │
│ Layer 2 │────┼────▶│   Overlay   │─────────▶│ /usr        │
├─────────┤    │     │             │          │ /var        │
│ Layer N │────┘     └─────────────┘          │ ...         │
└─────────┘                                   └─────────────┘
```

**Key operations:**

- Layer extraction and overlay mounting
- DNS configuration injection
- Copy-on-write snapshot creation

The minimal guest rootfs is cached separately from the container rootfs. BoxLite checks
artifact metadata (size, modification time, and inode, plus device and change time) to
reuse an unchanged guest rootfs without rereading and validating the binaries or
rebuilding the ext4 image. A cache miss triggers full artifact validation and a rebuild.

### ext4 image disk cache

On a cache miss, concurrent requests in the same process for the same image
digest and reserved disk space share one in-flight ext4 build. Once the build
installs the disk in the cache, waiting requests reuse it. Cache hits and builds
for other image digests or reserve sizes do not wait for that build.

The runtime publishes the resulting read-only ext4 file into the same local immutable cache used for Runner checkpoint disks. SQLite records an image version by repository, ordered layer digests and reserved space. Its manifest identifies the exact ext4 file by SHA-256 and size.

A Box records its parent version and OCI launch configuration together and writes to its own qcow2 child. Restart verifies the cached parent and reuses the recorded configuration even if the image tag moved after a failed boot. The runtime finishes installing a staged child after an interrupted commit before opening the disk.

### Runner disk pressure and cold storage

The Go Runner records successful uses of ext4 image disks and standalone checkpoint qcow2 parents under `work/immutable-cache/access` in its home directory. Records are keyed by repository or checkpoint scope and content digest, so two Boxes using the same disk advance one access sequence. The order survives Runner restarts, including uses recorded before a cold store is configured.

A start, offline export, or guest operation that wakes a stopped Box prepares its exact disk. Commands on a running Box use its already-open parent.

At the high watermark it considers the oldest eligible files first and checks filesystem usage after each candidate. It stops at the low watermark or reports insufficient reclaimable data.

The Runner uses a single cold store for ext4 images and disk checkpoints. Images upload under the configured prefix, scoped by repository and SHA-256.

Checkpoints retain the verified archive version consumed by the original download. [ColdStore interface](../../apps/runner/pkg/storage/cold_store.go)

An archive version can have a source reference, a cold reference, or both. Deleting a checkpoint releases its source reference.

A successful release leaves the bytes available whenever the other reference exists. Releasing the last reference deletes only the pinned version.

| Backend | Immutable version | Concurrent reference changes |
| --- | --- | --- |
| GCS | Object generation | Cold metadata and a temporary hold protect the data. Updates and deletes check the observed metageneration. |
| Versioned S3 | Object VersionId | Each data version has a small `refs.json`. Writers conditionally create or replace it and reload after a conflict. |

For example, the API pins version A and starts releasing the source. If the Runner registered its cold reference first, A remains recoverable.

If the API marked A for deletion first, the Runner keeps its local disk. A replacement version B remains independent.

The S3 terminal record remains after deleting A. A retry can finish the same deletion after a lost response or restart. The service identities and bucket lifecycle must preserve managed versions and live reference records.

SQLite records the recoverable object version before the file is unlinked. Open leases, active or uncertain Boxes and additional hard links protect a file from eviction. A stopped Box reopens its original parent at the same path, including when an offline export needs it.

On a cold miss, concurrent readers of the same scoped member share the fetch. The runtime verifies the restored member's length and SHA-256 before publishing it. The Box's writable child stays on its Runner.

The native runtime checks leases and backing chains. The Runner chooses candidates and owns cold-store I/O.

Downloads and extracted checkpoint disks share a staging directory on the cache filesystem. At startup the Runner removes abandoned stages and preserves those locked by another live transfer.

```text
Runner sweep       Check leases and known backing chains
       │
       ├─▶ Store   Protect the exact object version
       ├─▶ SQLite  Record the protected version
       └─▶ Disk    Recheck readers and backing chains, then unlink if idle

Go prepares Box ─▶ Rust returns the exact parent
                   ├─ Local hit  ─▶ Open and record the use in Go
                   └─ Cold miss ─▶ Go fetches the recorded version
                                   Rust verifies and installs it before the Box opens its disk
```

A Box that opens the parent during upload keeps the file through its read lease. A checkpoint with another owner's temporary hold stays local.

Under pressure the Runner reports protected and released allocated bytes for each disk type. It counts shared inodes once per sweep.

## Volume management

When neither volumes nor mount specs are configured, BoxLite skips volume resolution,
including volume lookups and user mount setup.

**Supported volume types:**

| Type           | Description              | Use Case                             |
|----------------|--------------------------|--------------------------------------|
| **virtiofs bind** | Caller-selected host directory or file | Sharing a specific host path with a box |
| **Named local volume** | BoxLite-managed directory shared over virtio-fs | Persistent data shared independently of box lifecycle |
| **QCOW2 disk** | Copy-on-write disk image | Box-private root filesystem, kept while the box exists |

Named volume identity and payload are separate: `{volume-id}/.metadata.json` stores id, name, and
creation time, while only `{volume-id}/_data/` is exposed to the guest. Box configuration stores the
canonical id rather than the host path. Volume removal is blocked while any persisted box
configuration references that id. See [Mounting volumes](../guides/volumes.md).

**QCOW2 features:**

- Thin provisioning (allocate on write)
- Snapshot support
- Shared base images across Boxes

When BoxLite creates a container rootfs COW child, it writes the QCOW2 header
without calling `fsync`, so box startup does not wait for a disk flush. The OS
page cache retains completed writes across an application crash, but a host crash
or power loss before writeback can lose the new header.

## Online disk snapshots

A local libkrun box can take a snapshot of its managed ext4 container disk while it runs.
BoxLite attempts to freeze guest filesystems, sends `SIGSTOP` to the shim, and
copies the writable QCOW2 layer to `snapshots/<name>/disk.qcow2` before sending
`SIGCONT`. The box continues to write its original disk.

Online copies share the source disk's existing backing images. Administrators must
keep those images available and read-only for the lifetime of the snapshot.

Guest filesystem freezing is best effort. Snapshot restore requires a stopped box.

An interruption before registration in SQLite can leave a snapshot directory
behind. Online and stopped snapshot creation both reject an existing directory
with the requested name, even if the directory has no snapshot record.

## Online disk clones

Cloning a running box uses the same QCOW2 copy operation. A batch shares one
base copy under `bases/`, and each clone writes to its own COW layer. The source
box resumes writing its original disk before the base and clones are registered.

```text
Attempt guest freeze → SIGSTOP → synchronous QCOW2 copy → SIGCONT → thaw if frozen
```

On a single-threaded Tokio runtime, other tasks on that thread wait for the copy to finish.

Removing a box can reclaim its clone base when no registered box or managed
disk still uses it. A clone being registered or an incomplete disk check leaves
the base in place. If the batch fails before any clone registers, the base can
remain on disk.

## File copy conflicts

With `CopyOptions::no_overwrite()`, local copies add new files into existing
directories and reject existing files, symlinks, and incompatible entry types.
Existing bytes and directory metadata are preserved. Entries written before a
later conflict remain; extraction does not roll back the archive. Directories
created during extraction still receive permissions from later directory headers.

Guest extraction hands each object this copy creates to the box user the moment
it is created, by path. Objects that predate the copy keep their owner; existing
directories retain their ownership, and with `overwrite=false` their permissions
too. An archive's `./` header preserves an existing destination's permissions
when overwrite is false. A failed creation never changes ownership of the object
that occupied the name.

The upload trusts the box's own workload: ownership and permissions are applied
by path at creation, the way GNU tar and `docker cp` extract. A workload that
concurrently replaces a directory on the upload path can therefore redirect a
late metadata update onto its own replacement; uploads keep earlier writes after
a conflict. Request paths follow image directory symlinks such as
`/lib -> /usr/lib`.

REST runtimes refuse copy-in with `overwrite=false` when runner support cannot
be established. This prevents older runners from silently replacing files.
REST copy-out currently extracts with overwrite enabled and does not enforce
`CopyOptions::no_overwrite()`.

## Home directory

BoxLite keeps boxes, images, and its database under `~/.boxlite` by default. The directory's
layout is in [File formats](../reference/file-formats.md#home-directory).

The SQLite database uses write-ahead logging (WAL) with `synchronous=NORMAL`.
SQLite syncs at checkpoints rather than on every WAL commit, reducing write
latency. The database remains consistent and commits survive an application
crash, but a host crash or power loss can roll back recent commits.
