# Linux virtio-fs data flow

The experimental native VMM exposes multiple host directories through one virtio-fs device. The opt-in native adapter translates runtime shares into `VmConfig.filesystem` and sends matching aggregate guest mount instructions; libkrun remains the default engine.

## Configuration and mounting

```mermaid
flowchart TD
    A["BoxOptions.volumes: Vec<VolumeSpec>"] --> B["resolve_user_volumes: Vec<ResolvedVolume>"]
    B --> C{"subpath"}
    C -->|None| D["Authorized host directory"]
    C -->|Some filename| E["Stage one file per export directory"]
    E -->|rw| F["Hardlink to original inode; EXDEV fails"]
    E -->|ro| G["Startup copy; separate inode"]
    D --> H["ContainerVolumeManager"]
    F --> H
    G --> H
    H --> I["GuestVolumeManager: FsShareEntry + BlockDeviceEntry"]
    H --> J["ContainerMount: target, subpath, ownership"]
    I --> K["build_vmm_config: FsShares + BlockDevices"]
    K --> L["InstanceSpec: selected runtime engine"]
    I --> M["build_aggregate_mounts: AggregateMountConfig"]
    M --> N["exports: FsShares; device_tag"]
    M --> O["guest_mounts: Vec<VolumeConfig>"]
    L -->|Native adapter| P["VmConfig.filesystem: FsConfig"]
    L -->|Libkrun| X["Per-tag filesystem devices"]
    P --> Q["Vec<FsShareConfig>: name, path, read_only"]
    Q --> R["add_all → add_filesystem → Fs"]
    O --> S["protobuf Volume / VirtiofsSource"]
    S --> T["plan: Root, Bind, Legacy"]
    T --> U["One mount at /run/boxlite/virtiofs/0"]
    U --> V["Bind export_key to resolved guest destination"]
    V --> W["Read-only remount; MountedVolumes rollback ownership"]
    W --> J
```

Device tag identifies the device; export key selects a child of its synthetic root; logical tag resolves legacy guest paths. Host paths stay in host configuration. Directory exports retain their own read-only policy. A single-file export contains only the staged file; the existing container subpath binding selects that file at the requested container destination.

`build_aggregate_mounts` requires existing, disjoint export roots. It resolves
symlinks and rejects equal roots or either direction of directory containment,
regardless of read-only flags, naming both conflicting export keys. A share
must not become reachable through another export with different policy or
isolation boundaries.

Native stages each file in `user-volumes/<tag>/` beside `shared/` in the box
directory. The shim gets access to that tag directory with the mount's write
policy. On retry, the host unlinks staged copies and hard links left inside
SHARED before exporting it.

Unexpected staging entries block startup so they cannot become reachable
through SHARED. The configuration-time check cannot detect concurrent host
namespace changes or aliases introduced by bind mounts.

Libkrun stages single files under `shared/user-volumes/<tag>`. Both engines
use writable hard links and read-only startup copies.

Legacy builders leave aggregate identity fields empty, so the guest mounts
those batches in input order. Only batches carrying `device_tag` or `export_key`
enter the aggregate planner, which rejects malformed identities.

## Data structures and ownership

Solid lines in the diagram below represent ownership; dashed lines represent
ID-based lookup or configuration translation. The aggregate layer and Linux backend maintain separate ID
spaces. Requests acquire an `Arc` and release the mapping lock before performing
host I/O. The native adapter converts `InstanceSpec.fs_shares` into `FsConfig`
before VM device registration. Engine selection remains explicit; the ownership
diagram does not imply that native is the product default.

```mermaid
classDiagram
    class AggregateMountConfig {
        String device_tag
        FsShares exports
        Vec guest_mounts
    }
    class FsConfig {
        String tag
        Vec shares
    }
    class FsShareConfig {
        String name
        PathBuf path
        bool read_only
    }
    class Fs {
        bytes config
        u64 features
        Server server
        Option activation
    }
    class AggregateFs {
        Vec shares
        Mutex state
    }
    class AggregateState {
        BTreeMap nodes
        BTreeMap local_ids
        BTreeMap identities
        BTreeMap handles
        u64 next_node
        u64 next_identity
        u64 next_handle
    }
    class Export {
        CString name
        u64 root
        bool read_only
    }
    class NodeRecord {
        u64 lookups
        u64 opens
    }
    class Node {
        u64 global
        u64 identity
        usize share
        u64 local
        bool root
    }
    class Handle {
        u64 inode
        u64 local
        bool directory
        u32 flags
    }
    class PassthroughFs {
        InodeAltKey root_key
        File proc_self_fd
        uid_t my_uid
        gid_t my_gid
        Mutex state
    }
    class LinuxState {
        MultikeyBTreeMap inodes
        BTreeMap handles
        u64 next_inode
        u64 next_handle
    }
    class InodeRecord {
        u64 lookups
        u64 opens
        u64 inflight
    }
    class InodeData {
        u64 inode
        File file
    }
    class InodeAltKey {
        u64 ino
        u64 dev
        u64 mnt_id
    }
    class HandleData {
        File file
        bool directory
        bool writable
        Mutex position
    }
    FsShares ..> FsConfig : "Native adapter copies exports"
    FsConfig *-- FsShareConfig
    FsConfig ..> Fs : "Build device"
    Fs *-- AggregateFs : "Owned by Server"
    AggregateFs *-- Export
    AggregateFs *-- AggregateState
    AggregateState *-- NodeRecord
    AggregateState o-- Handle : "Arc"
    NodeRecord o-- Node : "Arc"
    Handle o-- Node : "Arc"
    Export o-- PassthroughFs : "Arc"
    Node o-- PassthroughFs : "Arc"
    PassthroughFs o-- InodeData : "Root Arc"
    PassthroughFs *-- LinuxState
    LinuxState *-- InodeAltKey
    LinuxState *-- InodeRecord
    LinuxState o-- HandleData : "Arc"
    InodeRecord o-- InodeData : "Arc"
    HandleData o-- InodeData : "Arc"
```

