// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio-fs device state: what a snapshot keeps and how it is checked.
//!
//! [`FsState`] is Postcard-encoded into the payload of a [`DeviceSnapshot`].
//! Its checks run on both ends. The reader treats the payload as untrusted
//! input: a length above the limits is refused before decoding, and a state
//! that disagrees with itself is refused before one host file is reopened.
//! The writer runs the same checks, so it never emits a state this build
//! would refuse. Directory contents, host descriptors and host paths are
//! never part of the state.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use super::fuse::{KERNEL_MINOR_VERSION, KERNEL_VERSION, ROOT_ID};
pub(crate) use crate::virtio::queue::QueueSnapshot;
use crate::virtio::{DeviceSnapshot, SnapshotError};

/// `format` of every virtio-fs device state: the virtio device ID.
pub(crate) const FORMAT: u32 = 26;
/// The only `version` this build writes and reads.
pub(crate) const VERSION: u32 = 3;
/// Largest payload accepted for decoding.
pub(crate) const MAX_PAYLOAD_BYTES: usize = 64 << 20;
/// The queues the device serves: one for hiprio requests, one for requests.
const QUEUE_COUNT: usize = 2;
/// Largest number of exports accepted in one state.
pub(crate) const MAX_EXPORTS: usize = 1 << 16;
/// Largest number of nodes accepted in one state.
pub(crate) const MAX_NODES: usize = 1 << 20;
/// Largest number of handles accepted in one state.
pub(crate) const MAX_HANDLES: usize = 1 << 20;
/// Largest number of visible inode numbers accepted in one state.
pub(crate) const MAX_IDENTITIES: usize = 1 << 22;
/// Longest path a node may name, in bytes across its components.
pub(crate) const MAX_PATH_BYTES: usize = 4096;
/// Longest file handle in one node. The kernel returns no more than this.
pub(crate) const MAX_HANDLE_BYTES: usize = libc::MAX_HANDLE_SZ as usize;

/// The FUSE session and the queue cursors that address the saved guest RAM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FsSnapshot {
    pub(crate) session: FsState,
    #[serde(deserialize_with = "deserialize_bounded_queues")]
    pub(crate) queues: Vec<QueueSnapshot>,
}

/// The state of one virtio-fs device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FsState {
    /// The device tag. A restoring device must be built with the same one.
    pub(crate) tag: String,
    /// Whether the guest completed `FUSE_INIT`.
    pub(crate) fuse_initialized: bool,
    /// The options `FUSE_INIT` negotiated.
    pub(crate) fuse_options: u64,
    /// The protocol version the handshake replied with; it must equal this build's.
    pub(crate) fuse_version: (u32, u32),
    /// The registered exports, by ascending root.
    #[serde(deserialize_with = "deserialize_bounded_exports")]
    pub(crate) exports: Vec<ExportState>,
    /// The nodes the guest still references, by ascending number. Export roots included.
    #[serde(deserialize_with = "deserialize_bounded_nodes")]
    pub(crate) nodes: Vec<NodeState>,
    /// The handles the guest still holds, by ascending number.
    #[serde(deserialize_with = "deserialize_bounded_handles")]
    pub(crate) handles: Vec<HandleState>,
    /// Every inode number the guest has seen, by ascending key, including those whose node was forgotten.
    #[serde(deserialize_with = "deserialize_bounded_identities")]
    pub(crate) identities: Vec<IdentityState>,
    /// The node allocator. It is restored as saved, so a new node never repeats a saved number.
    pub(crate) next_node: u64,
    /// The identity allocator, restored as saved.
    pub(crate) next_identity: u64,
    /// The handle allocator, restored as saved.
    pub(crate) next_handle: u64,
}
/// One export. The directory is not part of the state; the caller supplies it on restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExportState {
    /// The root's node number, which is also the registry key.
    pub(crate) root: u64,
    /// The inode number the guest sees for the root.
    pub(crate) identity: u64,
    /// The export name: one directory below the aggregate root.
    pub(crate) name: String,
    pub(crate) read_only: bool,
    /// The backend's inode allocator, restored as saved.
    pub(crate) next_inode: u64,
    /// The backend's handle allocator, restored as saved.
    pub(crate) next_handle: u64,
}

