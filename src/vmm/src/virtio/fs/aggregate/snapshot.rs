// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Snapshot export and restore orchestration for [`AggregateFs`].
//!
//! Keeps snapshot capture and rebuild separate from live FUSE request routing
//! while sharing the aggregate's private tables without widening visibility.

use std::collections::{BTreeMap, btree_map::Entry};
use std::ffi::CString;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::super::RestoreExport;
use super::super::fuse::{KERNEL_MINOR_VERSION, KERNEL_VERSION};
use super::super::linux::passthrough::{ExportedInode, InodeAltKey, PassthroughFs, file_handle};
use super::super::state::{
    ExportState, FileHandle, FsState, HandleState, IdentityState, NodeLocation, NodeState, refuse,
    refused,
};
use super::{AggregateFs, Export, Handle, Node, NodeRecord, ROOT, StaleNode, errno};
use crate::virtio::SnapshotError;

/// What a snapshot takes under the two locks. Every host call runs once they are released.
struct Listed {
    /// The registered exports, each with the nodes the guest still holds below its root.
    groups: BTreeMap<u64, Group>,
    handles: Vec<HandleState>,
    /// Every inode number the guest has seen below a registered export,
    /// including those of forgotten nodes.
    identities: Vec<IdentityState>,
    next_node: u64,
    next_identity: u64,
    next_handle: u64,
}

/// One export's live nodes.
struct Group {
    export: Arc<Export>,
    /// The lookups held on the export root; a session waiting for FUSE_INIT holds none.
    root_lookups: u64,
    nodes: Vec<(Arc<Node>, u64)>,
}

/// Ends the enclosing function with a restore failure that names what did not match.
macro_rules! mismatch {
    ($($arg:tt)*) => {
        return Err(mismatch(format!($($arg)*)))
    };
}