`Buffers` owns a `VecDeque<VolatileSlice>` view of the currently validated
descriptors and tracks remaining and consumed lengths; `Reader` and `Writer`
wrap it. `ActivationContext` owns RAM, queues and the interrupt interface and
is held by `Fs` during activation. `MountedVolumes(Vec<PathBuf>)` records mounts
created for the current guest aggregate batch and unmounts them in reverse order
unless committed. Legacy configurations return an empty guard that does not
take over cleanup of legacy mounts. The host owns the staged entries and the
original files.

## Device requests and replies

```mermaid
flowchart TD
    A["Guest syscall → Linux VFS/FUSE"] --> B["InHeader + opcode body + payload"]
    B --> C["Guest RAM descriptor chain: readable request, writable reply"]
    C --> D["MmioTransport: QueueNotify"]
    D --> E["WorkerControl generation → DeviceEvent::QueueKick"]
    E --> F["Fs.activation: ActivationContext"]
    F --> G["VirtQueues::drain: DescriptorChain"]
    G --> H["request_buffers: Reader + Writer"]
    H --> I["Buffers: VecDeque<VolatileSlice>, available, consumed"]
    I --> J["Server<AggregateFs>::handle_message"]
    J --> K["Context + typed FUSE operation"]
    K --> L["AggregateFs: exports + Mutex<State>"]
    L --> M["Export: name, backend, read_only"]
    L --> N["nodes: global ID → NodeRecord"]
    L --> O["handles: global fh → Arc<Handle>"]
    N --> P["Arc<Node>: share index + local inode + backend"]
    O --> P
    P --> Q["PassthroughFs: root, proc_self_fd, host uid/gid, State"]
    Q --> R["InodeAltKey: ino + dev + mount ID"]
    R --> S["InodeRecord: Arc<InodeData>, lookups, opens, inflight"]
    Q --> T["HandleData: node, File, directory, writable, position"]
    S --> U["O_PATH File anchors host object"]
    T --> V["Host filesystem syscall on owned File"]
    U --> V
    V --> W["Entry / attributes / byte count / errno"]
    W --> X["Aggregate normalizes inode and handle IDs"]
    X --> Y["Server encodes OutHeader + typed reply"]
    Y --> Z["Writer → writable guest RAM"]
    Z --> AA["Completion::Used byte count → used ring"]
    AA --> AB["VirtioInterrupt → GSI → Linux driver wakes caller"]
```

The aggregate root has node ID 1. `local_ids` maps `(share index, backend inode)` to the global node ID. `NodeRecord` tracks lookup and open ownership separately. Each request retains an `Arc` while host I/O runs; a concurrent FORGET or RELEASE cannot invalidate that request. Backend identity includes the mount ID so identical inode numbers on distinct mounts do not collide. Cross-export rename/link returns EXDEV.

The aggregate root only lists the exports and stays read-only: MKDIR, CREATE,
MKNOD and SYMLINK on it return EROFS, so writable access goes through a mounted
export.

Guest-visible file identity is separate from the FUSE request node ID.
`identities` maps `(share index, host device, host inode, host mount ID)` to a
stable number used by READDIR's `d_ino` and by lookup, READDIRPLUS, getattr and
setattr attributes. Hard links within one share use the same number even after
their request nodes are reclaimed; different shares retain separate identities.
Ordinary READDIR balances its temporary backend lookup and does not acquire
guest lookup ownership. Node records and file descriptors remain reclaimable.
The scalar identity map grows with distinct host identities observed during the
session and is cleared on destroy/reset; it does not retain file descriptors.
Host inode reuse may reuse a visible identity, but never revives a stale request
node ID. Request node IDs remain independently allocated and are not reused.

Read-only mutation policy belongs to the aggregate layer. Protocol lengths, descriptor direction and predictable response capacity are checked before effects. Ordinary file opens use direct I/O, zero entry/attribute timeouts and no writeback cache. WRITE returns the actual count; FSYNC/FSYNCDIR invoke host synchronization before replying. FLUSH is separate from durability. FORGET completes with zero reply bytes.

INIT advertises `FUSE_DIRECT_IO_ALLOW_MMAP` and `FUSE_ALLOW_IDMAP` when the
guest offers extended INIT flags. Shared and private mappings therefore work:
a `MAP_SHARED` write reaches the host on `msync`, `munmap` or kernel writeback
(`MAP_PRIVATE` writes stay copy-on-write private), and a mapping sees later host
rewrites only after a direct write in the same range
invalidates its pages. The idmapped-mount flag lets the guest agent show an
export's host owner as the container user; creation requests keep accepting
only root or the host identity. A write flagged `FUSE_WRITE_KILL_SUIDGID` and
every writeback drop effective CAP_FSETID on the calling thread for the host
write, so the host kernel clears setuid and setgid bits.

