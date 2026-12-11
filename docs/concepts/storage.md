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

For disk-based rootfs, BoxLite offloads QCOW2 COW child creation to a blocking worker thread. It sizes a sparse temporary file (`.tmp.*`), writes only the QCOW2 v3 header, backing-path prefix, refcount table entry, and refcount block, and atomically renames it into the box directory; unwritten L1 regions read as zeros so all initial reads fall through to the canonical base ext4 image.

The minimal guest rootfs is cached separately from the container rootfs. BoxLite checks
artifact metadata (size, modification time, and inode, plus device and change time) to
reuse an unchanged guest rootfs without rereading and validating the binaries or
rebuilding the ext4 image. A cache miss triggers full artifact validation and a rebuild.

### ext4 image disk cache

`ImageDiskManager` maintains an in-process `ImageDiskInfo` cache keyed by image digest. On a cache hit, it validates the cached file with a single `stat` (`is_file`, `dev`, `ino`, `ctime`, `mtime`, and `len`) outside any lock and returns the cached canonical path and byte length directly, avoiding repeated `canonicalize()` and metadata syscalls during COW child creation. On a miss or metadata change, it reads metadata and resolves the canonical path outside any lock, then removes or updates the cache entry under a brief write lock.

On a cache miss, concurrent requests in the same process for the same image
digest and reserved disk space share one in-flight ext4 build. Once the build
installs the disk in the cache, waiting requests reuse it. Cache hits and builds
for other image digests or reserve sizes do not wait for that build.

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

Guest filesystem freezing is best effort. Because the writable ext4 container rootfs mounts with `data=writeback`, a snapshot or clone taken after a freeze failure (falling back to `SIGSTOP`-only copy) can replay journal metadata pointing to stale data blocks for non-fsynced buffered writes; fsynced writes remain durable. Snapshot restore requires a stopped box.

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

## Box archive format

A `.boxlite` export is a zstd-compressed tar archive. The first member must be a
file-content `manifest.json` entry (at most 1 MiB on both export and import) so
a streaming reader can validate the manifest before creating the extraction
directory or unpacking any payload. Version 8 archives carry full VM memory and
device state checkpoints and require `memory_checkpoint` metadata; versions 1–7
omit it.

`memory_checkpoint` records `memory_size_bytes`, lowercase `engine` (e.g.
`"libkrun"`), checkpoint `platform`, `container_id`, `vmstate_checksum`,
`vmstate_size_bytes`, and `guest_rootfs_checksum`, plus an optional
`outbound_disabled` flag (defaulting to `false`, recording whether outbound
traffic was blocked without removing the saved network device). Trusted local
import checks `engine` and `platform` against the target engine and host before
extracting disk members (fail-closed) and rejects untrusted uploads. The
version 8 payload includes `vmstate.krun` (VM memory and device state) and
`guest-rootfs.ext4` (the guest root filesystem) alongside the container disk, and
requires the manifest's `container_disk_checksum`.

Import validates and installs disks and checkpoint artifacts into an isolated
`import-staging-*` directory under the runtime `temp_dir` (separate from the
archive extraction tree) so extra archive members cannot leak into the box home.
Imported v8 boxes are provisioned in `Configured` state with
`pending_memory_restore = true` and `checkpoint/{vmstate.krun,guest-rootfs.ext4}`
staged. On runtime startup recovery, a live shim adopts and clears
`pending_memory_restore` without deleting staged files; an unstarted
`Configured` or `Failed` box without a PID file keeps its staged checkpoint; and
an aborted or exited restore clears `pending_memory_restore` and removes
`checkpoint/`.

Full checkpoint export rejects boxes configured with `secrets` before capture.
Under disk and lifecycle `OwnedLockGuard` admission, capture reads persisted
`outbound_state` to reject pending outbound network revisions, then runs
`CaptureCheckpoint` over `vmm.sock` and `guest_session.reset()` inside a
detached task owning both locks and `export-ckpt-*` staging so caller
cancellation cannot release locks or delete staging while the shim is paused.
Once the VM resumes, finalization computes `container_disk_checksum`,
`vmstate_checksum`, and `guest_rootfs_checksum` in parallel (`std::thread::scope`)
and writes the v8 archive with `outbound_disabled` derived from the captured
outbound policy.

`vmstate_checksum` uses a 64 KiB block-aligned canonical sparse digest
(`sparse-sha256:<hex>`): it hashes the domain prefix
`boxlite-sparse-sha256-v1\0`, the little-endian `u64` logical file length, and
each non-zero 64 KiB block (`offset (u64 LE) || len (u32 LE) || bytes`, where an
unaligned trailing block encodes its actual byte length), skipping all-zero
blocks so sparse files with holes and solid zero-filled files of the same
length produce identical digests. `container_disk_checksum` and
`guest_rootfs_checksum` use `sha256:<hex>`.

## Home directory

BoxLite keeps boxes, images, and its database under `~/.boxlite` by default. The directory's
layout is in [File formats](../reference/file-formats.md#home-directory).

The SQLite database uses write-ahead logging (WAL) with `synchronous=NORMAL`.
SQLite syncs at checkpoints rather than on every WAL commit, reducing write
latency. The database remains consistent and commits survive an application
crash, but a host crash or power loss can roll back recent commits.
