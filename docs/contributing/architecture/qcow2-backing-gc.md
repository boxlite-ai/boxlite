# QCOW2 backing dependency index and GC

**Issue:** ENG-2807
**Status:** Implemented

BoxLite stores each QCOW2 file's direct backing edge in SQLite. Creation and publication paths write an `intent` before changing disk files, then turn it into a `committed` edge after the file is in place. Normal deletion and GC use this index instead of walking every QCOW2 header in the Runtime.

## Why the index is needed

A clone base can depend on a source snapshot, while source and clone overlays both depend on the clone base:

```text
source/disks/disk.qcow2 ─┐
                         ├──> bases/A.qcow2 ───> source/snapshots/S1/disk.qcow2
clone/disks/disk.qcow2 ──┘
```

Deleting the source home before checking this chain can remove `S1` while `A.qcow2` is still needed by the clone. A `base_disk_ref` row only represents logical Box ownership; it does not represent every file-to-file dependency.

## Persisted data and startup compatibility

Schema v12 adds:

- `backing_dependency(child_path, backing_path, state)`, with `intent` and `committed` states.
- `backing_dependency_state.initialized`, a persistent readiness marker.

Fresh databases and the v11→v12 migration set `initialized=0`. Before normal cleanup can use the index, `RuntimeImpl::initialize` calls `BaseDiskManager::initialize_backing_dependencies`:

1. If the marker is false, walk managed Box `disks/` and `snapshots/` trees and the top level of `bases/` once. Read QCOW2 headers and collect direct edges.
2. In one SQLite transaction, replace the index with those edges and set `initialized=1`. If a Box disk or registered base header, or its backing path, cannot be resolved, the transaction is not committed; the marker stays false and dependency operations fail closed. An incomplete, unregistered file directly under `bases/` can be skipped as an unpublished orphan only if no collected edge points to it.
3. If the marker is already true, skip the full filesystem scan. Reconcile leftover intents by checking the child header, then prune edges whose child file is gone.

The marker therefore records that all pre-index files were backfilled. A failed first scan is retried on the next startup; it cannot silently enable database-only queries with a partial index.

## Two-phase edge updates

`BackingDependencyStore` owns the index protocol:

- `begin(child, backing)` inserts an intent before a new child header is created or a staged child is published. Intents count as references, so a parent cannot be reclaimed during the operation.
- `retarget(intent, final_child)` updates the child path when a clone's staging directory is moved into its final Box home.
- `commit(intent)` transactionally removes the previous committed edge for that child and marks the new edge committed.
- `cancel(intent)` removes an intent only when the operation knows the child was not published.
- On restart, a matching child header commits the intent; a missing or non-matching child cancels it. An ambiguous or unreadable header makes recovery fail closed.

The `begin`, `retarget`, and `commit` writes use SQLite `synchronous=FULL`. A power loss cannot leave a durable child whose intent record was lost.

These operations cover normal rootfs COW creation, snapshot creation/copy/restore, clone overlay creation, and base disk fork/copy paths. Clone provisioning keeps the intent through staging and commits after the Box metadata has been persisted.

## Delete and GC behavior

`SnapshotManager::remove` uses `has_dependents` to query SQLite before deleting a snapshot. `BaseDiskManager::try_gc_base` also checks SQL dependents and gets the candidate's parent edge from SQLite. Runtime Box cleanup queries external references from the index, so it does not open every QCOW2 header.

`gc_orphans` still lists files in `bases/` to find unregistered orphan candidates. It uses the indexed backing paths and base-disk records to decide whether each candidate is referenced. For a specific candidate, `try_gc_base` retains the existing complete-chain integrity check before unlinking it; this is a targeted safety check, not a Runtime-wide header scan.

Rows for a child are removed after its file or directory is removed. If a process stops between filesystem deletion and row cleanup, startup pruning removes the stale edge. A pending intent continues to protect its backing until recovery resolves it.

## Validation

Unit coverage in `db/backing_dependency.rs` verifies one-time legacy backfill, intent recovery, and fail-closed behavior after an incomplete scan. Disk and snapshot tests cover the deletion and GC paths. Run focused checks with:

```sh
make test:unit:rust FILTER=db::backing_dependency
make test:unit:rust FILTER=disk::
make fmt:check:rust
```