MKNOD creates regular files, FIFOs and socket nodes, which accept metadata
changes; device nodes and data opens of special files are refused. SYNCFS runs
syncfs(2) on every registered export root and any retired export still retained
by live nodes or handles, using a persistent readable root descriptor per export
so `errseq_t` writeback errors stay observable across calls; one guest syncfs
costs one whole-filesystem sync per export and stalls the shared worker until
they finish. RENAME2 passes NOREPLACE, EXCHANGE and WHITEOUT to the host, which
leaves a character device with rdev 0:0 under the old name. LSEEK hands negative SEEK_DATA and
SEEK_HOLE offsets to the host. IOCTL replies EOPNOTSUPP, which the guest sees
as ENOTSUP; other unhandled opcodes reply ENOSYS for the kernel's standard
fallback.

## Ownership and cleanup

```mermaid
flowchart TD
    A["Guest initialization failure"] --> B["MountedVolumes drops"]
    B --> C["Unmount bindings in reverse order, then aggregate root"]
    D["Transport Status=0"] --> E["Stop active worker (WorkerControl::stop waits for current callback)"]
    E --> F["Fs::reset → Server::reset → FileSystem::destroy"]
    F --> G["Release handles, lookups and freeze; keep export registry alive"]
    H["VM exit or stop"] --> I["Join vCPUs → shut down virtio workers"]
    I --> J["Vm::drop unregisters guest RAM while devices still exist"]
    J --> K["Drop Fs unpublishes tag and calls AggregateFs::close"]
    K --> L["VM teardown releases backing RAM"]
```

```mermaid
sequenceDiagram
    participant H as Host preparation and runtime
    participant V as VM and common transport
    participant W as Common worker
    participant F as Fs and Linux backend
    participant G as Guest mount adapter
    H->>H: Prepare directories and staged files with per-volume authorization
    H->>V: Configure exports and MMIO IRQ RAM
    V->>F: Build device and open root and auxiliary fds
    V->>W: Activate this generation of queues
    G->>F: Mount aggregate root through the Linux driver
    G->>G: Bind each export and record MountedVolumes
    alt Guest initialization fails
        G->>G: Unmount bindings in reverse order then the aggregate root
        H->>V: Stop handler
    else transport reset
        V->>W: Stop this generation and wait for the callback
        W-->>V: Callback has exited
        V->>F: Reset session and release nodes and handles
        V->>V: Clear queue configuration and allow reactivation
    else Normal VM stop
        V->>V: Stop and join vCPUs
        V->>W: Shut down and join
        W-->>V: No further RAM access
        V->>V: Unregister RAM while devices still exist
        V->>F: Field destruction releases device and backend fds
        V->>V: Release backing RAM
    end
    alt Stop fails
        V-->>H: Return an error and retain potentially accessed RAM
    end
```

`Fs::reset` calls `Server::reset`, which clears negotiated FUSE state and
invokes `FileSystem::destroy`. `AggregateFs::destroy` is a repeatable session
cleanup: it clears session handles, nodes, lookup/identity maps, session
descriptors (while keeping export roots and auxiliary fds), and any freeze
flag while leaving `registry.alive` unchanged so host-side `register_fd` and
`remove` continue to work across a guest probe reset before `FUSE_INIT` or a
`FUSE_DESTROY` opcode. `Drop for Fs` unpublishes the device tag and calls
`AggregateFs::close`, which latches `registry.alive` to `false` (one-way)
before clearing any freeze flag and releasing the session, so cached
`Arc<AggregateFs>` references reject later mutations with `ENODEV` even if
`init` runs again.

A native worker shutdown failure retains potentially accessed RAM according to
the common VMM lifecycle. Aggregate rollback applies only to explicitly selected
aggregate batches; legacy-only batches keep their original failure semantics.

Host file operations execute synchronously on the shared worker thread. A real
host write lease test holds a regular file while production FUSE OPEN blocks in
kernel `openat`: the kernel's lease-break SIGIO confirms the blocked operation,
a second fs device waits, and transport reset reports its stop timeout. Explicit
lease release lets both requests finish. This qualifies blocking host filesystem
behavior; it does not measure physical storage throughput or tail latency.

Injected `pread64` delay tests separately exercise successful reset, failed stop,
shutdown retry and RAM `Arc` retention. An expired gate watchdog fails the test.
The fixed-batch reset test submits 128 LOOKUP requests through four independent
request/reply chains, refilling a slot only after its used entry. The producer
joins after the final submission; up to four requests can still be outstanding
when transport reset starts. Reset must finish within one second, clear the
transport status and emit no device-failure event. The producer has a five-second
progress watchdog. This test covers reset after finite input; it does not require
reset to complete while a producer keeps submitting requests.