/// One node the guest still references.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NodeState {
    /// The node number the guest sees.
    pub(crate) node: u64,
    /// The inode number the guest sees.
    pub(crate) identity: u64,
    /// The root of the export the node belongs to.
    pub(crate) export_root: u64,
    /// The lookups the guest still holds on the node.
    pub(crate) lookups: u64,
    /// The backend's inode number, restored as saved.
    pub(crate) local: u64,
    /// How to find the node below the export root.
    pub(crate) location: NodeLocation,
    /// The host device and inode the node was saved as, to verify on restore.
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    /// The file handle `name_to_handle_at` returned, when the file system provides one.
    pub(crate) handle: Option<FileHandle>,
}

/// Where a node sits inside its export.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NodeLocation {
    /// One component per name; empty for an export root.
    Path(#[serde(deserialize_with = "deserialize_bounded_path")] Vec<Vec<u8>>),
    /// The host file could no longer be found below the export root.
    Invalid,
}

/// A file handle from `name_to_handle_at`. The mount ID is not kept: it changes on restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileHandle {
    pub(crate) handle_type: i32,
    #[serde(deserialize_with = "deserialize_bounded_handle")]
    pub(crate) handle: Vec<u8>,
}

/// One handle the guest still holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HandleState {
    /// The handle number the guest holds.
    pub(crate) fh: u64,
    /// The node the handle is open on; `1` for a directory handle on the aggregate root.
    pub(crate) node: u64,
    /// The backend's handle number, restored as saved; `0` on the aggregate root.
    pub(crate) local: u64,
    /// The POSIX open flags of the OPEN, CREATE or OPENDIR request.
    pub(crate) flags: u32,
    pub(crate) directory: bool,
}

/// One inode number the guest has seen. It outlives its node, so it travels without a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IdentityState {
    /// The root of the export the file belongs to.
    pub(crate) export_root: u64,
    /// The host device, inode and mount ID the number was given for.
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) mount_id: u64,
    /// The inode number the guest sees.
    pub(crate) identity: u64,
}

/// Deserializes a sequence with at most `MAX` elements so untrusted varint
/// lengths fail during decoding instead of after allocating an unbounded `Vec`.
fn deserialize_bounded_vec<'de, D, T, const MAX: usize>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct BoundedSeq<T, const MAX: usize>(std::marker::PhantomData<T>);

    impl<'de, T, const MAX: usize> Visitor<'de> for BoundedSeq<T, MAX>
    where
        T: Deserialize<'de>,
    {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "at most {MAX} entries")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            if let Some(hint) = seq.size_hint()
                && hint > MAX
            {
                return Err(de::Error::custom("sequence exceeds maximum length"));
            }
            let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1024));
            while let Some(item) = seq.next_element()? {
                if items.len() == MAX {
                    return Err(de::Error::custom("sequence exceeds maximum length"));
                }
                items.push(item);
            }
            Ok(items)
        }
    }

    deserializer.deserialize_seq(BoundedSeq::<T, MAX>(std::marker::PhantomData))
}

fn deserialize_bounded_queues<'de, D>(deserializer: D) -> Result<Vec<QueueSnapshot>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, QueueSnapshot, 2>(deserializer)
}

fn deserialize_bounded_exports<'de, D>(deserializer: D) -> Result<Vec<ExportState>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, ExportState, MAX_EXPORTS>(deserializer)
}

fn deserialize_bounded_nodes<'de, D>(deserializer: D) -> Result<Vec<NodeState>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, NodeState, MAX_NODES>(deserializer)
}

fn deserialize_bounded_handles<'de, D>(deserializer: D) -> Result<Vec<HandleState>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, HandleState, MAX_HANDLES>(deserializer)
}

fn deserialize_bounded_identities<'de, D>(deserializer: D) -> Result<Vec<IdentityState>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, IdentityState, MAX_IDENTITIES>(deserializer)
}

fn deserialize_bounded_handle<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_vec::<D, u8, MAX_HANDLE_BYTES>(deserializer)
}

