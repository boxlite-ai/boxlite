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

## Application snapshot COW chains

Boxes fast-restored from an application snapshot template (see
[Native VMM engine](../guides/native-vmm.md#application-level-snapshot-fast-create))
use a three-layer copy-on-write chain for the container root disk (`vda`):

```text
boxes/{box-id}/disks/disk.qcow2                     # Per-box writable COW layer
  └─▶ app-snapshots/roots/{key}-{gen_uuid}/root.qcow2 # Immutable generation layer (mode 0400, 0700 dir)
        └─▶ images/disk-images/{base}.ext4          # Shared immutable image ext4 base
```

- The immutable intermediate layer `app-snapshots/roots/{key}-{gen_uuid}/root.qcow2`
  is captured and published only by lazy template pre-warming on the runtime's
  first `create()` / `get_or_create()` call, configured via
  `BOXLITE_APP_SNAPSHOTS` (see
  [Configuration](../reference/configuration.md#boxlite_app_snapshots)). After a
  temporary builder box completes cold
  boot and any configured `warmup_cmd` succeeds, BoxLite resets the guest
  session (20 ms drain) and runs `pause -> save -> copy disk.qcow2 -> resume`
  (copying the builder's `disk.qcow2` to a staging file in the builder's temp
  directory while paused), publishing `root.qcow2`, `state`, and `memory` into
  an exclusive `roots/{key}-{gen_uuid}/` directory only after a successful
  resume and then stopping and removing the temporary builder box (torn down on
  both success and failure paths). The published layer therefore captures both
  container startup and `warmup_cmd` writes.
- Each restored box writes only to its own `disks/disk.qcow2`; the immutable
  generation directory referenced by `meta.json`'s `generation_dir` contains
  `root.qcow2`, `state`, and `memory` (all mode `0400` inside a `0700`
  directory under `roots/`). Giving each generation its own `0700` directory
  ensures jailed `bwrap --ro-bind` of the backing file's parent directory
  exposes only that single generation, never other templates or generations.
  Private template directories (`mode & 0o077 == 0`, created as `0700`) and
  files (`0400`) must be non-symlink entries and, on Unix, owned by the current
  effective UID (`uid == geteuid()`); this check never applies to shared parent
  directories such as `/tmp`.
- Replacing a corrupted `app-snapshots/{key}/` directory only atomically
  switches `{key}/meta.json` to a new generation, and changing `warmup_cmd`
  produces a new key directory. Neither operation modifies or deletes older
  generation directories (`roots/{key}-{gen_uuid}/`), so concurrent restores
  cannot tear across generations and existing stopped boxes keep their recorded
  backing file intact and continue to restart safely.
- Diskless native application-snapshot boxes boot from the built-in initramfs
  embedded in `boxlite-shim` with no `/dev/vdb` guest rootfs disk; when a
  template metadata record carries optional `guest_rootfs_path` /
  `guest_rootfs_bytes`, restore validation verifies that file exists with the
  recorded byte length.
- Because stopped restored boxes keep their
  `app-snapshots/roots/{key}-{gen_uuid}/root.qcow2` file as their backing
  layer, remove those boxes before deleting the template root or its `roots/`
  directory. See
  [File formats](../reference/file-formats.md#application-snapshot-templates)
  for the template layout.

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

## Box archive formats

BoxLite exports boxes as `.boxlite` archives using zstd-compressed tar (with
v1 plain tar compatibility). The first archive member must be a regular file
named `manifest.json` (read and write limit: `1 MiB`). Import preflights the
manifest before creating a temporary extraction directory and rejects duplicate
`manifest.json` entries, non-file members, and path traversal.

Disk and full memory archives use independent version numbers.
Full checkpoints preserve the saved outbound rules in `box_options`.
Older readers may ignore `deny_net` and allow traffic the saved policy would deny.

Disabling outbound traffic on a running Box keeps its network device
attached. A full checkpoint records this block separately in
`memory_checkpoint.outbound_disabled`.

Tagged disk manifests omit top-level `"version"`, so readers that require
it reject these archives. Bare `"version": 8` remains reserved for a full
checkpoint draft. Any `"memory_checkpoint"` field on a tagged disk manifest,
including `null`, is a format error.

1. **Disk-only archives** (`LiteBox::export(ExportOptions::default(), ...)` and disk checkpoints):
   - Versions `1`–`7` use a top-level integer `"version": 1..=7`. For ordinary
     policies, export selects a version from `3` through `7` based on the box configuration.

     | Version | Key format / feature |
     |---------|----------------------|
     | `1` | Plain tar archive |
     | `2` | Zstd-compressed tar with SHA-256 disk checksum |
     | `3` | `box_options` in manifest |
     | `4` | Capability policy |
     | `5` | Published ports |
     | `6` | Fractional CPUs |
     | `7` | Managed/typed mounts |

   - `box_options` stores the last committed `cpus` and the optional `max_cpus`
     without changing the archive version. After a resize, the copy records the
     original ceiling even if it was implicit. Older readers can ignore
     `max_cpus` and lose that ceiling when they re-export the box.

   - Extended outbound policies use `"format": "disk"` and `"format_version": 8`.
     Export writes both lists for enabled networking, including an empty deny list
     for new port or IPv6 rules. Import requires complete network options.

2. **Full memory checkpoint archives** (`ExportOptions::full()` / `include_memory: true`):
   - Use `"format": "full"` and `"format_version": 1`
     (`FullCheckpointManifest::FORMAT_VERSION = 1`), omit top-level `"version"`
     and `"guest_disk_checksum"`, and require `"box_options"` and
     `"memory_checkpoint"`.
   - `memory_checkpoint` records `memory_size_bytes` (logical size of
     `memory`), lowercase `engine` (`"native"`), checkpoint `platform`,
     `container_id`, `state_checksum`, `state_size_bytes`, `memory_checksum`,
     optional `guest_rootfs_checksum` (present for disk-backed guest rootfs
     checkpoints; omitted for initramfs native checkpoints whose rootfs lives in
     guest memory), and an optional `outbound_disabled` flag (defaulting to
     `false`). The `format: "full"` archive payload packs `disk.qcow2`,
     `state`, `memory`, and optionally `guest-rootfs.ext4` in that order after
     the leading `manifest.json`.
   - `memory_checksum` uses a 64 KiB block-aligned canonical sparse digest
     (`sparse-sha256:<hex>`): it hashes the domain prefix
     `boxlite-sparse-sha256-v1\0`, the little-endian `u64` logical file length,
     and each non-zero 64 KiB block (`offset (u64 LE) || len (u32 LE) || bytes`,
     where an unaligned trailing block encodes its actual byte length), skipping
     all-zero blocks so sparse files with holes and solid zero-filled files of
     the same length produce identical digests. `container_disk_checksum`,
     `state_checksum`, and `guest_rootfs_checksum` use `sha256:<hex>`.
   - **Trusted import preflight and staging:** During import, `manifest.json` is
     preflighted in memory before extracting payload members. Legacy draft bare
     `"version": 8` manifests or legacy `version`-based manifests carrying a
     non-null `"memory_checkpoint"` are rejected fail-closed with `Unsupported`
     (and `"format": "disk"` manifests with any `"memory_checkpoint"`, including
     `null`, are rejected as a format error). For `"format": "full"` archives,
     import verifies non-empty `container_disk_checksum`, `state_size_bytes > 0`,
     `memory_size_bytes > 0`, `ArchiveImportPolicy::Trusted` (untrusted uploads
     are rejected with `Unsupported`), `"native"` engine/platform compatibility
     (rejected for unsupported engines/platforms; nested virtualization is
     allowed for trusted Linux x86_64 Native imports while untrusted remote
     imports remain rejected),
     the `sha256:` prefix on `state_checksum`, and the `sparse-sha256:` prefix
     on `memory_checksum` before extracting, checking logical sizes of `state`
     and `memory`, and verifying checksums (`disk.qcow2`, `state`, `memory`,
     and `guest-rootfs.ext4` when `guest_rootfs_checksum` is present) in
     parallel. When `guest_rootfs_checksum` is omitted, an unexpected
     `guest-rootfs.ext4` member is rejected fail-closed.
   - **Isolated staging, DB restore latch, and offline fencing:** Extracted
     `disk.qcow2`, `state`, `memory`, and (when present) `guest-rootfs.ext4` are
     staged inside
     an isolated `import-staging-*` directory under the runtime `temp_dir` so
     extra archive members cannot leak into `box_home`. No disk receipt file is
     written; the box is provisioned in `Configured` status with
     `pending_memory_restore = true` and `rootfs_initialized = Some(true)`.
     Before a shim reads its launch configuration, `BoxStore::consume_memory_restore`
     atomically clears `pending_memory_restore` and records `pid` inside an
     `IMMEDIATE` SQLite transaction under `PRAGMA synchronous=FULL`. During
     startup recovery, `recover_single_box` isolates per-box errors, classifies
     live vs. dead/reused PIDs via `PidFileReader` fingerprints, fences live
     uncommitted checkpoint shims as `Paused`, and deletes stale `checkpoint/`
     directories only after persisting DB state. Offline disk mutations
     (snapshots and clones) reject boxes with `pending_memory_restore`,
     `Paused` status, or a live shim on a non-`Running` row.
   - **Cancel-safe full checkpoint export (`format: "full"`):** Full checkpoint
     export rejects boxes configured with `secrets` before capture. The Runtime
     holds disk and lifecycle admission, checks for pending outbound revisions,
     queries `vm.list_mounts()` before sending `Pause` (rejecting non-empty
     active hot mounts with `Unsupported`, allowing empty results and
     `VmmError::Unsupported`, and failing closed on any other error), and
     freezes copy options. Reattached detached boxes automatically attach live
     state before capture. At export time, `validate_export_disks` validates the
     writable container disk (`vda`), its backing chain against managed
     directories (`bases/`, `images/disk-images/`, and
     `app-snapshots/roots/<gen>/root.qcow2`, including any configured custom
     root), and `checkpoint/guest-rootfs.ext4` (`vdb`, matched against persisted
     `active_guest_rootfs` topology) with `O_NOFOLLOW`, clean absolute paths (no
     `.` or `..`), canonical direct-child containment, `(dev, ino)` cycle/alias
     checks, and a depth limit of 64, retaining the validated backing file
     descriptors for the duration of the export transaction. Capture runs a
     serialized `Pause -> Save -> Resume` sequence over
     the host-only `vmm.sock` control channel: while paused, the shim writes
     dual checkpoint artifacts to `tmp/checkpoint/{state,memory}`, and the
     Runtime verifies `tmp/checkpoint` as a real directory (`O_NOFOLLOW`),
     opens both files with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, checks that
     both are non-empty regular files owned by the current effective UID with
     distinct inodes, and copies `vda` and `vdb` before sending `Resume`. A
     host-side RAII guard removes `tmp/checkpoint` and sends best-effort
     `Resume` (expecting `VmReply::Resumed`) on error or cancellation, without
     resending `Resume` if the explicit `Resume` call already failed or
     panicked. If post-pause capture fails and `Resume` also fails (including
     `Save` timeout, mismatched reply, or explicit `Resume` failure), the
     Runtime does not kill the VM; while still holding admission locks it
     fences both in-memory and persisted state to `Paused` so subsequent
     `exec`, `export`, and `clone` calls are rejected until an explicit `stop()`
     cleans up the box. That fence holds only when persistence succeeds; if
     persistence fails, the previous persisted and in-memory state is preserved
     and the Runtime returns an error reporting both failures. After `Resume` succeeds, the Runtime
     removes `tmp/checkpoint`, copies both opened descriptors into staging, and
     flattens the copied container disk using the validated backing file
     descriptors retained for the export transaction. The
     blocking worker retains admission through guest channel reset even on
     cancellation. Finalization computes checksums in parallel: diskless full
     checkpoints record three checksums (`container_disk_checksum` for
     `disk.qcow2` and `state_checksum` for `state` with `sha256_file`;
     `memory_checksum` for `memory` with `sparse_sha256_file`), and checkpoints
     with `vdb` add the fourth (`guest_rootfs_checksum` for `guest-rootfs.ext4`
     with `sha256_file`). It then derives `outbound_disabled` from the
     captured policy, writes a `format: "full"` (`format_version: 1`) archive
     with `engine: "native"` to a temporary file, and syncs it; only the
     still-polling caller atomically renames the completed archive into place.
   - **Platform enablement and jailed restore:** On Linux x86_64 builds with
     the `native` feature, full checkpoint export and cross-box restore are
     enabled under platform `"linux-x86_64-kvm"` for both unjailed
     (`jailer_enabled = false`) and jailed (`jailer_enabled = true`) boxes when
     Linux cgroup v2 is available. Jailed restore requires an absent or empty
     per-box `cgroup.procs` before spawn, disables silent cgroup degradation
     during sandbox setup, and waits for `cgroup.procs` to drain before
     committing `Stopped` from `Paused`. Non-Linux hosts, cgroup v1,
     non-directory/symlinked/unreadable/incomplete cgroup paths, non-empty
     process trees, other engines, and other platforms fail closed. For nested
     virtualization on Linux x86_64 Native, V5 snapshots store per-vCPU VMX/SVM
     state (`X86NestedState`), `RestoreConfig.nested_virtualization` must match
     the snapshot, VMX/SVM snapshots without `nested_state` (including V2/V3/V4)
     fail closed, and the target host must enable matching-vendor nested KVM
     with sufficient `KVM_CAP_NESTED_STATE` capacity. See the
     [VM control contract](../contributing/architecture/vmm/README.md).

**Fail-closed rejection rules:**

| Condition | Behavior |
|-----------|----------|
| Unknown or out-of-range version / `format_version` | Rejected during manifest preflight |
| Mixed, partial, duplicate, or `null` discriminator fields (`format`, `format_version`, `version`) | Rejected during manifest parse/preflight |
| Cross-format input (feeding a `"full"` archive to disk-only import or a disk-only archive to `FullCheckpointManifest`) | Rejected during manifest preflight |

**Importer version boundaries for `full/1` and `"format": "disk"` (`>= 8`):**

- **`<= v0.15.0`:** Extracts the full archive payload into a temporary directory before reading `manifest.json`; `"format": "full"` (`full/1`) and `"format": "disk"` (`>= 8`) still fail closed due to the missing required `"version"` field, but only after consuming temporary disk space to extract the payload.
- **`v0.16.0`–`v0.16.3` (`#3104`):** Earliest importers to skip payload extraction on unsupported manifests—creates a `TempDir` and extracts the leading `manifest.json`, then validates immediately and fails on missing `"version"` without extracting trailing `disk.qcow2`, `state`, `memory`, or `guest-rootfs.ext4` (`v0.16.3` tag is commit `73c5adc195`, which precedes `#3368`).
- **Importers from #3368 (`cef3f950a`) before tagged disk support** preflight the manifest in memory. They reject full and tagged disk archives before creating a temporary directory or writing files.
- **Importers with extended outbound support** accept tagged disk version 8 and untagged versions 1–7. Disk-only imports reject full archives and bare version 8 during preflight. REST upload endpoints buffer the upload in a temporary file before calling the importer.

## File copy conflicts

For a single-file upload, the guest replaces the destination only after the
archive and input stream finish successfully. An extra entry, truncated file,
or reported stream failure leaves the original file intact. The new file needs
space alongside the old one until replacement. Both host and guest must support
upload cancellation to propagate a source failure after the archive end marker.

Directory uploads publish each completed file separately. A later failure can
leave earlier files in place. Download a regular file or directory instead of a
FIFO, device or socket. A failed download can leave an incomplete archive at
the receiver. Discard it if the transfer reports an error.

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

Before a host-to-box upload, REST runtimes probe `GET /v1/config` for
`file_upload_chunks_enabled` and cache the response per client. When supported,
host-to-box uploads stream in server-sized chunks and forward `overwrite=false`;
when `/v1/config` returns `404`, the capability is absent or `false`, or the
server returns `501`, `overwrite=true` falls back to `PUT /files` while
`overwrite=false` is refused as unsupported so older runners never silently
replace files.
REST copy-out currently extracts with overwrite enabled and does not enforce
`CopyOptions::no_overwrite()`.

## Home directory

BoxLite keeps boxes, images, and its database under `~/.boxlite` by default. The directory's
layout is in [File formats](../reference/file-formats.md#home-directory).

The SQLite database uses write-ahead logging (WAL) with `synchronous=NORMAL`.
SQLite syncs at checkpoints rather than on every WAL commit, reducing write
latency. The database remains consistent and commits survive an application
crash, but a host crash or power loss can roll back recent commits.