Continuous replenishment can keep the shared drain inside one callback and
cause a reset stop timeout. Bounded progress under sustained load remains an
unresolved common-scheduling limitation: it needs a queue budget and continuation
mechanism, and cannot be solved by cancelling a host syscall.
Joint VM/Fs lifecycle tests now run production FUSE READ on the VM's registered
RAM through the shared worker, with an injected `pread64` gate and a mock
hypervisor registration log. A timed-out shutdown keeps the registration and
backing; releasing the gate completes READ, shutdown retry succeeds, and VM drop
unregisters and frees the backing. Dropping the VM while READ remains blocked
instead preserves the registration and deliberately retains backing RAM, even
after the callback finishes. Both cases pass with
`make test:unit:vmm FILTER=blocked_fs`. This verifies host ownership and cleanup;
it does not exercise a real hypervisor or physical slow storage.

## Freeze, save and restore

A VM snapshot carries guest memory and the guest's live FUSE session, so the
guest does not send another `FUSE_INIT` after restore. An active virtio-fs
snapshot uses format `26`, version `3`, and preserves the session and both queue
states, including their available and used cursors.

```mermaid
sequenceDiagram
    participant C as VM control
    participant V as vCPUs
    participant W as Virtio workers
    participant F as Fs
    C->>V: Complete pending I/O and park
    C->>W: Pause and wait for callbacks
    C->>F: Quiesce and freeze exports
    C->>F: Export session and both queues
    C->>F: Resume and unfreeze exports
    C->>W: Resume dispatch
    C->>V: Reopen guest entry
```

The virtio-fs snapshot payload and cold restore are available on Linux x86_64,
matching the device module and whole-VM snapshot support.