/// Deserializes a relative path whose joined byte length never exceeds [`MAX_PATH_BYTES`].
fn deserialize_bounded_path<'de, D>(deserializer: D) -> Result<Vec<Vec<u8>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedPath;

    impl<'de> Visitor<'de> for BoundedPath {
        type Value = Vec<Vec<u8>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "path components totaling at most {MAX_PATH_BYTES} bytes")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            if let Some(hint) = seq.size_hint()
                && hint > MAX_PATH_BYTES
            {
                return Err(de::Error::custom("path exceeds maximum length"));
            }
            let mut components: Vec<Vec<u8>> =
                Vec::with_capacity(seq.size_hint().unwrap_or(0).min(64));
            let mut total: usize = 0;
            while let Some(part) = seq.next_element_seed(BoundedBytes(MAX_PATH_BYTES))? {
                let sep = usize::from(!components.is_empty());
                total = total.saturating_add(sep).saturating_add(part.len());
                if part.is_empty() || total > MAX_PATH_BYTES {
                    return Err(de::Error::custom("path exceeds maximum length"));
                }
                components.push(part);
            }
            Ok(components)
        }
    }

    deserializer.deserialize_seq(BoundedPath)
}

/// Deserializes a single byte component with an upper bound before allocating.
struct BoundedBytes(usize);

impl<'de> de::DeserializeSeed<'de> for BoundedBytes {
    type Value = Vec<u8>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor(usize);

        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "at most {} bytes", self.0)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                if let Some(hint) = seq.size_hint()
                    && hint > self.0
                {
                    return Err(de::Error::custom("component exceeds maximum length"));
                }
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(256));
                while let Some(byte) = seq.next_element()? {
                    if out.len() == self.0 {
                        return Err(de::Error::custom("component exceeds maximum length"));
                    }
                    out.push(byte);
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(BytesVisitor(self.0))
    }
}

/// Ends the enclosing function with a refusal that names what failed.
macro_rules! refuse {
    ($($arg:tt)*) => {
        return Err(refused(format!($($arg)*)))
    };
}
pub(crate) use refuse;

/// A snapshot refusal that carries its reason.
pub(crate) fn refused(reason: impl Into<String>) -> SnapshotError {
    SnapshotError::Refused(reason.into())
}

/// Encodes `state` into the device snapshot a state file stores. The writer
/// runs the reader's checks, so it never emits a state this build would refuse.
pub(crate) fn encode(state: &FsSnapshot) -> Result<DeviceSnapshot, SnapshotError> {
    check(state, &state.session.tag)?;
    let payload = postcard::to_allocvec(state)
        .map_err(|error| refused(format!("the state cannot be encoded: {error}")))?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        refuse!(
            "the encoded state is {} bytes, above the limit of {MAX_PAYLOAD_BYTES}",
            payload.len()
        );
    }
    Ok(DeviceSnapshot {
        format: FORMAT,
        version: VERSION,
        payload,
    })
}

/// Decodes a snapshot saved for the device `tag`, refusing anything this build cannot restore.
pub(crate) fn decode(snapshot: &DeviceSnapshot, tag: &str) -> Result<FsSnapshot, SnapshotError> {
    if snapshot.format != FORMAT {
        refuse!("format {} is not virtio-fs ({FORMAT})", snapshot.format);
    }
    if snapshot.version != VERSION {
        refuse!(
            "version {} is not supported; this build reads {VERSION}",
            snapshot.version
        );
    }
    if snapshot.payload.len() > MAX_PAYLOAD_BYTES {
        refuse!(
            "the payload is {} bytes, above the limit of {MAX_PAYLOAD_BYTES}",
            snapshot.payload.len()
        );
    }
    let (state, trailing) = postcard::take_from_bytes::<FsSnapshot>(&snapshot.payload)
        .map_err(|error| refused(format!("the payload is not a virtio-fs state: {error}")))?;
    if !trailing.is_empty() {
        refuse!("{} bytes follow the state", trailing.len());
    }
    check(&state, tag)?;
    Ok(state)
}

/// Checks that `state` describes one consistent session of the device `tag`.
fn check_session(state: &FsState, tag: &str) -> Result<(), SnapshotError> {
    if state.tag != tag {
        refuse!("the state was saved for another device tag");
    }
    if state.fuse_version != (KERNEL_VERSION, KERNEL_MINOR_VERSION) {
        refuse!(
            "the state negotiated FUSE {}.{} and this build speaks {KERNEL_VERSION}.{KERNEL_MINOR_VERSION}",
            state.fuse_version.0,
            state.fuse_version.1
        );
    }
    let exports = check_exports(state)?;
    let (nodes, carriers, inodes) = check_nodes(state, &exports)?;
    check_identities(state, &exports, carriers)?;
    let handles = check_handles(state, &nodes)?;
    check_allocators(state, &nodes, &inodes, &handles)
}