/// A restore failure that names what did not match its saved state.
fn mismatch(reason: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// The device and inode still identify a file when the host cannot supply its handle.
fn saved_handle(
    result: io::Result<Option<FileHandle>>,
    node: u64,
    export: &str,
) -> Option<FileHandle> {
    result.unwrap_or_else(|error| {
        tracing::warn!(node, export, %error, errno = error.raw_os_error(), "saving inode without a filesystem handle");
        None
    })
}

/// Checks that a reopened host file is the object `node` saved: the same
/// device and inode and, when one was saved, the same file handle.
fn verify(node: &NodeState, key: (u64, u64, u64), handle: Option<FileHandle>) -> io::Result<()> {
    if (key.0, key.1) != (node.dev, node.ino) {
        mismatch!(
            "node {} is now device {} inode {} and was saved as device {} inode {}",
            node.node,
            key.0,
            key.1,
            node.dev,
            node.ino
        );
    }
    match (&node.handle, &handle) {
        (Some(saved), Some(actual)) if saved == actual => {}
        (None, _) => {}
        (Some(_), Some(_)) => mismatch!("node {} now has a different file handle", node.node),
        (Some(_), None) => mismatch!(
            "node {} was saved with a file handle that its file system no longer provides",
            node.node
        ),
    }
    Ok(())
}

/// Asks for the file handle of a reopened object only when `saved` holds one to compare.
fn checked_handle(
    saved: &Option<FileHandle>,
    handle: impl FnOnce() -> io::Result<Option<FileHandle>>,
) -> io::Result<Option<FileHandle>> {
    match saved {
        Some(_) => handle(),
        None => Ok(None),
    }
}

/// Reopens a non-root inode, returning the reopened object's actual host
/// identity key so aggregate and backend stay aligned. Unless `rebind_root` is
/// set, the reopened object must match the saved `(dev, ino)` and file handle.
fn reopen_node(
    node: &NodeState,
    backend: &PassthroughFs,
    rebind_root: bool,
) -> io::Result<InodeAltKey> {
    let NodeLocation::Path(path) = &node.location else {
        return Err(mismatch("saved without a path".into()));
    };
    let file = backend.open_beneath(path)?;
    let key = InodeAltKey::of(&file)?;
    if !rebind_root {
        let handle = checked_handle(&node.handle, || file_handle(&file))?;
        verify(node, key.parts(), handle)?;
    }
    // One backend lookup belongs to the aggregate until its last Node reference drops.
    backend.restore_inode(node.local, file, key.clone(), node.lookups + 1)?;
    Ok(key)
}

fn handle_requests_write(flags: u32) -> bool {
    flags as i32 & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY
}

impl AggregateFs {
    /// Captures the session of a frozen aggregate for a snapshot.
    ///
    /// The locks only list the tables. Paths and file handles are read
    /// afterwards, so a slow host never widens a critical section.
    /// Unreachable inodes keep their guest references and are saved without a path.
    pub(crate) fn export_state(
        &self,
        tag: &str,
        handshake: (bool, u64),
    ) -> Result<FsState, SnapshotError> {
        // Lock order is `registry` before `state`.
        let listed = {
            let registry = self.registry.lock().unwrap();
            if !self.is_frozen() {
                refuse!("the device is not quiesced");
            }
            let state = self.state.lock().unwrap();
            let mut listed = Listed {
                groups: registry
                    .exports
                    .values()
                    .map(|export| {
                        (
                            export.root,
                            Group {
                                export: export.clone(),
                                root_lookups: 0,
                                nodes: Vec::new(),
                            },
                        )
                    })
                    .collect(),
                handles: state
                    .handles
                    .iter()
                    .map(|(number, handle)| HandleState {
                        fh: *number,
                        node: handle.node.as_ref().map_or(ROOT, |node| node.global),
                        local: handle.local,
                        flags: handle.flags,
                        directory: handle.directory,
                    })
                    .collect(),
                identities: state
                    .identities
                    .iter()
                    // The reader refuses an identity that belongs to no export.
                    .filter(|((root, _), _)| registry.exports.contains_key(root))
                    .map(|((root, key), identity)| {
                        let (dev, ino, mount_id) = key.parts();
                        IdentityState {
                            export_root: *root,
                            dev,
                            ino,
                            mount_id,
                            identity: *identity,
                        }
                    })
                    .collect(),
                next_node: state.next_node,
                next_identity: state.next_identity,
                next_handle: state.next_handle,
            };
            for record in state.nodes.values() {
                let Some(group) = listed.groups.get_mut(&record.node.export.root) else {
                    refuse!("node {} belongs to an unmounted export", record.node.global);
                };
                if record.node.root {
                    group.root_lookups = record.lookups;
                } else {
                    group.nodes.push((record.node.clone(), record.lookups));
                }
            }
            listed
        };
        let mut saved = FsState {
            tag: tag.to_string(),
            fuse_initialized: handshake.0,
            fuse_options: handshake.1,
            fuse_version: (KERNEL_VERSION, KERNEL_MINOR_VERSION),
            exports: Vec::new(),
            nodes: Vec::new(),
            handles: listed.handles,
            identities: listed.identities,
            next_node: listed.next_node,
            next_identity: listed.next_identity,
            next_handle: listed.next_handle,
        };
        for Group {
            export,
            root_lookups,
            nodes,
        } in listed.groups.into_values()
        {
            let name = export.name.to_string_lossy();
            let backend = &export.backend;
            let failed = |error: io::Error| refused(format!("export {name}: {error}"));
            let root_path = backend.root_path().map_err(failed)?;
            // The root is the export itself.
            let (dev, ino, _mount) = backend.root_key();
            saved.nodes.push(NodeState {
                node: export.root,
                identity: export.identity,
                export_root: export.root,
                lookups: root_lookups,
                local: ROOT,
                location: NodeLocation::Path(Vec::new()),
                dev,
                ino,
                handle: saved_handle(backend.root_handle(), export.root, &name),
            });
            for (node, lookups) in &nodes {
                let inode = match &node.stale {
                    // A node without a path cannot be reopened; its guest number
                    // travels in the node row itself.
                    Some(stale) => ExportedInode {
                        location: NodeLocation::Invalid,
                        key: (stale.dev, stale.ino, 0),
                        handle: Ok(None),
                    },
                    None => backend
                        .export_inode(node.local, &root_path)
                        .map_err(failed)?,
                };
                if inode.location == NodeLocation::Invalid {
                    tracing::warn!(node = node.global, export = %name, "saving inode without a path below the export");
                }
                let (dev, ino, _mount) = inode.key;
                saved.nodes.push(NodeState {
                    node: node.global,
                    identity: node.identity,
                    export_root: export.root,
                    lookups: *lookups,
                    local: node.local,
                    location: inode.location,
                    dev,
                    ino,
                    handle: saved_handle(inode.handle, node.global, &name),
                });
            }
            let (next_inode, next_handle) = backend.allocators();
            saved.exports.push(ExportState {
                root: export.root,
                identity: export.identity,
                name: name.into_owned(),
                read_only: export.read_only,
                next_inode,
                next_handle,
            });
        }
        saved.nodes.sort_by_key(|node| node.node);
        Ok(saved)
    }

    /// Builds the aggregate that `saved` describes over the directories the
    /// caller supplies.
    ///
    /// When `rebind_root` is false, `directories` must match `saved.exports`
    /// exactly, and export roots and live children must match their saved
    /// `(dev, ino)` and file handle. When `rebind_root` is true, `directories`
    /// must include every saved export (with matching `read_only` flag), export
    /// roots and reopened children bind to their new host `(dev, ino, mnt_id)`
    /// keys while preserving guest inode numbers, and any additional
    /// directories are appended as new exports after restoring the saved
    /// allocators (in ascending name order); saved identities are not
    /// pre-populated so source-box keys cannot collide or linger.
    /// Unrecoverable children and handles retain their guest numbers and return
    /// ESTALE until the guest drops its references. A failed restore drops the
    /// unpublished aggregate.
    pub(crate) fn restore(
        saved: &FsState,
        directories: Vec<RestoreExport>,
        rebind_root: bool,
    ) -> io::Result<Self> {
        let mut fs = Self::new(Vec::new())?;
        // The aggregate is not published yet, so nothing else can reach either table.
        let registry = fs.registry.get_mut().unwrap();
        let state = fs.state.get_mut().unwrap();
        if (!rebind_root && directories.len() != saved.exports.len())
            || (rebind_root && directories.len() < saved.exports.len())
        {
            mismatch!(
                "the state lists {} exports and {} directories were supplied",
                saved.exports.len(),
                directories.len()
            );
        }
        // One directory per export name; a name given twice is refused before any export is opened.
        let mut directories_by_name = BTreeMap::new();
        for directory in directories {
            let name = directory.name.clone();
            if directories_by_name
                .insert(name.clone(), directory)
                .is_some()
            {
                mismatch!("two directories were supplied for export {name}");
            }
        }
        for entry in &saved.exports {
            let directory = directories_by_name.remove(&entry.name).ok_or_else(|| {
                mismatch(format!(
                    "no directory was supplied for export {}",
                    entry.name
                ))
            })?;
            if directory.read_only != entry.read_only {
                mismatch!(
                    "export {} was saved read-only = {} and is supplied read-only = {}",
                    entry.name,
                    entry.read_only,
                    directory.read_only
                );
            }
            let backend = Arc::new(PassthroughFs::from_dir_fd(directory.directory).map_err(
                |error| {
                    mismatch(format!(
                        "the directory of export {} is unusable: {error}",
                        entry.name
                    ))
                },
            )?);
            let root = saved
                .nodes
                .binary_search_by_key(&entry.root, |node| node.node)
                .ok()
                .map(|index| &saved.nodes[index])
                .ok_or_else(|| mismatch(format!("export {} has no root node", entry.name)))?;
            if !rebind_root {
                let handle = checked_handle(&root.handle, || backend.root_handle())?;
                verify(root, backend.root_key(), handle)?;
            }
            let export = Arc::new(Export {
                name: CString::new(entry.name.clone()).map_err(|_| errno(libc::EINVAL))?,
                root: entry.root,
                identity: entry.identity,
                backend: backend.clone(),
                read_only: entry.read_only,
            });
            Self::install_root(state, &export).lookups = root.lookups;
            registry.exports.insert(entry.root, export);
        }
        // A visible inode number outlives its node, so the identities travel on their own.
        // Rebinding skips pre-populating source-box keys so old `(dev, ino, mnt_id)`
        // entries cannot collide with reused keys or linger as orphans.
        let mut saved_keys = BTreeMap::new();
        if !rebind_root {
            for identity in &saved.identities {
                let key = InodeAltKey::from_parts((identity.dev, identity.ino, identity.mount_id));
                saved_keys.insert(identity.identity, key.clone());
                state
                    .identities
                    .insert((identity.export_root, key), identity.identity);
            }
        }
        let mut rebound_host_inodes = BTreeMap::new();
        let non_root_nodes: Vec<&NodeState> = saved
            .nodes
            .iter()
            .filter(|node| !registry.exports.contains_key(&node.node))
            .collect();
        let mut reopened = Vec::with_capacity(non_root_nodes.len());
        for node in non_root_nodes {
            let export = &registry.exports[&node.export_root];
            let stale = match reopen_node(node, &export.backend, rebind_root) {
                Ok(key) => {
                    state.local_ids.insert((export.root, node.local), node.node);
                    let saved_key = saved_keys.remove(&node.identity);
                    // Another reopened alias may already own this old key.
                    if let Some(saved_key) = saved_key
                        && saved_key != key
                        && let Entry::Occupied(old) =
                            state.identities.entry((export.root, saved_key))
                        && *old.get() == node.identity
                    {
                        old.remove();
                    }
                    if rebind_root {
                        let (dev, ino, _) = key.parts();
                        rebound_host_inodes.insert((export.root, node.identity), (dev, ino));
                    }
                    // Record the reopened object's actual `(dev, ino, mnt_id)` so
                    // aggregate and backend identity lookups always agree.
                    state.identities.insert((export.root, key), node.identity);
                    None
                }
                Err(error) => {
                    tracing::warn!(node = node.node, export = %export.name.to_string_lossy(), %error, "restoring stale inode");
                    Some(StaleNode {
                        dev: node.dev,
                        ino: node.ino,
                    })
                }
            };
            reopened.push((node, stale));
        }
        // A stale node and its rebound live replacement share one guest identity;
        // keep their saved `(dev, ino)` aligned regardless of node order so a
        // subsequent `export_state` -> `state::encode` passes `check_nodes`.
        for (node, mut stale) in reopened {
            let export = &registry.exports[&node.export_root];
            if rebind_root
                && let Some(stale) = stale.as_mut()
                && let Some(&(dev, ino)) =
                    rebound_host_inodes.get(&(node.export_root, node.identity))
            {
                stale.dev = dev;
                stale.ino = ino;
            }
            state.nodes.insert(
                node.node,
                NodeRecord {
                    node: Arc::new(Node {
                        global: node.node,
                        identity: node.identity,
                        export: export.clone(),
                        local: node.local,
                        stale,
                        root: false,
                        retired: AtomicBool::new(false),
                    }),
                    lookups: node.lookups,
                    opens: 0,
                },
            );
        }
        // Handles keep their numbers and are reopened the way they were opened.
        for handle in &saved.handles {
            let (node, stale) = if handle.node == ROOT {
                (None, false)
            } else {
                let record = state.nodes.get_mut(&handle.node).unwrap();
                let node = &record.node;
                let stale = if node.stale.is_some() {
                    true
                } else if node.export.read_only && handle_requests_write(handle.flags) {
                    tracing::warn!(
                        fh = handle.fh,
                        node = node.global,
                        "restoring stale handle: writable flags on read-only export"
                    );
                    true
                } else {
                    node.export
                        .backend
                        .restore_handle(node.local, handle.local, handle.flags, handle.directory)
                        .inspect_err(|error| tracing::warn!(fh = handle.fh, node = node.global, %error, "restoring stale handle"))
                        .is_err()
                };
                record.opens += 1;
                (Some(node.clone()), stale)
            };
            state.handles.insert(
                handle.fh,
                Arc::new(Handle {
                    inode: handle.node,
                    node,
                    local: handle.local,
                    directory: handle.directory,
                    flags: handle.flags,
                    stale,
                    resumed: AtomicBool::new(handle.directory && handle.node != ROOT),
                }),
            );
        }
        state.next_node = saved.next_node;
        state.next_identity = saved.next_identity;
        state.next_handle = saved.next_handle;
        for entry in &saved.exports {
            registry.exports[&entry.root]
                .backend
                .restore_allocators(entry.next_inode, entry.next_handle);
        }
        // Extra directories supplied on a rebound restore become new exports
        // allocated from the restored counters in ascending name order.
        if rebind_root {
            for (name, directory) in directories_by_name {
                let backend = Arc::new(PassthroughFs::from_dir_fd(directory.directory).map_err(
                    |error| {
                        mismatch(format!(
                            "the directory of export {name} is unusable: {error}"
                        ))
                    },
                )?);
                fs.insert_export(name.clone(), backend, directory.read_only)
                    .map_err(|error| mismatch(format!("cannot add export {name}: {error}")))?;
            }
        }
        Ok(fs)
    }
}