`Fs::quiesce` freezes the namespace: it sets one flag on the aggregate and
touches nothing else. The handshake, every node and every handle stay, and the
device remains published under its tag. While the device is frozen,
`register_fd` and `remove` fail with `EBUSY`, so the export
table is read-only. `Fs::resume` clears the flag. Reset and drop both clear
the session and its freeze flag; see [Ownership and cleanup](#ownership-and-cleanup)
for how `FileSystem::destroy` keeps `registry.alive` unchanged while
`Drop for Fs` unpublishes the tag and calls `AggregateFs::close`.

Boot exports and exports added through `register_fd` are saved with the FUSE
session. Cold restore reopens each export from the directory supplied by the caller.

`Fs::save_state` requires an activated, quiesced device with frozen exports.
The VM parks vCPUs and pauses worker dispatch before quiescing devices, then
export captures device states. Freezing alone cannot prevent a running FUSE
request from changing the session.

`Fs::save_state` returns both canonical queue snapshots to `MmioTransport` via
`VirtioDeviceSnapshot` (`TransportQueues::Active`) and encodes `FsState` directly
in the returned `DeviceSnapshot { format: 26, version: 3, payload }`:

| Group | What it keeps |
| --- | --- |
| Session | Device tag; whether `FUSE_INIT` completed, the negotiated options and the protocol version |
| Queues (transport-owned via `VirtioDeviceSnapshot`) | Both priority and request queue states, including available and used cursors and negotiated queue features |
| Exports | Root number, visible inode number, name, read-only flag and the backend's two allocators |
| Nodes | Number, visible inode number, lookups, backend number, path below the export or `Invalid`, host device and inode, and an optional file-system handle for a valid path |
| Handles | Number, node, backend number, POSIX open flags and whether it is a directory handle |
| Identities | Every inode number the guest has seen for a host `(dev, ino, mount ID)` below a registered export, including those of forgotten nodes |
| Allocators | The three aggregate allocators (`next_node`, `next_identity`, `next_handle`) |

Host descriptors, directory contents, read offsets, mount tables and host paths
are not part of the state. Identities of an export removed from the registry are
not saved. The tables are listed under the two aggregate locks, and paths and
file handles are read only after the locks are released.

Each file is reopened from the directory the caller supplies. The reopened
descriptor's current `statx` identity `(dev, ino, mnt_id)` repopulates both the
backend and aggregate identity tables directly. A successful reopen replaces the
saved identity key with the reopened object's key.

An identity saved on its own keeps the mount ID it was saved with, so it
matches again only when the export is restored from the same mount.

An unactivated device returns `SnapshotError::InvalidState`. An active save
returns `SnapshotError::Refused` with the affected object and reason under
these conditions:

- The device has not been quiesced and frozen.
- A live node belongs to an export that has been unmounted.
- The host path of an export root cannot be read, so no node path can be made relative to it.

If `/proc/self/fd` cannot supply a node's path or the path lies outside the
export, the save records `NodeLocation::Invalid` and omits the file-system
handle. When the final path component ends in ` (deleted)`, the backend probes
that relative path once to distinguish the kernel's procfs deletion marker from
a live file whose name ends in ` (deleted)`. It preserves every other node
field and any open guest handles, logs one warning naming the node and its
export, and continues.

If `name_to_handle_at` fails for a node with a valid path, including an export
root, the save omits its file-system handle and restore checks only device and
inode. `EOPNOTSUPP` and `ENOSYS` are silent. Any other error produces one
warning with the node number, export name and errno.

Cold restore uses `RestoreConfig.filesystem` with the boot `FsConfig` tag,
share names and read-only policy. Share paths supply the saved export roots.
The builder opens those roots with the boot flags and passes them to
`Fs::restoring`, which starts without configured exports.

`RestoreConfig.rebind_fs_roots` defaults to `false`. When `true`,
`AggregateFs::restore` allows a superset of saved exports (requiring every
saved export to remain present with unique names and matching `read_only`
flags), validates directory fds (`S_IFDIR`) and root node presence, skips
`(dev, ino)` and file-handle verification on roots and live children, and
appends any extra directories (such as `uservol0..N`) as new exports allocated
from the restored counters in ascending name order. It skips
pre-populating `saved.identities` so source-box `(dev, ino, mount_id)` entries
cannot collide or linger, records each reopened live child's new
`(dev, ino, mnt_id)` while preserving its guest `st_ino`, and syncs the saved
`(dev, ino)` of any stale node sharing that live child's `(export_root,
identity)` so a later save passes `check_nodes`. Missing, `Invalid`, or
symlink-escape children degrade to `StaleNode` with stale handles. Serialized
snapshots containing `.` or `..` path components are rejected during
`state::decode`; `open_beneath` also rejects them as defense in depth when
`AggregateFs::restore` is called directly, degrading that node to `StaleNode`.

Exports added through `register_fd` are listed as shares with their
directories; when `rebind_fs_roots` is `false`, a session whose exports do not
match the supplied directories by count, name, and `read_only` flag is refused.

`Fs::restore_state` requires a cold device and an active saved transport;
inactive virtio-fs snapshots are refused. It validates the transport-restored
`ctx.queues` and restores the FUSE session before activation.

While restoring, it freezes the previous empty aggregate so concurrent control
calls fail with `EBUSY`; failure restores its previous freeze state.
`Fs::reset` clears the freeze flag and session.

The device retains one opened directory per export, keyed by export name.
The reader treats the payload as untrusted and checks format, version, device
tag and protocol version. It refuses oversized payloads before decoding.

Deserialization enforces collection, path and handle bounds and refuses trailing
bytes. Before reopening files, decoded tables must agree, including reserved
root identities and initialized-session requirements for active nodes and handles.
The writer applies the same checks.

| Bound | Limit |
| --- | --- |
| Device payload | 64 MiB |
| Exports | 65,536 |
| Nodes and handles | 1,048,576 each |
| Identities | 4,194,304 |
| Path | 4096 bytes |
| File handle | 128 bytes, the kernel's `MAX_HANDLE_SZ` |

The MMIO envelope allows 4096 bytes plus the device's 64 MiB payload bound.
Whole-VM `MachineState` encoding and decoding impose a stricter 32 MiB total
limit. Oversized exports fail before either output file is created.

A new aggregate is then built beside the old one:

1. Match the supplied directories to all saved exports by name and read-only
   flag. When `rebind_root` is `false`, require exact count matching and verify
   each root's device, inode and any saved file-system handle. When
   `rebind_root` is `true`, allow a superset of directories and append extra
   directories as new exports after restoring saved allocators (in ascending
   name order). Each directory must be usable and its root node present.
2. Reopen each non-root node beneath its export in one `openat2` call with
   `O_PATH | O_NOFOLLOW` and `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`, keeping
   the entire walk confined even across concurrent host directory renames.
   `open_beneath` also rejects empty, `/`, NUL, `.` and `..` components as
   defense in depth for direct callers (`state::decode` rejects `.` and `..` in
   serialized snapshots before restore begins). When `rebind_root` is `false`,
   compare its device and inode; if the snapshot has a file-system handle,
   obtain it again and compare it without the mount ID. Device and inode alone
   cannot detect a reused inode number. When `rebind_root` is `true`, skip
   pre-populating `saved.identities`, accept the reopened object's new
   `(dev, ino, mnt_id)` without comparing against the saved key or file handle,
   and align the `(dev, ino)` of any stale node sharing that live node's
   `(export_root, identity)` regardless of node order. An `Invalid` location,
   reopen failure, identity mismatch, unavailable saved handle or backend
   registration failure makes just this node stale. Keep its number, identity
   and lookup count, omit it from `local_ids`, and log one warning naming the
   node and the reason. For live nodes, record the reopened object's actual
   `(dev, ino, mnt_id)` in both the backend and aggregate identity maps.
3. Reopen handles with their saved access mode and `O_APPEND`, stripping
   `O_CREAT`, `O_EXCL` and `O_TRUNC`. A handle on a stale node, a writable
   handle on a read-only export, or one that cannot reopen on a live node stays
   under its saved number as stale and counts toward the node's open count.
   A restored directory handle answers `ESTALE` to `READDIR` and `READDIRPLUS`
   at a non-zero offset until a read at offset 0 restarts it: the saved cookie
   belongs to a previous host open.
4. Restore every allocator to its saved value and install the handshake result.
   A device saved before `FUSE_INIT` waits for the guest's handshake.

If mount IDs change, each reopened node keeps its visible inode number under
its current mount ID.

The device publishes the new aggregate only after decoding succeeds and every
export and root passes validation. A failure at that level leaves the device
and its publication untouched. Several devices can restore the same state.
Each reopens its own handles, and writable exports share one host directory.

**Stale nodes and handles.** A guest request using a stale node or handle
returns `ESTALE`, including operations that use a stale directory as a parent.
`FORGET` releases lookup references, and `RELEASE` or `RELEASEDIR` removes the
handle. Cleanup of a stale object requires no backend call and logs no error.
A fresh lookup under a live parent gives a replacement file a new node number
or returns `ENOENT` if the name was deleted.

A later save records a stale node as `Invalid` without a file-system handle. It
keeps the guest inode number and the lookup count so open guest handles still
refer to it.

Looking up the same host file again can create a live node with the same
visible inode number. A later save preserves both nodes and their separate
guest references.

For a stale handle on a live node, the next save preserves its open flags and
the next restore retries the open, making the same handle number usable again
on success.

Two test-only interposers in test binaries keep the suite free of mount
privileges and host file system quirks:

- The `statx` interposer in the Linux backend tests assigns mount IDs by path.
- The `name_to_handle_at` interposer in the snapshot tests answers like a file
  system without handles, or like a failing host call.

The snapshot tests cover the refused resume and the restart at offset 0 of a
restored directory handle. They do not cover a save inside the real jail, a KVM
guest resuming after a restore, or directory reads on OverlayFS merged
directories.

## Verification record

The table below records the source implementation's results before integration
with the current upstream device composition. It is retained for traceability;
these results do not establish that the integrated branch passes. Current-branch
verification must be recorded separately after resolving the interface changes.

The source runs used Linux x86_64 with KVM and Linux 6.12.110 built through
`make vmm:boot:host` with that checkout's effective kernel configuration:

| Check | Observed result |
| --- | --- |
| `make test:unit:vmm` | 283 VMM and 16 hypervisor passed; hardware tests ignored in this target |
| `make clippy:vmm` | Passed |
| `make test:integration:vmm:linux` | All 12 passed, including actual virtio-fs mount, host-byte read, guest creation/write/fsync, retained-fd fstat/fsync after rename/unlink, reboot and export-fd cleanup. A coordinated host rewrite becomes visible through the same guest fd using pread. Read-only MAP_PRIVATE faults return the same initial byte as read; MAP_SHARED returns ENODEV because direct-I/O mmap support is not negotiated. The mixed-export boot reads a read-only export, verifies EROFS on write-open, and writes through a separate hardlink export without changing SHARED's colliding name |
| `make test:integration:vmm:kvm` | VMM 8 passed; hypervisor 7 passed, 1 failed with EINVAL during set sregs |
| `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=volumes` | Passed: core 14 in each feature pass, shared layout 1 |
| `BOXLITE_DEPS_STUB=1 make test:unit:guest FILTER=storage::aggregate` | All 6 passed, including real bind/remount/rollback inside a mount namespace |
| Single-file sandbox regression | Historical staging migration test; migration and its grants removed from this PR |
| `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=volumes::staging` | All 5 passed in both core feature configurations, including actual cross-filesystem hardlink failure and startup snapshot isolation |
| `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=single_file` | Core 4 and REST-enabled core 5 passed; includes both isolate_mounts modes, write-through and idempotent staging cleanup |
| `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=cleanup_guard` | Initialization failure persistence regression passed in both feature configurations |
| `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=watcher` | Both watcher lifecycle regressions passed in both feature configurations |
| `make test:unit:vmm FILTER=fs_device_routes_colliding` | Mixed-export routing, independent IDs, EROFS and hardlink write-through passed |
| `make fmt:check:rust` | Passed |
| `make test:vmm:boot` | Host build contracts 2 passed; box wrapper 6 passed and 1 failed because its isolated PATH lacks sh on this Nix host |

## Integrated branch verification

The integrated branch is based on upstream `d6cc835a0`, with fs added after block
devices through the existing slot allocator. Block, net, console and vsock
implementations retain their upstream behavior. The configured kernel was rebuilt
with `make vmm:boot:host BOOT_JOBS=16`; its effective configuration includes
`VIRTIO_BLK=y`, `FUSE_FS=y` and `VIRTIO_FS=y`. The kernel SHA-256 is
`9b34a2fb7b026d607a2a02d0339898afaec4e5f11358c4cc1c66e21789071288`.

| Check on the integrated worktree | Result and boundary |
| --- | --- |
| `make test:unit:vmm` | Historical full run: 371 VMM and 16 hypervisor pass, 25 and 8 ignored. A later sustained-producer case exposed a reset timeout; finite-input coverage does not qualify sustained-load stop progress |
| `make clippy:vmm` | Passes |
| `make test:integration:vmm:linux` with the merged-config kernel | All 15 tests pass, including upstream block boots and the three existing fs boots |
| `make test:unit:vmm FILTER=virtio::fs::worker_tests` | Current run: all nine tests pass; the fixed 128-LOOKUP reset test also passes 20/20 isolated runs. Continuous-producer stop progress remains unqualified |
| `make test:integration:vmm:mounts` | Passes after rebuilding the static init from the final guest source; uses the merged-config kernel and cached musl libseccomp 2.6.1 through the existing build helper |
| Construction and session fd tests | Isolated real EMFILE at root/auxiliary-fd open, later-export ENOENT rollback, populated reset/destroy/drop and recovery pass with exact fd baselines |

The combined boot invokes the actual guest `storage::mount_volumes`, rather than
reimplementing its syscalls. It verifies partial-batch rollback, guard rollback,
remount and commit, SHARED's conventional path, nested targets, colliding names,
read-only EROFS, directory writes and hardlink write-through. The host checks
snapshot isolation and export-fd release after VM destruction. The dedicated
`make test:integration:vmm:mounts` is the repeatable build-and-run entry; the final
run after review fixes passed in 1.49 seconds (excluding compilation).

Final supporting checks also passed:

- `BOXLITE_DEPS_STUB=1 make test:unit:guest FILTER=storage::`: 19 tests,
  including real namespace bind/remount/rollback and post-mount failure cleanup.
- `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=volumes`: 16 core tests
  in each feature configuration and one shared-layout test.
- `BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=shutdown`: 30 core tests
  in each feature configuration, one hypervisor test and three VMM tests.
- `make fmt:check:rust`, `make help` and `git diff --check`: passed.

The earlier staging cleanup and block post-mount cleanup changes have been
removed to preserve existing libkrun behavior. Historical counts above predate
that scope correction and do not qualify the revised branch. Aggregate batches
retain parent-first planning and rollback; legacy-only batches use the original
mount loop. A regression with two missing block sources checks that the first
input error is preserved even when its destination is deeper than the second.

`make test:vmm:boot` remains a failure on this Nix host: two host-build contracts
pass; six box-wrapper tests pass and one fails because its isolated PATH has no
`sh`. Earlier use of the old kernel also failed three block tests; the rebuilt
kernel resolves those failures. Neither earlier failure is reported as a passing
run. `make test:integration:vmm:kvm` also ran: all eight VMM checks
passed; hypervisor checks reported seven passes and the existing register
round-trip failure (`set sregs` returns EINVAL). This remains a failed target.
`BOXLITE_DEPS_STUB=1 make test:unit:rust FILTER=single_file` passed: four core,
six shared and five REST-enabled core tests. SDK, full product runtime and real
release archive builds were not run.

Private mmap was checked for initial data access only; visibility of later host
changes through an existing private mapping is not guaranteed by this direct-I/O
contract. Continuous replenishment can cause a reset timeout; the fixed-batch
test covers finite input only. Sustained-load stop progress remains an unresolved
common-framework limitation and is outside this functional delivery's acceptance.
At this earlier verification stage, whole-Box Guest.Init and lifecycle integration
had not been exercised. The
[native engine guide](../../../guides/native-vmm.md#linux-x86_64-m2-and-m3-matrices)
describes the current integration, matrix commands and qualification limits.

Current branch, checked on 2026-12-04 on Linux x86_64 with the 6.12.110 kernel:
`make test:unit:vmm FILTER=virtio::fs` passed 113 tests, `make clippy:vmm`
passed and `make test:integration:vmm:linux` passed all 23 tests. The boot tests
map read-only with `MAP_PRIVATE` and `MAP_SHARED` and read the same initial byte
as `read`.

BSD source attribution has been checked; existing packaging is unchanged and real release
archive builds and inspection remain outstanding. A local `make runtime` release
attempt failed first because Go was absent from PATH. Retrying with the installed
Go toolchain built libgvproxy, then failed in libkrunfw install-name adjustment
because the required executable was unavailable. No release archive was produced.
These are open acceptance items, not passing results.

### Snapshot checks

Snapshot validation centers on
`kvm_linux_virtio_fs_pause_export_resume_and_import`, using a real Linux x86_64
guest. It keeps file and directory descriptors open, registers a runtime export,
then pauses, exports, resumes and cold-restores the VM.

The source and restored guests must finish their journal at tick 30 without
replaying initialization. Every restored tick reads the runtime export, and the
saved filesystem payload must exceed the transport's 4096-byte base allowance.

| Check | Coverage |
| --- | --- |
| `make test:unit:vmm FILTER=virtio::fs::` | Existing filesystem protocol, backend and worker tests |
| `make test:unit:vmm FILTER=virtio::mmio::` | Inactive-device snapshot refusal and transport lifecycle checks |
| `make test:unit:vmm CARGOTEST_FILTER='snapshot::tests::machine_import_rejects_invalid_device_snapshots snapshot::tests::machine_state_above_the_file_bound_fails_to_encode'` | Device-record and machine-state size bounds |
| `make test:integration:vmm:linux` | Real guest snapshot and restore, including runtime exports |

The KVM test exercises session, queue and handle continuity together. It does
not independently enumerate malformed FUSE states, stale-node recovery or every
snapshot refusal. A real Box snapshot inside the shim's bubblewrap mount
namespace remains untested.

## Acceptance IDs and evidence layers

| ID | Current evidence | Limitations |
| --- | --- | --- |
| F01–F05 | Real object creation, attributes, reads/writes and removal/rename in `fs_protocol`; Linux backend identity matrix | Fixed host identity; request credentials are not switched |
| F06 | Stale nodeid/fh on the in-memory device; fstat/fsync after real guest rename/unlink | Results recorded separately for each layer |
| F07 | Small-buffer READDIR/PLUS over 300 files and reference reclamation | Test-fabricated replies are not evidence |
| F08–F10 | Real symlink/hardlink/xattr, cross-share EXDEV and host moves outside directory boundaries | Unsupported operations retain explicit errno values |
| F11–F12 | Actual WRITE counts; real FSYNC/FSYNCDIR; worker FSYNC/FDATASYNC gates verify reply waiting and EIO; READ after three FLUSH operations and RELEASE/FORGET fd regressions | Gates inject timing; successful synchronization executes real syscalls; FLUSH does not promise durability |
| F13–F17 | Protocol and backend tests for statfs, allocation, signed seeks, rename flags including WHITEOUT placeholders, INIT mmap and idmap flags, FIFO and socket nodes with their metadata, SYNCFS and the EOPNOTSUPP IOCTL reply | Does not extend to DAX, locks or special-file data access |
| B01–B03 | Mixed exports on one device, same-name routing, independent identities, read-only mutation entry points and real guest combined mounts | Whole-Box integration remains experimental; full filesystem conformance and other platforms remain unqualified |
| B04/B07/B12 | Out-of-boundary and renamed objects, host identity, writable write-through, read-only snapshots and EXDEV | Full jailed native Box acceptance not performed |
| B05 | Separate lookup/open/inflight ownership, FORGET/PLUS and real fd reclamation | IDs are not reused within a session |
| B06 | DIRECT_IO and zero-timeout contract; coordinated host rewrite through the same guest fd; initial MAP_PRIVATE and MAP_SHARED reads through the boot test | Later changes are not guaranteed visible through an existing private mmap |
| B08–B09 | Segmentation, direction, capacity, common frozen descriptors, indirect descriptors, dual queues, notifications and activation/reset | Follows common queue and transport boundaries |
| B10 | Real lease-blocked OPEN, delays to other Fs devices, reset timeout/success, injected gates, RAM Arc checks and reset after a fixed 128-request batch | Continuous replenishment exposed a reset timeout; finite-input coverage does not qualify sustained-load stop progress; joint real Fs read callback and mock VM registration/release tests cover ownership |
| B11 | EMFILE on root/auxiliary fds, second-export failure, injected ENOSPC/short writes and repeated populated reset/destroy/drop | Injected errors and real disk exhaustion are identified separately |
| B13–B14 | Configuration, mounts, a minimal real guest and legacy-engine preparation regressions | Full Box, exit.json, independent copy RPC and dual-engine execution await external integration |

## Source attribution

FUSE ABI, filesystem interfaces, server, descriptor adapter and Linux passthrough derive from the Chromium OS implementation carried by libkrun commit `e12b9b3780ffa8df9f3e1797b217d13453479167`. Retain their original BSD headers and the accompanying `src/vmm/src/virtio/fs/LICENSE`; root `NOTICE` records the source. The original Chromium OS headers were compared against those six files at the pinned commit, and each adapted file now records its original path, commit and BoxLite modifications. The mapping is below. The upstream repository's top-level Apache license does not replace these file-specific BSD terms. The license conditions and disclaimer match the [historical Chromium OS crosvm license](https://chromium.googlesource.com/chromiumos/platform/crosvm/+/refs/heads/release-R80-12739.B/LICENSE). Native VMM source redistribution retains these headers, the full local
BSD text and root NOTICE. Existing runtime, CLI and C SDK packaging is unchanged;
future binaries carrying the native VMM must include the applicable license text.

| BoxLite path beneath `src/vmm/src/virtio/fs/` | Original path at the pinned commit |
| --- | --- |
| `filesystem.rs` | `src/devices/src/virtio/fs/filesystem.rs` |
| `fuse.rs` | `src/devices/src/virtio/fs/fuse.rs` |
| `server.rs` | `src/devices/src/virtio/fs/server.rs` |
| `multikey.rs` | `src/devices/src/virtio/fs/multikey.rs` |
| `linux/passthrough.rs` | `src/devices/src/virtio/fs/linux/passthrough.rs` |
| `descriptor.rs` | `src/devices/src/virtio/descriptor_utils.rs` |

`aggregate.rs` and the native device/VM registration glue are BoxLite implementation files with the project's Apache header. At the pinned commit, `src/devices/src/virtio/fs/linux/mod.rs` contains only module declarations and has no copyright header; the local `linux/mod.rs` conservatively carries the adjacent implementation's BSD notice, rather than a preserved upstream header.

The source and license check re-fetched all six mapped files at the pinned commit
and confirmed their original headers, source paths and local modification notes.
The commit matches the repository's libkrun gitlink. After stripping comment
prefixes and normalizing bullets, numbering and whitespace, all three conditions
and the complete disclaimer match the historical Chromium OS license linked
above. Root `NOTICE` identifies the same source and original copyright.
This source inspection does not claim that release archives have been built or
that other bundled components have been audited.

## Legacy compatibility scope correction

Legacy-only Guest.Init batches now call the original `volume::mount_volumes`
loop and return an empty guard. Their input order, first-error behavior and
post-initialization failure semantics remain unchanged. Aggregate identity fields
are empty in legacy builders; native Guest.Init selects the aggregate builder. Existing staging,
sandbox, block mounting, shutdown and artifact packaging files match main.

After this correction, `BOXLITE_DEPS_STUB=1 make test:unit:guest FILTER=storage::`
passed in the Nix development environment with libseccomp available: 24 passed,
4 privileged tests ignored. The legacy order regression failed against the prior
production code (the second, shallower destination failed first) and passed with
the restored legacy loop. The real VM mount target was not rerun in this checkout;
its kernel and static init artifacts are absent. Earlier VM results above remain
historical evidence, not a fresh qualification of this revision.