/// A snapshot carries one queue state per queue and no in-flight requests.
fn check(snapshot: &FsSnapshot, tag: &str) -> Result<(), SnapshotError> {
    if snapshot.queues.len() != QUEUE_COUNT {
        refuse!(
            "the snapshot holds {} queues and the device serves {QUEUE_COUNT}",
            snapshot.queues.len()
        );
    }
    if snapshot.queues.iter().any(|q| q.next_avail != q.next_used) {
        refuse!("virtio-fs snapshot queue indices diverge");
    }
    check_session(&snapshot.session, tag)
}

/// Returns each export by root after validating names, roots and identities.
fn check_exports(state: &FsState) -> Result<BTreeMap<u64, u64>, SnapshotError> {
    bound(state.exports.len(), MAX_EXPORTS, "export")?;
    let by_root: BTreeMap<u64, u64> = state
        .exports
        .iter()
        .map(|export| (export.root, export.identity))
        .collect();
    let names: BTreeSet<&str> = state
        .exports
        .iter()
        .map(|export| export.name.as_str())
        .collect();
    if by_root.len() != state.exports.len() || names.len() != state.exports.len() {
        refuse!("two exports share a root or a name");
    }
    let mut identities = BTreeSet::new();
    if by_root
        .values()
        .any(|identity| !identities.insert(*identity))
    {
        refuse!("two exports share a visible inode number");
    }
    if state
        .exports
        .iter()
        .any(|export| !component(export.name.as_bytes()))
    {
        refuse!("an export name is not one path component");
    }
    Ok(by_root)
}

/// Checks that every identity belongs to an export, keeps root identities
/// reserved, and maps each mount-specific host inode to one visible number
/// and back. A row that carries a saved node's number must match that node.
fn check_identities(
    state: &FsState,
    exports: &BTreeMap<u64, u64>,
    mut carriers: Nodes<'_>,
) -> Result<(), SnapshotError> {
    bound(state.identities.len(), MAX_IDENTITIES, "identity")?;
    if state.identities.is_empty() {
        return Ok(());
    }
    if !state.fuse_initialized {
        refuse!("uninitialized session cannot contain identities");
    }
    let mut keys = BTreeSet::new();
    let mut numbers: BTreeSet<_> = exports.values().copied().collect();
    for identity in &state.identities {
        let (root, dev, ino) = (identity.export_root, identity.dev, identity.ino);
        if !exports.contains_key(&root) {
            refuse!("an identity belongs to no export");
        }
        if identity.identity <= ROOT_ID {
            refuse!(
                "identity {} is reserved for the aggregate root",
                identity.identity
            );
        }
        if !keys.insert((root, dev, ino, identity.mount_id)) {
            refuse!("two identities share one host inode");
        }
        if !numbers.insert(identity.identity) {
            refuse!(
                "two host inodes share the visible inode number {}",
                identity.identity
            );
        }
        // A matching identity row supplies the node's mount ID. Another mount
        // can have the same device and inode under a different visible number.
        if let Some(node) = carriers.remove(&identity.identity)
            && host_inode(node) != (root, dev, ino)
        {
            refuse!(
                "identity {} disagrees with a node about its host inode",
                identity.identity
            );
        }
    }
    for node in carriers.into_values().filter(|node| {
        node.node != node.export_root && matches!(node.location, NodeLocation::Path(_))
    }) {
        let (root, dev, ino) = host_inode(node);
        // Without a mount ID, a reopenable child could replace an identity
        // already recorded for the same host file on restore.
        if keys
            .range((root, dev, ino, 0)..=(root, dev, ino, u64::MAX))
            .next()
            .is_some()
        {
            refuse!(
                "node {} has no mount ID to distinguish its host inode from a saved identity",
                node.node
            );
        }
    }
    Ok(())
}

/// The nodes of a state, indexed by node or visible inode number.
type Nodes<'a> = BTreeMap<u64, &'a NodeState>;
/// The highest backend number each export uses.
type Highest = BTreeMap<u64, u64>;

/// Indexes nodes by node number and visible inode number, preferring the
/// reopenable node for each identity. Tracks the highest backend inode per export.
fn check_nodes<'a>(
    state: &'a FsState,
    exports: &BTreeMap<u64, u64>,
) -> Result<(Nodes<'a>, Nodes<'a>, Highest), SnapshotError> {
    bound(state.nodes.len(), MAX_NODES, "node")?;
    let mut nodes = BTreeMap::new();
    let mut carriers = BTreeMap::new();
    let mut locals = BTreeSet::new();
    let mut inodes = BTreeMap::new();
    for node in &state.nodes {
        if node.node <= ROOT_ID {
            refuse!(
                "node number {} is reserved for the aggregate root",
                node.node
            );
        }
        if node.identity <= ROOT_ID {
            refuse!(
                "node {} uses identity {}, which is reserved for the aggregate root",
                node.node,
                node.identity
            );
        }
        if !exports.contains_key(&node.export_root) {
            refuse!("node {} belongs to no export", node.node);
        }
        // Restore holds one lookup of its own on every node below a root.
        if node.lookups == u64::MAX {
            refuse!("node {} holds more lookups than can be restored", node.node);
        }
        if let Some(handle) = &node.handle
            && handle.handle.len() > MAX_HANDLE_BYTES
        {
            refuse!(
                "node {} carries a file handle longer than {MAX_HANDLE_BYTES} bytes",
                node.node
            );
        }
        if let Some(identity) = exports.get(&node.node) {
            // An export root belongs to itself, sits at the top of its export
            // and carries the identity of the export.
            if node.export_root != node.node
                || node.local != ROOT_ID
                || node.identity != *identity
                || !at_root(node)
            {
                refuse!("export {} has no root node at its own number", node.node);
            }
            if !state.fuse_initialized && node.lookups != 0 {
                refuse!(
                    "uninitialized session holds lookups on export root {}",
                    node.node
                );
            }
        } else {
            if !state.fuse_initialized {
                refuse!(
                    "uninitialized session cannot contain non-root node {}",
                    node.node
                );
            }
            // No other row may sit at the top of an export or share a backend inode.
            if at_root(node)
                || node.local == ROOT_ID
                || !locals.insert((node.export_root, node.local))
            {
                refuse!(
                    "node {} repeats a backend inode or sits at an export root",
                    node.node
                );
            }
            match &node.location {
                NodeLocation::Path(path) => check_path(path)?,
                NodeLocation::Invalid if node.handle.is_some() => {
                    refuse!("node {} is invalid but carries a file handle", node.node);
                }
                NodeLocation::Invalid => {}
            }
        }
        // A fresh lookup can reuse a stale node's visible inode number for the
        // same host file. Only the reopenable node can claim its mount key.
        match carriers.entry(node.identity) {
            Entry::Vacant(entry) => {
                entry.insert(node);
            }
            Entry::Occupied(mut entry) => {
                let other = *entry.get();
                let reopenable = matches!(node.location, NodeLocation::Path(_));
                if node.node == node.export_root
                    || other.node == other.export_root
                    || host_inode(node) != host_inode(other)
                    || (reopenable && matches!(other.location, NodeLocation::Path(_)))
                {
                    refuse!("two nodes share the visible inode number {}", node.identity);
                }
                if reopenable {
                    entry.insert(node);
                }
            }
        }
        raise(&mut inodes, node.export_root, node.local);
        if nodes.insert(node.node, node).is_some() {
            refuse!("two nodes share the number {}", node.node);
        }
    }
    // Restore finds each export root by number with a binary search.
    if state
        .nodes
        .windows(2)
        .any(|pair| pair[0].node >= pair[1].node)
    {
        refuse!("the nodes are not in ascending order");
    }
    if let Some(root) = exports.keys().find(|root| !nodes.contains_key(root)) {
        refuse!("export {root} has no root node at its own number");
    }
    Ok((nodes, carriers, inodes))
}

fn host_inode(node: &NodeState) -> (u64, u64, u64) {
    (node.export_root, node.dev, node.ino)
}

/// Whether `node` sits at the top of its export, which only an export root may.
fn at_root(node: &NodeState) -> bool {
    matches!(&node.location, NodeLocation::Path(path) if path.is_empty())
}

/// Returns the highest backend handle number of each export, after checking
/// each handle against the node it is open on.
fn check_handles(state: &FsState, nodes: &Nodes) -> Result<BTreeMap<u64, u64>, SnapshotError> {
    bound(state.handles.len(), MAX_HANDLES, "handle")?;
    if !state.fuse_initialized && !state.handles.is_empty() {
        refuse!("uninitialized session cannot contain open handles");
    }
    let mut numbers = BTreeSet::new();
    let mut locals = BTreeSet::new();
    let mut open = BTreeSet::new();
    let mut handles = BTreeMap::new();
    for handle in &state.handles {
        if handle.fh == 0 || !numbers.insert(handle.fh) {
            refuse!("two handles share the number {} or it is zero", handle.fh);
        }
        if handle.node == ROOT_ID {
            if !handle.directory || handle.local != 0 {
                refuse!(
                    "handle {} is not a valid directory handle on the aggregate root",
                    handle.fh
                );
            }
            continue;
        }
        let Some(node) = nodes.get(&handle.node) else {
            refuse!("handle {} is open on no saved node", handle.fh);
        };
        if !locals.insert((node.export_root, handle.local)) {
            refuse!(
                "export {} lists backend handle {} twice",
                node.export_root,
                handle.local
            );
        }
        open.insert(node.node);
        raise(&mut handles, node.export_root, handle.local);
    }
    // A node the guest neither looks up nor holds open would never be reclaimed again.
    if let Some(node) = state
        .nodes
        .iter()
        .find(|node| node.lookups == 0 && node.local != ROOT_ID && !open.contains(&node.node))
    {
        refuse!("node {} is neither looked up nor open", node.node);
    }
    Ok(handles)
}

/// Checks every allocator against the largest number its table uses.
fn check_allocators(
    state: &FsState,
    nodes: &Nodes,
    inodes: &Highest,
    handles: &Highest,
) -> Result<(), SnapshotError> {
    let numbers = [
        (
            "node",
            state.next_node,
            nodes.keys().copied().max().unwrap_or(ROOT_ID),
        ),
        (
            "identity",
            state.next_identity,
            state
                .nodes
                .iter()
                .map(|node| node.identity)
                .chain(state.identities.iter().map(|identity| identity.identity))
                .max()
                .unwrap_or(ROOT_ID),
        ),
        (
            "handle",
            state.next_handle,
            state
                .handles
                .iter()
                .map(|handle| handle.fh)
                .max()
                .unwrap_or(0),
        ),
    ];
    for (table, next, highest) in numbers {
        if next <= highest {
            refuse!("the {table} allocator {next} does not exceed the saved {table} {highest}");
        }
    }
    for export in &state.exports {
        let inode = inodes.get(&export.root).copied().unwrap_or(ROOT_ID);
        let handle = handles.get(&export.root).copied().unwrap_or(0);
        if export.next_inode <= inode || export.next_handle <= handle {
            refuse!(
                "export {} has an allocator that does not exceed the numbers it saved",
                export.root
            );
        }
    }
    Ok(())
}

/// Refuses a table longer than `max`, before anything indexes into it.
fn bound(len: usize, max: usize, table: &str) -> Result<(), SnapshotError> {
    if len > max {
        refuse!("the state lists more than {max} {table} entries");
    }
    Ok(())
}

/// Raises the highest backend number recorded for `export`.
fn raise(highest: &mut Highest, export: u64, number: u64) {
    let top = highest.entry(export).or_insert(0);
    *top = (*top).max(number);
}

/// Checks a path below an export root: every component is a real name and the
/// whole stays within [`MAX_PATH_BYTES`].
fn check_path(path: &[Vec<u8>]) -> Result<(), SnapshotError> {
    let bytes: usize = path
        .iter()
        .map(Vec::len)
        .sum::<usize>()
        .saturating_add(path.len().saturating_sub(1));
    if bytes > MAX_PATH_BYTES {
        refuse!("a path is longer than {MAX_PATH_BYTES} bytes");
    }
    if path.iter().any(|entry| !component(entry)) {
        refuse!("a path has an empty, rooted or relative component");
    }
    Ok(())
}

/// Whether `name` can be one component of a path below an export root.
fn component(name: &[u8]) -> bool {
    !name.is_empty()
        && !name.iter().any(|byte| matches!(byte, b'/' | 0))
        && !matches!(name, b"." | b"..")
}
