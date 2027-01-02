//! Qcow2 disk image management.
//!
//! Creates and manages qcow2 disk images for Box block devices.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use qcow2_rs::meta::Qcow2Header;

use super::constants::qcow2::{BLOCK_SIZE, CLUSTER_BITS, DEFAULT_DISK_SIZE_GB, REFCOUNT_ORDER};
use super::{Disk, DiskFormat};

/// Parsed qcow2 header information.
#[allow(dead_code)]
#[derive(Debug)]
struct Qcow2HeaderInfo {
    #[allow(dead_code)]
    version: u32,
    size: u64,
    #[allow(dead_code)]
    cluster_bits: u32,
}

/// Helper for qcow2 disk operations.
pub struct Qcow2Helper;

impl Qcow2Helper {
    /// Create a qcow2 disk image at the specified path (uses native Rust implementation).
    ///
    /// The disk is sparse (10GB virtual size, ~200KB actual until written).
    /// Returns a RAII-managed Disk that auto-cleans up on drop (unless persistent).
    ///
    /// # Arguments
    /// * `disk_path` - Path where the disk should be created
    /// * `persistent` - If true, disk won't be deleted on drop (used for base disks)
    #[allow(dead_code)]
    pub fn create_disk(disk_path: &Path, persistent: bool) -> BoxliteResult<Disk> {
        // Ensure parent directory exists
        if let Some(parent) = disk_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create parent directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        if disk_path.exists() {
            tracing::debug!("Disk already exists: {}", disk_path.display());
            return Ok(Disk::new(
                disk_path.to_path_buf(),
                DiskFormat::Qcow2,
                persistent,
            ));
        }

        tracing::info!(
            "Creating qcow2 disk: {} ({}GB sparse)",
            disk_path.display(),
            DEFAULT_DISK_SIZE_GB
        );

        let size_bytes = DEFAULT_DISK_SIZE_GB * 1024 * 1024 * 1024;

        // Calculate required metadata size
        let (rc_table, rc_block, _l1_table) = Qcow2Header::calculate_meta_params(
            size_bytes,
            CLUSTER_BITS,
            REFCOUNT_ORDER,
            BLOCK_SIZE,
        );
        let clusters = 1 + rc_table.1 + rc_block.1;
        let buffer_size = ((clusters as usize) << CLUSTER_BITS) + BLOCK_SIZE;

        let mut header_buf = vec![0u8; buffer_size];
        Qcow2Header::format_qcow2(
            &mut header_buf,
            size_bytes,
            CLUSTER_BITS,
            REFCOUNT_ORDER,
            BLOCK_SIZE,
        )
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to format qcow2 header for disk {}: {}",
                disk_path.display(),
                e
            ))
        })?;

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(disk_path)
            .map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create disk file {}: {}",
                    disk_path.display(),
                    e
                ))
            })?;

        file.write_all(&header_buf).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to write qcow2 header to disk {}: {}",
                disk_path.display(),
                e
            ))
        })?;

        tracing::info!("Created qcow2 disk: {}", disk_path.display());
        Ok(Disk::new(
            disk_path.to_path_buf(),
            DiskFormat::Qcow2,
            persistent,
        ))
    }

    /// Create a qcow2 disk image using external qemu-img binary.
    #[allow(dead_code)]
    fn create_disk_external(disk_path: &Path, persistent: bool) -> BoxliteResult<Disk> {
        // Ensure parent directory exists
        if let Some(parent) = disk_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create parent directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        if disk_path.exists() {
            tracing::debug!("Disk already exists: {}", disk_path.display());
            return Ok(Disk::new(
                disk_path.to_path_buf(),
                DiskFormat::Qcow2,
                persistent,
            ));
        }

        tracing::info!(
            "Creating qcow2 disk: {} ({}GB sparse)",
            disk_path.display(),
            DEFAULT_DISK_SIZE_GB
        );

        let output = Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(disk_path)
            .arg(format!("{}G", DEFAULT_DISK_SIZE_GB))
            .output()
            .map_err(|e| BoxliteError::Storage(format!("Failed to run qemu-img: {}", e)))?;

        if !output.status.success() {
            return Err(BoxliteError::Storage(format!(
                "Failed to create qcow2 disk {}: {}",
                disk_path.display(),
                String::from_utf8_lossy(&output.stderr)
            )));
        }

        tracing::info!("Created qcow2 disk: {}", disk_path.display());
        Ok(Disk::new(
            disk_path.to_path_buf(),
            DiskFormat::Qcow2,
            persistent,
        ))
    }

    /// Create COW child disk from base disk.
    ///
    /// PERF: Uses native Rust implementation instead of qemu-img subprocess.
    /// This reduces COW disk creation from ~28ms (subprocess) to ~1ms (native).
    ///
    /// This creates a qcow2 disk that uses the base disk as a backing file.
    /// Reads come from the base (shared), writes go to the child (per-box).
    /// The new child header is synced to disk before returning.
    ///
    /// # Arguments
    /// * `base_disk` - Path to base disk (read-only, shared)
    /// * `backing_format` - Format of the backing file (Raw or Qcow2)
    /// * `child_path` - Path where the child disk should be created
    /// * `virtual_size` - Virtual size of the disk in bytes
    ///
    /// # Returns
    /// RAII-managed Disk (auto-cleanup on drop)
    pub fn create_cow_child_disk(
        base_disk: &Path,
        backing_format: BackingFormat,
        child_path: &Path,
        virtual_size: u64,
    ) -> BoxliteResult<Disk> {
        Self::create_cow_child_disk_impl(
            base_disk,
            backing_format,
            child_path,
            virtual_size,
            true,
            false,
        )
    }

    /// Create a COW child from an already verified, canonical backing path
    /// without waiting for disk durability.
    pub(crate) fn create_cow_child_disk_unsynced(
        canonical_base_disk: &Path,
        backing_format: BackingFormat,
        child_path: &Path,
        virtual_size: u64,
    ) -> BoxliteResult<Disk> {
        Self::create_cow_child_disk_impl(
            canonical_base_disk,
            backing_format,
            child_path,
            virtual_size,
            false,
            true,
        )
    }

    fn create_cow_child_disk_impl(
        base_disk: &Path,
        backing_format: BackingFormat,
        child_path: &Path,
        virtual_size: u64,
        sync: bool,
        backing_is_canonical: bool,
    ) -> BoxliteResult<Disk> {
        // Ensure parent directory exists
        if let Some(parent) = child_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create parent directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        if child_path.exists() {
            tracing::debug!("Child disk already exists: {}", child_path.display());
            return Ok(Disk::new(
                child_path.to_path_buf(),
                DiskFormat::Qcow2,
                false,
            ));
        }

        tracing::info!(
            "Creating COW child disk: {} (backing: {}, format: {})",
            child_path.display(),
            base_disk.display(),
            backing_format.as_str()
        );

        let canonical_path;
        let backing_path = if backing_is_canonical {
            base_disk
        } else {
            canonical_path = base_disk.canonicalize().map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to canonicalize backing path {}: {e}",
                    base_disk.display()
                ))
            })?;
            &canonical_path
        };
        Self::write_cow_child_header(child_path, backing_path, backing_format, virtual_size, sync)?;

        tracing::info!("Created COW child disk: {}", child_path.display());
        // COW children are per-box, should be cleaned up
        Ok(Disk::new(
            child_path.to_path_buf(),
            DiskFormat::Qcow2,
            false,
        ))
    }

    /// Get the virtual size of a qcow2 disk image.
    #[allow(dead_code)]
    pub fn qcow2_virtual_size(path: &Path) -> BoxliteResult<u64> {
        let header = Self::read_qcow2_header(path)?;
        Ok(header.size)
    }

    /// Flatten a QCOW2 backing chain into a standalone QCOW2 file.
    ///
    /// Reads `src` and its entire backing chain, merging all COW layers into
    /// a single standalone QCOW2 at `dst` with no backing file reference.
    /// Only non-zero clusters are written (sparse output).
    ///
    /// Equivalent to: `qemu-img convert -O qcow2 <src> <dst>`
    ///
    /// Errors on compressed clusters (bit 62 in L2 entries).
    pub fn flatten(src: &Path, dst: &Path) -> BoxliteResult<()> {
        tracing::info!(
            src = %src.display(),
            dst = %dst.display(),
            "Flattening QCOW2 disk image"
        );

        // Open the full backing chain (top layer first, base last).
        Self::write_flattened(Self::open_flatten_chain(src)?, dst)
    }

    /// Flatten `top` using pre-validated backing file descriptors captured for
    /// this single export transaction so Resume cannot swap backing files.
    pub(crate) fn flatten_with_backing_files(
        top: &Path,
        backing_files: &[(PathBuf, std::fs::File)],
        dst: &Path,
    ) -> BoxliteResult<()> {
        let mut files = backing_files.iter();
        let mut is_top = true;
        let chain = Self::load_chain(top, |path| {
            if is_top {
                is_top = false;
                return FlattenLayer::open(path);
            }
            let (_, file) = files
                .next()
                .filter(|(expected, _)| expected == path)
                .ok_or_else(|| {
                    BoxliteError::Storage(format!(
                        "unexpected backing disk during flatten: {}",
                        path.display()
                    ))
                })?;
            FlattenLayer::from_file(path, file.try_clone()?)
        })?;
        if files.next().is_some() {
            return Err(BoxliteError::Storage(
                "incomplete backing chain during flatten".into(),
            ));
        }
        Self::write_flattened(chain, dst)
    }

    fn write_flattened(mut chain: Vec<FlattenLayer>, dst: &Path) -> BoxliteResult<()> {
        use std::io::{Seek, SeekFrom, Write};

        let (virtual_size, cluster_bits) = match &chain[0] {
            FlattenLayer::Qcow2 {
                virtual_size,
                cluster_bits,
                ..
            } => (*virtual_size, *cluster_bits),
            FlattenLayer::Raw { .. } => {
                return Err(BoxliteError::Storage(
                    "flatten: source file is not QCOW2".into(),
                ));
            }
        };

        let cluster_size = 1u64 << cluster_bits;
        let num_virtual_clusters = virtual_size.div_ceil(cluster_size);
        let l2_entries = cluster_size / 8;
        let num_l1 = num_virtual_clusters.div_ceil(l2_entries) as u32;
        let l1_clusters = ((num_l1 as u64) * 8).div_ceil(cluster_size);

        // Output layout:
        //   Cluster 0:                             Header
        //   Clusters 1..1+l1_clusters:             L1 table
        //   Clusters l2_start..l2_start+num_l1:    L2 tables (pre-allocated slots)
        //   Clusters data_start..:                 Data clusters
        //   After data:                            Refcount table + blocks
        let l2_start = 1 + l1_clusters;
        let data_start = l2_start + num_l1 as u64;

        let mut output = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dst)
            .map_err(|e| {
                BoxliteError::Storage(format!("Failed to create {}: {}", dst.display(), e))
            })?;

        // Phase 1: Write data clusters, building L2 tables in memory.
        let mut l2_tables: Vec<Vec<u64>> = vec![vec![0u64; l2_entries as usize]; num_l1 as usize];
        let mut next_data_cluster = data_start;
        let zero_cluster = vec![0u8; cluster_size as usize];

        for vc in 0..num_virtual_clusters {
            // Resolve cluster through the chain (top-to-bottom).
            let mut data = None;
            for layer in chain.iter_mut() {
                if let Some(d) = layer.read_cluster(vc, cluster_size)? {
                    data = Some(d);
                    break;
                }
            }

            if let Some(ref d) = data
                && d.as_slice() != zero_cluster.as_slice()
            {
                let offset = next_data_cluster * cluster_size;
                output
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| BoxliteError::Storage(format!("flatten: data seek: {}", e)))?;
                output
                    .write_all(d)
                    .map_err(|e| BoxliteError::Storage(format!("flatten: data write: {}", e)))?;

                let l1_idx = (vc / l2_entries) as usize;
                let l2_idx = (vc % l2_entries) as usize;
                l2_tables[l1_idx][l2_idx] = offset | QCOW2_OFLAG_COPIED;
                next_data_cluster += 1;
            }
        }

        // Phase 2: Calculate refcount layout.
        let rc_entries_per_block = cluster_size / 2; // 16-bit refcounts
        let rc_table_cluster = next_data_cluster;
        let rc_block_start = rc_table_cluster + 1;
        // Iterate to handle the circular dependency (rc structures count themselves).
        let mut total_clusters = rc_block_start;
        loop {
            let blocks_needed = total_clusters.div_ceil(rc_entries_per_block);
            let new_total = rc_block_start + blocks_needed;
            if new_total <= total_clusters {
                break;
            }
            total_clusters = new_total;
        }
        let num_rc_blocks = total_clusters - rc_block_start;
        let rc_table_offset = rc_table_cluster * cluster_size;

        // Phase 3: Write L1 table.
        output
            .seek(SeekFrom::Start(cluster_size))
            .map_err(|e| BoxliteError::Storage(format!("flatten: L1 seek: {}", e)))?;
        for (i, l2) in l2_tables.iter().enumerate() {
            let has_data = l2.iter().any(|&e| e != 0);
            let entry: u64 = if has_data {
                ((l2_start + i as u64) * cluster_size) | QCOW2_OFLAG_COPIED
            } else {
                0
            };
            output
                .write_all(&entry.to_be_bytes())
                .map_err(|e| BoxliteError::Storage(format!("flatten: L1 write: {}", e)))?;
        }

        // Phase 4: Write L2 tables (only those with data).
        for (i, l2) in l2_tables.iter().enumerate() {
            if l2.iter().all(|&e| e == 0) {
                continue;
            }
            let offset = (l2_start + i as u64) * cluster_size;
            output
                .seek(SeekFrom::Start(offset))
                .map_err(|e| BoxliteError::Storage(format!("flatten: L2 seek: {}", e)))?;
            for entry in l2 {
                output
                    .write_all(&entry.to_be_bytes())
                    .map_err(|e| BoxliteError::Storage(format!("flatten: L2 write: {}", e)))?;
            }
        }

        // Phase 5: Write refcount table.
        output
            .seek(SeekFrom::Start(rc_table_offset))
            .map_err(|e| BoxliteError::Storage(format!("flatten: rc table seek: {}", e)))?;
        for i in 0..num_rc_blocks {
            let block_offset = (rc_block_start + i) * cluster_size;
            output
                .write_all(&block_offset.to_be_bytes())
                .map_err(|e| BoxliteError::Storage(format!("flatten: rc table write: {}", e)))?;
        }

        // Phase 6: Write refcount blocks.
        // Mark used clusters: header, L1, referenced L2 tables, data, rc table, rc blocks.
        let mut used = vec![false; total_clusters as usize];
        used[0] = true; // header
        for c in 1..1 + l1_clusters {
            used[c as usize] = true; // L1
        }
        for (i, l2) in l2_tables.iter().enumerate() {
            if l2.iter().any(|&e| e != 0) {
                used[(l2_start + i as u64) as usize] = true; // L2
            }
        }
        for c in data_start..next_data_cluster {
            used[c as usize] = true; // data
        }
        used[rc_table_cluster as usize] = true; // rc table
        for c in rc_block_start..total_clusters {
            used[c as usize] = true; // rc blocks
        }

        for bi in 0..num_rc_blocks {
            let block_offset = (rc_block_start + bi) * cluster_size;
            output
                .seek(SeekFrom::Start(block_offset))
                .map_err(|e| BoxliteError::Storage(format!("flatten: rc block seek: {}", e)))?;
            let first = (bi * rc_entries_per_block) as usize;
            for c in 0..rc_entries_per_block as usize {
                let refcount: u16 = if first + c < used.len() && used[first + c] {
                    1
                } else {
                    0
                };
                output.write_all(&refcount.to_be_bytes()).map_err(|e| {
                    BoxliteError::Storage(format!("flatten: rc block write: {}", e))
                })?;
            }
        }

        // Phase 7: Write QCOW2 v3 header at cluster 0 (standalone, no backing).
        output
            .seek(SeekFrom::Start(0))
            .map_err(|e| BoxliteError::Storage(format!("flatten: header seek: {}", e)))?;
        let mut hdr = [0u8; 112]; // 104 bytes header + 8 bytes end-of-extensions
        // Magic
        hdr[0..4].copy_from_slice(&QCOW2_MAGIC.to_be_bytes());
        // Version 3
        hdr[4..8].copy_from_slice(&3u32.to_be_bytes());
        // No backing file (offset=0, size=0) — bytes 8-19 stay zero
        // Cluster bits
        hdr[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
        // Virtual size
        hdr[24..32].copy_from_slice(&virtual_size.to_be_bytes());
        // Crypt method 0
        // L1 size
        hdr[36..40].copy_from_slice(&num_l1.to_be_bytes());
        // L1 table offset (cluster 1)
        hdr[40..48].copy_from_slice(&cluster_size.to_be_bytes());
        // Refcount table offset
        hdr[48..56].copy_from_slice(&rc_table_offset.to_be_bytes());
        // Refcount table clusters
        hdr[56..60].copy_from_slice(&1u32.to_be_bytes());
        // Refcount order (4 = 16-bit)
        hdr[96..100].copy_from_slice(&(REFCOUNT_ORDER as u32).to_be_bytes());
        // Header length
        hdr[100..104].copy_from_slice(&104u32.to_be_bytes());
        // Bytes 104-111: end-of-extensions marker (all zeros, already initialized)
        output
            .write_all(&hdr)
            .map_err(|e| BoxliteError::Storage(format!("flatten: header write: {}", e)))?;

        // Export consumes this transient image immediately; syncing it here would
        // only extend the VM quiesce window.

        tracing::info!(
            dst = %dst.display(),
            data_clusters = next_data_cluster - data_start,
            "Flattened QCOW2 disk image"
        );

        Ok(())
    }

    /// Open the full backing chain starting from `path`.
    ///
    /// Returns layers from top (index 0) to base (last index).
    fn open_flatten_chain(path: &Path) -> BoxliteResult<Vec<FlattenLayer>> {
        Self::load_chain(path, FlattenLayer::open)
    }

    fn load_chain(
        path: &Path,
        mut open: impl FnMut(&Path) -> BoxliteResult<(FlattenLayer, Option<String>)>,
    ) -> BoxliteResult<Vec<FlattenLayer>> {
        let mut chain = Vec::new();
        let mut current_path = path.to_path_buf();
        let mut expected_cluster_bits: Option<(PathBuf, u32)> = None;
        #[cfg(unix)]
        let mut seen = std::collections::HashSet::new();

        loop {
            if chain.len() > MAX_FLATTEN_BACKING_DEPTH {
                return Err(BoxliteError::Storage(format!(
                    "flatten: backing chain exceeds maximum depth of {MAX_FLATTEN_BACKING_DEPTH} at {}",
                    current_path.display()
                )));
            }
            let (layer, backing) = open(&current_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = layer.file().metadata().map_err(|e| {
                    BoxliteError::Storage(format!(
                        "Failed to stat {}: {}",
                        current_path.display(),
                        e
                    ))
                })?;
                if !seen.insert((meta.dev(), meta.ino())) {
                    return Err(BoxliteError::Storage(format!(
                        "flatten: backing chain cycle or duplicate file at {}",
                        current_path.display()
                    )));
                }
            }
            if let FlattenLayer::Qcow2 { cluster_bits, .. } = &layer {
                match &expected_cluster_bits {
                    None => {
                        expected_cluster_bits = Some((current_path.clone(), *cluster_bits));
                    }
                    Some((top_path, top_bits)) if *cluster_bits != *top_bits => {
                        return Err(BoxliteError::Storage(format!(
                            "flatten: cluster size mismatch between {} (cluster_bits={}) and {} (cluster_bits={})",
                            top_path.display(),
                            top_bits,
                            current_path.display(),
                            cluster_bits
                        )));
                    }
                    Some(_) => {}
                }
            }
            chain.push(layer);
            match backing {
                Some(bp) => current_path = PathBuf::from(bp),
                None => break,
            }
        }

        if chain.is_empty() {
            return Err(BoxliteError::Storage("flatten: empty backing chain".into()));
        }

        Ok(chain)
    }

    /// Read qcow2 header from disk file.
    #[allow(dead_code)]
    fn read_qcow2_header(path: &Path) -> BoxliteResult<Qcow2HeaderInfo> {
        use std::io::Read;

        let mut file = std::fs::File::open(path).map_err(|e| {
            BoxliteError::Storage(format!("Failed to open {}: {}", path.display(), e))
        })?;

        let mut header = [0u8; 104]; // qcow2 header is 104 bytes (v3)
        file.read_exact(&mut header).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to read header from {}: {}",
                path.display(),
                e
            ))
        })?;

        // Parse qcow2 header (big-endian)
        let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        if magic != 0x514649fb {
            // "QFI\xfb"
            return Err(BoxliteError::Storage(format!(
                "Invalid qcow2 magic in {}: 0x{:08x}",
                path.display(),
                magic
            )));
        }

        let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let size = u64::from_be_bytes([
            header[24], header[25], header[26], header[27], header[28], header[29], header[30],
            header[31],
        ]);
        let cluster_bits = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);

        Ok(Qcow2HeaderInfo {
            version,
            size,
            cluster_bits,
        })
    }

    /// Write a qcow2 v3 header with backing file reference.
    ///
    /// Creates a qcow2 file that uses another file as backing store for COW.
    /// The child starts empty - all reads go to backing file.
    fn write_cow_child_header(
        child_path: &Path,
        backing_path: &Path,
        backing_format: BackingFormat,
        virtual_size: u64,
        sync: bool,
    ) -> BoxliteResult<()> {
        use std::os::unix::fs::{FileExt, PermissionsExt};

        if !backing_path.is_absolute() {
            return Err(BoxliteError::Storage(format!(
                "COW child backing path must be absolute: {}",
                backing_path.display()
            )));
        }
        let backing_str = backing_path.to_string_lossy();

        let backing_bytes = backing_str.as_bytes();
        let backing_len = backing_bytes.len() as u32;

        // Backing format string for extension header
        let format_str = backing_format.as_str();
        let format_bytes = format_str.as_bytes();
        let format_len = format_bytes.len() as u32;

        // qcow2 v3 header layout:
        // 0-3:   magic (QFI\xfb)
        // 4-7:   version (3)
        // 8-15:  backing_file_offset
        // 16-19: backing_file_size
        // 20-23: cluster_bits (16 = 64KB clusters)
        // 24-31: size (virtual disk size)
        // 32-35: crypt_method (0 = none)
        // 36-39: l1_size
        // 40-47: l1_table_offset
        // 48-55: refcount_table_offset
        // 56-59: refcount_table_clusters
        // 60-63: nb_snapshots
        // 64-71: snapshots_offset
        // 72-79: incompatible_features
        // 80-87: compatible_features
        // 88-95: autoclear_features
        // 96-99: refcount_order (4 = 16-bit)
        // 100-103: header_length

        let cluster_bits: u32 = CLUSTER_BITS as u32;
        let cluster_size: u64 = 1u64 << cluster_bits;

        // Backing file goes right after the header (at offset 512)
        let backing_offset: u64 = 512;

        // L1 table calculation - correctly size L1 table for large disks
        // L2 covers cluster_size/8 clusters per L2 table (each L2 entry is 8 bytes)
        // L1 entries = ceil(virtual_size / bytes_per_l2) where bytes_per_l2 = (cluster_size/8) * cluster_size
        let l2_entries_per_table = cluster_size / 8; // entries per L2 table
        let bytes_per_l2 = l2_entries_per_table * cluster_size; // bytes covered by one L2 table
        let l1_entries = u32::try_from(virtual_size.div_ceil(bytes_per_l2))
            .map_err(|_| BoxliteError::Storage("COW child virtual_size exceeds L1 limit".into()))?;
        let l1_size = l1_entries;
        let l1_offset = cluster_size;

        // Calculate how many clusters the L1 table needs
        let l1_bytes = (l1_entries as u64) * 8; // each L1 entry is 8 bytes
        let l1_clusters = l1_bytes.div_ceil(cluster_size);

        // Place refcount table after L1 table (not at fixed cluster 2!)
        let refcount_table_cluster = 1 + l1_clusters; // cluster after L1
        let refcount_offset = cluster_size * refcount_table_cluster;
        let refcount_clusters = 1u32;

        // Refcount block is one cluster after refcount table
        let refcount_block_cluster = refcount_table_cluster + 1;
        let refcount_block_offset = cluster_size * refcount_block_cluster;

        // Total clusters needed: header(1) + L1(l1_clusters) + refcount_table(1) + refcount_block(1)
        let total_clusters = 1 + l1_clusters + 2;
        if total_clusters
            .checked_mul(2)
            .is_none_or(|bytes| bytes > cluster_size)
        {
            return Err(BoxliteError::Storage(
                "COW child metadata does not fit in one refcount block".into(),
            ));
        }
        let total_bytes = total_clusters * cluster_size;

        // Header extension starts at offset 104
        let header_extension_offset = 104usize;

        // Keep only the prefix containing the header and backing path.
        let header_len = backing_offset as usize + backing_bytes.len();
        if header_len > cluster_size as usize {
            return Err(BoxliteError::Storage(
                "COW child backing path is too long".into(),
            ));
        }
        let mut header = vec![0u8; header_len];

        // Write qcow2 v3 header
        // Magic (QFI\xfb)
        header[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
        // Version 3
        header[4..8].copy_from_slice(&3u32.to_be_bytes());
        // Backing file offset
        header[8..16].copy_from_slice(&backing_offset.to_be_bytes());
        // Backing file size
        header[16..20].copy_from_slice(&backing_len.to_be_bytes());
        // Cluster bits
        header[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
        // Virtual size
        header[24..32].copy_from_slice(&virtual_size.to_be_bytes());
        // Crypt method (0 = none)
        header[32..36].copy_from_slice(&0u32.to_be_bytes());
        // L1 size
        header[36..40].copy_from_slice(&l1_size.to_be_bytes());
        // L1 table offset
        header[40..48].copy_from_slice(&l1_offset.to_be_bytes());
        // Refcount table offset
        header[48..56].copy_from_slice(&refcount_offset.to_be_bytes());
        // Refcount table clusters
        header[56..60].copy_from_slice(&refcount_clusters.to_be_bytes());
        // Snapshots (0)
        header[60..64].copy_from_slice(&0u32.to_be_bytes());
        // Snapshots offset (0)
        header[64..72].copy_from_slice(&0u64.to_be_bytes());
        // Incompatible features (0)
        header[72..80].copy_from_slice(&0u64.to_be_bytes());
        // Compatible features (0)
        header[80..88].copy_from_slice(&0u64.to_be_bytes());
        // Autoclear features (0)
        header[88..96].copy_from_slice(&0u64.to_be_bytes());
        // Refcount order (4 = 16-bit refcounts)
        header[96..100].copy_from_slice(&(REFCOUNT_ORDER as u32).to_be_bytes());
        // Header length (104 for v3)
        header[100..104].copy_from_slice(&104u32.to_be_bytes());

        // Write backing format extension (type 0xE2792ACA)
        // This tells QEMU/libkrun the backing file format
        // Extension type: backing format (0xE2792ACA)
        header[header_extension_offset..header_extension_offset + 4]
            .copy_from_slice(&0xE2792ACAu32.to_be_bytes());
        // Extension length
        header[header_extension_offset + 4..header_extension_offset + 8]
            .copy_from_slice(&format_len.to_be_bytes());
        // Extension data (format string, padded to 8-byte boundary)
        header[header_extension_offset + 8..header_extension_offset + 8 + format_bytes.len()]
            .copy_from_slice(format_bytes);

        // End of extensions marker (type 0)
        let end_ext_offset = header_extension_offset + 8 + ((format_len as usize + 7) & !7);
        header[end_ext_offset..end_ext_offset + 4].copy_from_slice(&0u32.to_be_bytes());
        header[end_ext_offset + 4..end_ext_offset + 8].copy_from_slice(&0u32.to_be_bytes());

        // Write backing file path at offset 512
        header[backing_offset as usize..backing_offset as usize + backing_bytes.len()]
            .copy_from_slice(backing_bytes);

        // Refcount block: mark all metadata clusters as used (16-bit refcounts).
        let refcounts = 1u16.to_be_bytes().repeat(total_clusters as usize);

        (|| -> std::io::Result<()> {
            let parent = child_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut temp = tempfile::Builder::new()
                .prefix(".tmp.")
                .permissions(std::fs::Permissions::from_mode(0o666))
                .tempfile_in(parent)?;
            let file = temp.as_file();
            // Unwritten regions, including the empty L1 table, read as zeros.
            file.set_len(total_bytes)?;
            file.write_all_at(&header, 0)?;
            file.write_all_at(&refcount_block_offset.to_be_bytes(), refcount_offset)?;
            file.write_all_at(&refcounts, refcount_block_offset)?;
            if sync {
                file.sync_all()?;
            }
            std::fs::rename(temp.path(), child_path)?;
            temp.disable_cleanup(true);
            Ok(())
        })()
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to write COW child disk {}: {e}",
                child_path.display()
            ))
        })
    }

    /// Create COW child disk using external qemu-img binary.
    #[allow(dead_code)]
    fn create_cow_child_disk_external(base_disk: &Path, child_path: &Path) -> BoxliteResult<Disk> {
        // Ensure parent directory exists
        if let Some(parent) = child_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to create parent directory {}: {}",
                    parent.display(),
                    e
                ))
            })?;
        }

        if child_path.exists() {
            tracing::debug!("Child disk already exists: {}", child_path.display());
            return Ok(Disk::new(
                child_path.to_path_buf(),
                DiskFormat::Qcow2,
                false,
            ));
        }

        tracing::info!(
            "Creating COW child disk: {} (backing: {})",
            child_path.display(),
            base_disk.display()
        );

        // Use qemu-img to create child with backing file
        // Equivalent to: qemu-img create -f qcow2 -b base.qcow2 -F qcow2 child.qcow2
        let output = Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg("-b")
            .arg(base_disk)
            .arg("-F")
            .arg("qcow2")
            .arg(child_path)
            .output()
            .map_err(|e| {
                BoxliteError::Storage(format!("Failed to run qemu-img (is it installed?): {}", e))
            })?;

        if !output.status.success() {
            return Err(BoxliteError::Storage(format!(
                "Failed to create COW child disk {}: {}",
                child_path.display(),
                String::from_utf8_lossy(&output.stderr)
            )));
        }

        tracing::info!("Created COW child disk: {}", child_path.display());
        // COW children are per-box, should be cleaned up
        Ok(Disk::new(
            child_path.to_path_buf(),
            DiskFormat::Qcow2,
            false,
        ))
    }

    /// Create COW children for a container disk (and optional guest disk).
    ///
    /// Each child is backed by the source disk and starts empty — all reads go
    /// to the source, writes go to the child. The returned `Disk` handles are
    /// leaked so they persist beyond this call.
    #[allow(dead_code)] // Used by clone operations (not yet wired)
    pub fn clone_disk_pair(
        src_container: &Path,
        dst_container: &Path,
        src_guest: &Path,
        dst_dir: &Path,
    ) -> BoxliteResult<()> {
        use super::constants::filenames as disk_filenames;

        let container_size = Self::qcow2_virtual_size(src_container)?;

        // Leak Disk handles — clone creates persistent files that outlive this call.
        Self::create_cow_child_disk(
            src_container,
            BackingFormat::Qcow2,
            dst_container,
            container_size,
        )?
        .leak();

        if src_guest.exists() {
            let guest_size = Self::qcow2_virtual_size(src_guest)?;
            let dst_guest = dst_dir.join(disk_filenames::GUEST_ROOTFS_DISK);
            Self::create_cow_child_disk(src_guest, BackingFormat::Qcow2, &dst_guest, guest_size)?
                .leak();
        }

        Ok(())
    }
}

/// Why reading a qcow2 header failed.
///
/// The split matters for callers that decide whether to *discard* a disk: a
/// structurally [`Corrupt`](Qcow2HeaderError::Corrupt) overlay is unreadable and
/// safe to rebuild, whereas an [`Io`](Qcow2HeaderError::Io) fault is transient or
/// environmental and proves nothing about the file's contents — discarding on it
/// could destroy an intact overlay.
#[derive(Debug)]
pub enum Qcow2HeaderError {
    /// The file could not be read — open/seek/read failed for a reason other than
    /// hitting end-of-file. A transient or system I/O fault, not evidence of
    /// corruption.
    Io(std::io::Error),
    /// The bytes are not a valid qcow2 header: bad magic, truncated, or a
    /// non-UTF-8 backing path. The image is structurally corrupt.
    Corrupt(String),
}

impl std::fmt::Display for Qcow2HeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Qcow2HeaderError::Io(e) => write!(f, "I/O error: {e}"),
            Qcow2HeaderError::Corrupt(msg) => f.write_str(msg),
        }
    }
}

pub(crate) fn read_backing_file_from_file_checked(
    mut file: &std::fs::File,
    path: &Path,
) -> Result<Option<String>, Qcow2HeaderError> {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};

    // A short read (UnexpectedEof) means the file is truncated — structural
    // corruption; any other io::Error is a genuine I/O fault.
    fn on_read(path: &Path, e: std::io::Error, what: &str) -> Qcow2HeaderError {
        if e.kind() == ErrorKind::UnexpectedEof {
            Qcow2HeaderError::Corrupt(format!("qcow2 {} is truncated ({what})", path.display()))
        } else {
            Qcow2HeaderError::Io(e)
        }
    }

    file.rewind().map_err(Qcow2HeaderError::Io)?;

    // Read the first 20 bytes of the header
    let mut header = [0u8; 20];
    file.read_exact(&mut header)
        .map_err(|e| on_read(path, e, "header"))?;

    // Verify magic
    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if magic != QCOW2_MAGIC {
        return Err(Qcow2HeaderError::Corrupt(format!(
            "Invalid qcow2 magic in {}: 0x{:08x}",
            path.display(),
            magic
        )));
    }

    // Backing file offset (bytes 8-15) and size (bytes 16-19)
    let backing_offset = u64::from_be_bytes([
        header[8], header[9], header[10], header[11], header[12], header[13], header[14],
        header[15],
    ]);
    let backing_size = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);

    if backing_offset == 0 || backing_size == 0 {
        return Ok(None);
    }

    // Read backing file path
    file.seek(SeekFrom::Start(backing_offset))
        .map_err(Qcow2HeaderError::Io)?;

    let mut backing_buf = vec![0u8; backing_size as usize];
    file.read_exact(&mut backing_buf)
        .map_err(|e| on_read(path, e, "backing path"))?;

    let backing_path = String::from_utf8(backing_buf).map_err(|e| {
        Qcow2HeaderError::Corrupt(format!(
            "Invalid UTF-8 in backing file path of {}: {}",
            path.display(),
            e
        ))
    })?;

    Ok(Some(backing_path))
}

/// Read the backing file path from a qcow2 header, classifying failures as a
/// transient [`Io`](Qcow2HeaderError::Io) fault vs structural
/// [`Corrupt`](Qcow2HeaderError::Corrupt)ion.
///
/// Returns `Ok(None)` for a valid qcow2 with no backing file.
pub fn read_backing_file_path_checked(path: &Path) -> Result<Option<String>, Qcow2HeaderError> {
    let file = std::fs::File::open(path).map_err(Qcow2HeaderError::Io)?;
    read_backing_file_from_file_checked(&file, path)
}

/// Validate that an already-open file descriptor is a complete, standalone
/// QCOW2 v2/v3 image with no backing file and no external data file.
pub(crate) fn validate_standalone_qcow2_from_file(
    file: &std::fs::File,
    path: &Path,
) -> BoxliteResult<()> {
    use std::io::Seek;
    let mut reader = file;
    reader.rewind()?;
    let mut hdr = [0u8; 72];
    reader.read_exact(&mut hdr).map_err(|e| {
        BoxliteError::InvalidState(format!(
            "restore disk has truncated QCOW2 header {}: {e}",
            path.display()
        ))
    })?;

    let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let version = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
    let backing_offset = u64::from_be_bytes(hdr[8..16].try_into().unwrap());
    let backing_size = u32::from_be_bytes(hdr[16..20].try_into().unwrap());
    let cluster_bits = u32::from_be_bytes(hdr[20..24].try_into().unwrap());
    let size = u64::from_be_bytes(hdr[24..32].try_into().unwrap());

    if magic != QCOW2_MAGIC || !matches!(version, 2 | 3) {
        return Err(BoxliteError::InvalidState(format!(
            "restore disk is not a valid QCOW2 v2/v3 image: {}",
            path.display()
        )));
    }
    if backing_offset != 0 || backing_size != 0 {
        return Err(BoxliteError::InvalidState(format!(
            "restore disk must be standalone without backing file: {}",
            path.display()
        )));
    }
    if !(9..=21).contains(&cluster_bits) || size == 0 {
        return Err(BoxliteError::InvalidState(format!(
            "restore disk has invalid QCOW2 geometry (cluster_bits={cluster_bits}, size={size}): {}",
            path.display()
        )));
    }
    if version == 3 {
        let mut ext = [0u8; 32];
        reader.read_exact(&mut ext).map_err(|e| {
            BoxliteError::InvalidState(format!(
                "restore disk has truncated QCOW2 v3 header {}: {e}",
                path.display()
            ))
        })?;
        let incompatible_features = u64::from_be_bytes(ext[0..8].try_into().unwrap());
        let header_length = u32::from_be_bytes(ext[28..32].try_into().unwrap());
        if header_length < 104 {
            return Err(BoxliteError::InvalidState(format!(
                "restore disk has invalid QCOW2 v3 header_length={header_length}: {}",
                path.display()
            )));
        }
        if (incompatible_features & QCOW2_INCOMPAT_DATA_FILE) != 0 {
            return Err(BoxliteError::InvalidState(format!(
                "restore disk must not use QCOW2 external data file: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Read the backing file path from an already-open qcow2 descriptor without
/// reopening `path`.
pub(crate) fn read_backing_file_path_from_file(
    file: &std::fs::File,
    path: &Path,
) -> BoxliteResult<Option<String>> {
    read_backing_file_from_file_checked(file, path).map_err(|e| match e {
        Qcow2HeaderError::Io(io) => {
            BoxliteError::Storage(format!("Failed to read qcow2 {}: {io}", path.display()))
        }
        Qcow2HeaderError::Corrupt(msg) => BoxliteError::Storage(msg),
    })
}

/// Read the backing file path from a qcow2 disk image header.
///
/// Returns `None` if the qcow2 has no backing file (offset or size is 0).
/// Returns `Err` if the file is not a valid qcow2 image or cannot be read. Use
/// [`read_backing_file_path_checked`] when the caller needs to distinguish a
/// transient I/O fault from structural corruption.
pub fn read_backing_file_path(path: &Path) -> BoxliteResult<Option<String>> {
    read_backing_file_path_checked(path).map_err(|e| match e {
        Qcow2HeaderError::Io(io) => {
            BoxliteError::Storage(format!("Failed to read qcow2 {}: {io}", path.display()))
        }
        Qcow2HeaderError::Corrupt(msg) => BoxliteError::Storage(msg),
    })
}

/// Overwrite the backing file path in a qcow2 header.
///
/// Updates the backing file reference to point at `new_backing`. The file at
/// `new_backing` must exist (its path is canonicalized before writing).
///
/// This is a lightweight "rebase" that only patches the header — it does NOT
/// re-read data from the new backing file. Use this when the backing data is
/// identical but stored at a different path (e.g., after moving a rootfs-base
/// file to a new location).
///
/// # Errors
/// - `qcow2_path` is not a valid qcow2 file
/// - The qcow2 has no existing backing file reference (offset is 0)
/// - `new_backing` does not exist (cannot canonicalize)
pub fn set_backing_file_path(qcow2_path: &Path, new_backing: &Path) -> BoxliteResult<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let new_backing_str = new_backing
        .canonicalize()
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to canonicalize new backing path {}: {}",
                new_backing.display(),
                e
            ))
        })?
        .to_string_lossy()
        .to_string();
    let new_backing_bytes = new_backing_str.as_bytes();

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(qcow2_path)
        .map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to open qcow2 for rebase {}: {}",
                qcow2_path.display(),
                e
            ))
        })?;

    // Read header: magic (4) + version (4) + backing_file_offset (8) + backing_file_size (4)
    let mut header = [0u8; 20];
    file.read_exact(&mut header).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to read qcow2 header from {}: {}",
            qcow2_path.display(),
            e
        ))
    })?;

    // Verify magic
    let magic = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if magic != 0x514649fb {
        return Err(BoxliteError::Storage(format!(
            "Invalid qcow2 magic in {}: 0x{:08x}",
            qcow2_path.display(),
            magic
        )));
    }

    let backing_offset = u64::from_be_bytes(header[8..16].try_into().unwrap());
    let old_backing_size = u32::from_be_bytes(header[16..20].try_into().unwrap());

    if backing_offset == 0 {
        return Err(BoxliteError::Storage(format!(
            "Cannot rebase {}: no existing backing file reference",
            qcow2_path.display()
        )));
    }

    // Write new backing_file_size
    let new_size = new_backing_bytes.len() as u32;
    file.seek(SeekFrom::Start(16)).map_err(|e| {
        BoxliteError::Storage(format!("Failed to seek in {}: {}", qcow2_path.display(), e))
    })?;
    file.write_all(&new_size.to_be_bytes()).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to write backing size in {}: {}",
            qcow2_path.display(),
            e
        ))
    })?;

    // Write new backing file path at the stored offset
    file.seek(SeekFrom::Start(backing_offset)).map_err(|e| {
        BoxliteError::Storage(format!("Failed to seek in {}: {}", qcow2_path.display(), e))
    })?;
    file.write_all(new_backing_bytes).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to write backing path in {}: {}",
            qcow2_path.display(),
            e
        ))
    })?;

    // Zero out leftover bytes from the old (possibly longer) path
    if old_backing_size > new_size {
        let zeros = vec![0u8; (old_backing_size - new_size) as usize];
        file.write_all(&zeros).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to zero old backing bytes in {}: {}",
                qcow2_path.display(),
                e
            ))
        })?;
    }

    tracing::info!(
        qcow2 = %qcow2_path.display(),
        new_backing = %new_backing_str,
        "Rebased qcow2 backing file path"
    );

    Ok(())
}

/// Maximum depth for backing chain walks (prevents infinite loops from circular refs).
pub(super) const MAX_BACKING_CHAIN_DEPTH: usize = 8;

/// Read the next verified backing file in a qcow2 chain.
///
/// Returns `Ok(None)` when `current` is a raw (non-qcow2) file or a standalone
/// qcow2 with no backing file. Returns `Err` if `current` cannot be read, has an
/// invalid qcow2 header, or its referenced backing file is missing/uninspectable.
pub(super) fn read_next_backing_path(current: &Path) -> BoxliteResult<Option<PathBuf>> {
    if !has_qcow2_magic(current)? {
        tracing::debug!(
            path = %current.display(),
            "Reached non-qcow2 backing file; ending backing chain"
        );
        return Ok(None);
    }

    let Some(backing) = read_backing_file_path(current)? else {
        return Ok(None);
    };

    let backing_path = PathBuf::from(backing);
    if !backing_path.try_exists().map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to inspect backing path {}: {}",
            backing_path.display(),
            e
        ))
    })? {
        return Err(BoxliteError::Storage(format!(
            "Missing backing file {} referenced by {}",
            backing_path.display(),
            current.display()
        )));
    }
    Ok(Some(backing_path))
}

/// Walk a qcow2 backing chain, returning all backing file paths.
///
/// Follows backing references from `path` until reaching a raw (non-qcow2) file,
/// a standalone qcow2 with no backing file, or `MAX_BACKING_CHAIN_DEPTH`.
/// Returns `Ok(vec![])` for raw files and standalone qcow2 images.
/// Returns `Err` if any visited file in the chain cannot be opened/read, has an
/// invalid qcow2 header, or references a missing backing file.
/// Does NOT include `path` itself.
pub fn read_backing_chain(path: &Path) -> BoxliteResult<Vec<PathBuf>> {
    let mut chain = Vec::new();
    let mut current = path.to_path_buf();

    for _ in 0..MAX_BACKING_CHAIN_DEPTH {
        match read_next_backing_path(&current)? {
            Some(backing_path) => {
                chain.push(backing_path.clone());
                current = backing_path;
            }
            None => break,
        }
    }

    Ok(chain)
}

/// Return true when an already-open descriptor starts with the QCOW2 magic
/// (`QFI\xfb`), without reopening `path`.
pub(crate) fn has_qcow2_magic_from_file(
    mut file: &std::fs::File,
    path: &Path,
) -> BoxliteResult<bool> {
    use std::io::Seek;

    file.rewind().map_err(|e| {
        BoxliteError::Storage(format!("Failed to rewind {}: {}", path.display(), e))
    })?;
    let mut magic_buf = [0u8; 4];
    match file.read_exact(&mut magic_buf) {
        Ok(()) => Ok(u32::from_be_bytes(magic_buf) == QCOW2_MAGIC),
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(BoxliteError::Storage(format!(
            "Failed to read magic from {}: {}",
            path.display(),
            e
        ))),
    }
}

/// Return true when `path` starts with the QCOW2 magic (`QFI\xfb`).
///
/// Raw backing files are valid terminal nodes in a qcow2 backing chain, so a
/// non-qcow2 magic is not an error here.
pub(crate) fn has_qcow2_magic(path: &Path) -> BoxliteResult<bool> {
    let file = std::fs::File::open(path)
        .map_err(|e| BoxliteError::Storage(format!("Failed to open {}: {}", path.display(), e)))?;
    has_qcow2_magic_from_file(&file, path)
}

/// Test a chain against a canonical candidate without treating failed reads as a negative.
pub(super) fn chain_references(root: &Path, candidate: &Path) -> BoxliteResult<bool> {
    let mut current = root.to_owned();
    let mut seen = std::collections::HashSet::new();
    loop {
        let canonical = current.canonicalize()?;
        if canonical == candidate {
            return Ok(true);
        }
        if !seen.insert(canonical) || !current.metadata()?.is_file() {
            return Err(BoxliteError::Storage(format!(
                "Cannot verify QCOW2 backing chain at {}",
                current.display()
            )));
        }
        // Managed roots are QCOW2; their backing chains can terminate in raw images.
        if current != root
            && !current.extension().is_some_and(|ext| ext == "qcow2")
            && !has_qcow2_magic(&current)?
        {
            return Ok(false);
        }
        let Some(backing) = read_backing_file_path(&current)? else {
            return Ok(false);
        };
        current.set_file_name(backing);
    }
}

/// Check if `target` appears in the backing chain of `chain_root`.
///
/// Walks the full qcow2 backing chain from `chain_root` and returns `true`
/// if `target` (canonicalized) matches any file in the chain.
///
/// Used by snapshot removal to ensure no other disk depends on the snapshot
/// being deleted — including other snapshot disks, clone bases, and the
/// box's current container disk.
pub fn is_backing_dependency(target: &Path, chain_root: &Path) -> BoxliteResult<bool> {
    let target_canonical = match target.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(BoxliteError::Storage(format!(
                "Failed to canonicalize target {}: {}",
                target.display(),
                e
            )));
        }
    };

    for backing in read_backing_chain(chain_root)? {
        let canonical = backing.canonicalize().map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to canonicalize backing file {}: {}",
                backing.display(),
                e
            ))
        })?;
        if canonical == target_canonical {
            return Ok(true);
        }
    }
    Ok(false)
}

/// QCOW2 magic number: "QFI\xfb".
const QCOW2_MAGIC: u32 = 0x514649fb;

/// QCOW2 L1/L2 entry flag indicating refcount == 1 for the referenced table/cluster.
const QCOW2_OFLAG_COPIED: u64 = 1 << 63;

/// QCOW2 v3 incompatible feature bit for an external data file.
const QCOW2_INCOMPAT_DATA_FILE: u64 = 1 << 2;
/// QCOW2 v3 incompatible feature bit for extended L2 entries (subcluster bitmaps).
const QCOW2_INCOMPAT_EXTL2: u64 = 1 << 4;

/// Maximum backing layers allowed below the top layer during `flatten`
/// and full checkpoint export validation.
pub(crate) const MAX_FLATTEN_BACKING_DEPTH: usize = 64;

/// A layer in a QCOW2 backing chain, used during flatten.
enum FlattenLayer {
    /// A QCOW2 layer with L1/L2 indirection.
    Qcow2 {
        file: std::fs::File,
        cluster_bits: u32,
        virtual_size: u64,
        l1_table: Vec<u64>,
    },
    /// A raw (non-QCOW2) base image.
    Raw { file: std::fs::File, size: u64 },
}

impl FlattenLayer {
    fn file(&self) -> &std::fs::File {
        match self {
            FlattenLayer::Qcow2 { file, .. } | FlattenLayer::Raw { file, .. } => file,
        }
    }

    /// Open a file and determine if it's QCOW2 or raw.
    ///
    /// For QCOW2: parses header and reads L1 table.
    /// For raw: just records file size.
    fn open(path: &Path) -> BoxliteResult<(Self, Option<String>)> {
        let mut options = std::fs::File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let file = options.open(path).map_err(|e| {
            BoxliteError::Storage(format!("Failed to open {}: {}", path.display(), e))
        })?;
        let meta = file.metadata().map_err(|e| {
            BoxliteError::Storage(format!("Failed to stat {}: {}", path.display(), e))
        })?;
        if !meta.is_file() {
            return Err(BoxliteError::Storage(format!(
                "flatten: layer is not a regular file: {}",
                path.display()
            )));
        }
        Self::from_file(path, file)
    }

    fn from_file(path: &Path, mut file: std::fs::File) -> BoxliteResult<(Self, Option<String>)> {
        use std::io::{Read, Seek, SeekFrom};
        file.rewind()?;

        let mut magic_buf = [0u8; 4];
        file.read_exact(&mut magic_buf).map_err(|e| {
            BoxliteError::Storage(format!("Failed to read {}: {}", path.display(), e))
        })?;

        let magic = u32::from_be_bytes(magic_buf);
        if magic != QCOW2_MAGIC {
            // Raw file — no backing chain.
            let size = file
                .metadata()
                .map_err(|e| {
                    BoxliteError::Storage(format!("Failed to stat {}: {}", path.display(), e))
                })?
                .len();
            return Ok((FlattenLayer::Raw { file, size }, None));
        }

        // Parse QCOW2 header.
        let mut hdr = [0u8; 104];
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut hdr).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to read QCOW2 header from {}: {}",
                path.display(),
                e
            ))
        })?;

        let version = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
        if version >= 3 {
            let incompatible_features = u64::from_be_bytes(hdr[72..80].try_into().unwrap());
            if (incompatible_features & QCOW2_INCOMPAT_EXTL2) != 0 {
                return Err(BoxliteError::Storage(format!(
                    "flatten: extended_l2 QCOW2 layers are not supported: {}",
                    path.display()
                )));
            }
        }

        let backing_offset = u64::from_be_bytes(hdr[8..16].try_into().unwrap());
        let backing_size = u32::from_be_bytes(hdr[16..20].try_into().unwrap());
        let cluster_bits = u32::from_be_bytes(hdr[20..24].try_into().unwrap());
        let virtual_size = u64::from_be_bytes(hdr[24..32].try_into().unwrap());
        let l1_size = u32::from_be_bytes(hdr[36..40].try_into().unwrap());
        let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());

        // Read backing file path (if any).
        let backing = if backing_offset != 0 && backing_size != 0 {
            file.seek(SeekFrom::Start(backing_offset)).map_err(|e| {
                BoxliteError::Storage(format!("Failed to seek in {}: {}", path.display(), e))
            })?;
            let mut buf = vec![0u8; backing_size as usize];
            file.read_exact(&mut buf).map_err(|e| {
                BoxliteError::Storage(format!(
                    "Failed to read backing path from {}: {}",
                    path.display(),
                    e
                ))
            })?;
            Some(String::from_utf8(buf).map_err(|e| {
                BoxliteError::Storage(format!("Invalid backing path in {}: {}", path.display(), e))
            })?)
        } else {
            None
        };

        // Read L1 table.
        file.seek(SeekFrom::Start(l1_offset)).map_err(|e| {
            BoxliteError::Storage(format!("Failed to seek to L1 in {}: {}", path.display(), e))
        })?;
        let mut l1_buf = vec![0u8; (l1_size as usize) * 8];
        file.read_exact(&mut l1_buf).map_err(|e| {
            BoxliteError::Storage(format!(
                "Failed to read L1 table from {}: {}",
                path.display(),
                e
            ))
        })?;
        let l1_table: Vec<u64> = l1_buf
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_be_bytes(*c))
            .collect();

        Ok((
            FlattenLayer::Qcow2 {
                file,
                cluster_bits,
                virtual_size,
                l1_table,
            },
            backing,
        ))
    }

    /// Read a single virtual cluster from this layer.
    ///
    /// Returns `Some(data)` if the cluster is allocated in this layer,
    /// `None` if unallocated (should fall through to backing layer).
    fn read_cluster(
        &mut self,
        virtual_cluster: u64,
        cluster_size: u64,
    ) -> BoxliteResult<Option<Vec<u8>>> {
        use std::io::{Read, Seek, SeekFrom};

        match self {
            FlattenLayer::Raw { file, size } => {
                let offset = virtual_cluster * cluster_size;
                if offset >= *size {
                    return Ok(None);
                }
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| BoxliteError::Storage(format!("flatten: raw seek: {}", e)))?;
                let mut buf = vec![0u8; cluster_size as usize];
                let remaining = (*size - offset).min(cluster_size) as usize;
                file.read_exact(&mut buf[..remaining])
                    .map_err(|e| BoxliteError::Storage(format!("flatten: raw read: {}", e)))?;
                Ok(Some(buf))
            }
            FlattenLayer::Qcow2 {
                file,
                cluster_bits,
                l1_table,
                ..
            } => {
                let cs = 1u64 << *cluster_bits;
                let l2_entries = cs / 8;
                let l1_idx = (virtual_cluster / l2_entries) as usize;
                let l2_idx = virtual_cluster % l2_entries;

                if l1_idx >= l1_table.len() {
                    return Ok(None);
                }

                // L1 entry: bits 9-55 hold the L2 table offset.
                let l2_table_offset = l1_table[l1_idx] & 0x00FF_FFFF_FFFF_FE00;
                if l2_table_offset == 0 {
                    return Ok(None);
                }

                // Read the single L2 entry we need.
                let l2_entry_offset = l2_table_offset + l2_idx * 8;
                file.seek(SeekFrom::Start(l2_entry_offset))
                    .map_err(|e| BoxliteError::Storage(format!("flatten: L2 seek: {}", e)))?;
                let mut entry_buf = [0u8; 8];
                file.read_exact(&mut entry_buf)
                    .map_err(|e| BoxliteError::Storage(format!("flatten: L2 read: {}", e)))?;
                let l2_entry = u64::from_be_bytes(entry_buf);

                // Bit 62: compressed cluster (not supported).
                if l2_entry & (1 << 62) != 0 {
                    return Err(BoxliteError::Storage(
                        "flatten: compressed QCOW2 clusters are not supported".into(),
                    ));
                }

                // Bit 0: zero-cluster flag (reads as all zeros; never fall through to backing).
                if l2_entry & 1 != 0 {
                    return Ok(Some(vec![0u8; cs as usize]));
                }

                let data_offset = l2_entry & 0x00FF_FFFF_FFFF_FE00;
                if data_offset == 0 {
                    return Ok(None); // Unallocated — fall through to backing.
                }

                file.seek(SeekFrom::Start(data_offset))
                    .map_err(|e| BoxliteError::Storage(format!("flatten: data seek: {}", e)))?;
                let mut buf = vec![0u8; cs as usize];
                let mut total = 0usize;
                while total < buf.len() {
                    match file.read(&mut buf[total..]) {
                        Ok(0) => break,
                        Ok(n) => total += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            return Err(BoxliteError::Storage(format!(
                                "flatten: data read: {}",
                                e
                            )));
                        }
                    }
                }
                if total == 0 {
                    return Err(BoxliteError::Storage(format!(
                        "flatten: data read: unexpected EOF at offset {}",
                        data_offset
                    )));
                }
                Ok(Some(buf))
            }
        }
    }
}

/// Backing file format for qcow2 COW overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackingFormat {
    /// Raw disk image (ext4, etc.)
    Raw,
    /// Qcow2 disk image.
    #[allow(dead_code)]
    Qcow2,
}

impl BackingFormat {
    /// Get format string for qcow2 backing format extension.
    pub fn as_str(&self) -> &'static str {
        match self {
            BackingFormat::Raw => "raw",
            BackingFormat::Qcow2 => "qcow2",
        }
    }
}

/// Test helper: Build a minimal qcow2 file with optional backing file.
#[cfg(test)]
pub(crate) fn write_test_qcow2(path: &Path, backing_path: Option<&str>) {
    use std::io::Write;
    let mut buf = vec![0u8; 1024];
    buf[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
    buf[4..8].copy_from_slice(&3u32.to_be_bytes());
    if let Some(backing) = backing_path {
        let backing_bytes = backing.as_bytes();
        let backing_offset: u64 = 512;
        let backing_size = backing_bytes.len() as u32;
        buf[8..16].copy_from_slice(&backing_offset.to_be_bytes());
        buf[16..20].copy_from_slice(&backing_size.to_be_bytes());
        buf[backing_offset as usize..backing_offset as usize + backing_bytes.len()]
            .copy_from_slice(backing_bytes);
    }
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(&buf).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    /// Build a minimal qcow2 file with optional backing file.
    pub(crate) fn write_qcow2_with_backing(path: &Path, backing_path: Option<&str>) {
        let mut buf = vec![0u8; 1024];

        // Magic: QFI\xfb
        buf[0..4].copy_from_slice(&0x514649fbu32.to_be_bytes());
        // Version: 3
        buf[4..8].copy_from_slice(&3u32.to_be_bytes());

        if let Some(backing) = backing_path {
            let backing_bytes = backing.as_bytes();
            let backing_offset: u64 = 512;
            let backing_size = backing_bytes.len() as u32;

            buf[8..16].copy_from_slice(&backing_offset.to_be_bytes());
            buf[16..20].copy_from_slice(&backing_size.to_be_bytes());
            buf[backing_offset as usize..backing_offset as usize + backing_bytes.len()]
                .copy_from_slice(backing_bytes);
        }
        // else: offset=0, size=0 (no backing file)

        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&buf).unwrap();
    }

    #[test]
    fn test_read_backing_file_path_with_backing() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");

        write_qcow2_with_backing(&qcow2_path, Some("/data/rootfs/base.ext4"));

        let result = read_backing_file_path(&qcow2_path).unwrap();
        assert_eq!(result, Some("/data/rootfs/base.ext4".to_string()));
    }

    #[test]
    fn test_read_backing_file_path_no_backing() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");

        write_qcow2_with_backing(&qcow2_path, None);

        let result = read_backing_file_path(&qcow2_path).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_read_backing_file_path_invalid_magic() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("bad.qcow2");

        // Write a file with wrong magic bytes
        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(&0xDEADBEEFu32.to_be_bytes());
        std::fs::write(&qcow2_path, &buf).unwrap();

        let result = read_backing_file_path(&qcow2_path);
        assert!(result.is_err());
        let err_msg = format!("{}", result.unwrap_err());
        assert!(err_msg.contains("Invalid qcow2 magic"));
    }

    #[test]
    fn test_read_backing_file_path_file_too_short() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("short.qcow2");

        // Write only 10 bytes (less than required 20)
        std::fs::write(&qcow2_path, [0u8; 10]).unwrap();

        let result = read_backing_file_path(&qcow2_path);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_backing_file_path_nonexistent_file() {
        let result = read_backing_file_path(Path::new("/nonexistent/file.qcow2"));
        assert!(result.is_err());
    }

    #[test]
    fn test_read_backing_file_path_checked_classifies_corrupt_vs_io() {
        let dir = TempDir::new().unwrap();

        // Bad magic => the bytes are not a valid qcow2 header => structural corruption.
        let corrupt = dir.path().join("corrupt.qcow2");
        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(&0xDEADBEEFu32.to_be_bytes());
        std::fs::write(&corrupt, &buf).unwrap();
        assert!(matches!(
            read_backing_file_path_checked(&corrupt),
            Err(Qcow2HeaderError::Corrupt(_))
        ));

        // A directory opens fine but read() fails with EISDIR (not EOF) => I/O fault,
        // which must NOT be mistaken for corruption.
        let as_dir = dir.path().join("dir.qcow2");
        std::fs::create_dir(&as_dir).unwrap();
        assert!(matches!(
            read_backing_file_path_checked(&as_dir),
            Err(Qcow2HeaderError::Io(_))
        ));
    }

    #[test]
    fn test_has_qcow2_magic_treats_raw_disk_as_chain_terminal() {
        let dir = TempDir::new().unwrap();
        let raw_path = dir.path().join("base.ext4");
        std::fs::write(&raw_path, vec![0u8; 4096]).unwrap();

        assert!(!has_qcow2_magic(&raw_path).unwrap());
    }

    #[cfg(unix)]
    struct RestorePermissions {
        path: PathBuf,
        mode: u32,
    }

    #[cfg(unix)]
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
        }
    }

    #[test]
    fn test_read_backing_chain_stops_at_raw_backing_file() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("child.qcow2");
        let raw_path = dir.path().join("base.ext4");
        std::fs::write(&raw_path, vec![0u8; 4096]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&raw_path.to_string_lossy()));

        let chain = read_backing_chain(&qcow2_path).unwrap();

        assert_eq!(chain, vec![raw_path]);
    }

    #[test]
    fn test_read_backing_chain_standalone_and_raw_return_empty() {
        let dir = TempDir::new().unwrap();
        let raw_path = dir.path().join("base.ext4");
        std::fs::write(&raw_path, vec![0u8; 4096]).unwrap();
        assert_eq!(
            read_backing_chain(&raw_path).unwrap(),
            Vec::<PathBuf>::new()
        );

        let standalone = dir.path().join("standalone.qcow2");
        write_qcow2_with_backing(&standalone, None);
        assert_eq!(
            read_backing_chain(&standalone).unwrap(),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn test_read_backing_chain_multi_level_chain() {
        let dir = TempDir::new().unwrap();
        let base_path = dir.path().join("base.ext4");
        let mid_path = dir.path().join("mid.qcow2");
        let leaf_path = dir.path().join("leaf.qcow2");
        std::fs::write(&base_path, vec![0u8; 4096]).unwrap();
        write_qcow2_with_backing(&mid_path, Some(&base_path.to_string_lossy()));
        write_qcow2_with_backing(&leaf_path, Some(&mid_path.to_string_lossy()));

        let chain = read_backing_chain(&leaf_path).unwrap();

        assert_eq!(chain, vec![mid_path, base_path]);
    }

    #[cfg(unix)]
    #[test]
    fn test_read_backing_chain_errors_on_unreadable_qcow2() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("child.qcow2");
        let raw_path = dir.path().join("base.ext4");
        std::fs::write(&raw_path, vec![0u8; 4096]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&raw_path.to_string_lossy()));

        std::fs::set_permissions(&qcow2_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _guard = RestorePermissions {
            path: qcow2_path.clone(),
            mode: 0o644,
        };

        let err = read_backing_chain(&qcow2_path)
            .expect_err("unreadable qcow2 must return Err instead of silently returning empty Vec");
        assert!(
            err.to_string().contains("Failed to open"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_read_backing_chain_errors_on_unreadable_intermediate_backing() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = TempDir::new().unwrap();
        let base_path = dir.path().join("base.ext4");
        let mid_path = dir.path().join("mid.qcow2");
        let leaf_path = dir.path().join("leaf.qcow2");
        std::fs::write(&base_path, vec![0u8; 4096]).unwrap();
        write_qcow2_with_backing(&mid_path, Some(&base_path.to_string_lossy()));
        write_qcow2_with_backing(&leaf_path, Some(&mid_path.to_string_lossy()));

        std::fs::set_permissions(&mid_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _guard = RestorePermissions {
            path: mid_path.clone(),
            mode: 0o644,
        };

        let err = read_backing_chain(&leaf_path)
            .expect_err("unreadable intermediate backing must return Err instead of partial chain");
        assert!(
            err.to_string().contains("Failed to open"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_read_backing_chain_errors_on_missing_backing_file() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.ext4");
        let qcow2_path = dir.path().join("child.qcow2");
        write_qcow2_with_backing(&qcow2_path, Some(&missing.to_string_lossy()));

        let err = read_backing_chain(&qcow2_path)
            .expect_err("missing backing file must return Err instead of silently truncating");
        assert!(
            err.to_string().contains("Missing backing file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_read_backing_chain_errors_on_truncated_qcow2_header() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("truncated.qcow2");
        std::fs::write(&qcow2_path, b"QFI\xfb").unwrap();

        assert!(
            read_backing_chain(&qcow2_path).is_err(),
            "truncated qcow2 header must return Err"
        );
    }

    #[test]
    fn test_read_backing_chain_caps_at_max_depth() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("layer-0.qcow2");
        write_qcow2_with_backing(&base, None);

        let mut prev = base.clone();
        for depth in 1..=MAX_BACKING_CHAIN_DEPTH {
            let next = dir.path().join(format!("layer-{depth}.qcow2"));
            write_qcow2_with_backing(&next, Some(&prev.to_string_lossy()));
            prev = next;
        }

        // Exactly MAX_BACKING_CHAIN_DEPTH backing links returns all links.
        let at_limit = read_backing_chain(&prev).unwrap();
        assert_eq!(at_limit.len(), MAX_BACKING_CHAIN_DEPTH);
        assert_eq!(at_limit.last(), Some(&base));

        // Deeper chains are bounded/truncated at MAX_BACKING_CHAIN_DEPTH.
        let deeper = dir.path().join("layer-deeper.qcow2");
        write_qcow2_with_backing(&deeper, Some(&prev.to_string_lossy()));
        let capped = read_backing_chain(&deeper).unwrap();
        assert_eq!(capped.len(), MAX_BACKING_CHAIN_DEPTH);
        assert_eq!(capped.first(), Some(&prev));
        assert!(!capped.contains(&base));
    }

    #[test]
    fn test_backing_format_as_str() {
        assert_eq!(BackingFormat::Raw.as_str(), "raw");
        assert_eq!(BackingFormat::Qcow2.as_str(), "qcow2");
    }

    // ── set_backing_file_path tests ────────────────────────────────────

    #[test]
    fn test_set_backing_file_path_roundtrip() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");

        // Create a backing file and a qcow2 referencing it
        let old_backing = dir.path().join("old_backing.raw");
        std::fs::write(&old_backing, vec![0u8; 1024]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&old_backing.to_string_lossy()));

        // Verify initial backing path
        let initial = read_backing_file_path(&qcow2_path).unwrap();
        assert!(initial.is_some());

        // Create new backing file and rebase
        let new_backing = dir.path().join("new_backing.raw");
        std::fs::write(&new_backing, vec![0u8; 1024]).unwrap();
        set_backing_file_path(&qcow2_path, &new_backing).unwrap();

        // Read back — should be the canonicalized new path
        let result = read_backing_file_path(&qcow2_path).unwrap().unwrap();
        assert_eq!(
            result,
            new_backing.canonicalize().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn test_set_backing_file_path_shorter_path() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");

        // Create initial backing with a long path
        let subdir = dir.path().join("very").join("deeply").join("nested");
        std::fs::create_dir_all(&subdir).unwrap();
        let long_backing = subdir.join("original_backing_file.raw");
        std::fs::write(&long_backing, vec![0u8; 512]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&long_backing.to_string_lossy()));

        // Rebase to a shorter path
        let short_backing = dir.path().join("b.raw");
        std::fs::write(&short_backing, vec![0u8; 512]).unwrap();
        set_backing_file_path(&qcow2_path, &short_backing).unwrap();

        let result = read_backing_file_path(&qcow2_path).unwrap().unwrap();
        assert_eq!(
            result,
            short_backing.canonicalize().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn test_set_backing_file_path_longer_path() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");

        // Create initial backing with a short path
        let short_backing = dir.path().join("a.raw");
        std::fs::write(&short_backing, vec![0u8; 512]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&short_backing.to_string_lossy()));

        // Rebase to a longer path
        let subdir = dir.path().join("some").join("longer").join("directory");
        std::fs::create_dir_all(&subdir).unwrap();
        let long_backing = subdir.join("new_long_backing_file.raw");
        std::fs::write(&long_backing, vec![0u8; 512]).unwrap();
        set_backing_file_path(&qcow2_path, &long_backing).unwrap();

        let result = read_backing_file_path(&qcow2_path).unwrap().unwrap();
        assert_eq!(
            result,
            long_backing.canonicalize().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn test_set_backing_file_path_no_existing_backing() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("no_backing.qcow2");

        // Create qcow2 without backing file
        write_qcow2_with_backing(&qcow2_path, None);

        let new_backing = dir.path().join("new.raw");
        std::fs::write(&new_backing, vec![0u8; 512]).unwrap();

        let result = set_backing_file_path(&qcow2_path, &new_backing);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("no existing backing file reference"));
    }

    #[test]
    fn test_set_backing_file_path_nonexistent_new_backing() {
        let dir = TempDir::new().unwrap();
        let qcow2_path = dir.path().join("test.qcow2");
        let old_backing = dir.path().join("old.raw");
        std::fs::write(&old_backing, vec![0u8; 512]).unwrap();
        write_qcow2_with_backing(&qcow2_path, Some(&old_backing.to_string_lossy()));

        let result = set_backing_file_path(&qcow2_path, Path::new("/nonexistent/path.raw"));
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("canonicalize"));
    }

    #[test]
    fn test_set_backing_file_path_invalid_qcow2() {
        let dir = TempDir::new().unwrap();
        let bad_file = dir.path().join("not_qcow2.bin");
        std::fs::write(&bad_file, vec![0u8; 64]).unwrap();

        let new_backing = dir.path().join("new.raw");
        std::fs::write(&new_backing, vec![0u8; 512]).unwrap();

        let result = set_backing_file_path(&bad_file, &new_backing);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Invalid qcow2 magic"));
    }

    // ── Flatten tests ──────────────────────────────────────────────────

    /// Create a small raw disk file with a known pattern.
    fn write_raw_disk(path: &Path, size: u64) {
        let mut data = vec![0u8; size as usize];
        // Write a recognizable pattern in the first few bytes of each 64KB cluster.
        let cluster_size = 1u64 << CLUSTER_BITS;
        let mut cluster_idx = 0u64;
        while cluster_idx * cluster_size < size {
            let offset = (cluster_idx * cluster_size) as usize;
            if offset + 8 <= data.len() {
                // Pattern: (cluster_idx + 1) so cluster 0 is non-zero.
                let marker = cluster_idx + 1;
                data[offset..offset + 8].copy_from_slice(&marker.to_be_bytes());
            }
            cluster_idx += 1;
        }
        std::fs::write(path, &data).unwrap();
    }

    /// Verify that a flattened QCOW2 file is standalone (no backing) and
    /// can be read through FlattenLayer to get expected data.
    fn verify_flatten_output(path: &Path, expected_virtual_size: u64) {
        // Should have no backing file.
        let backing = read_backing_file_path(path).unwrap();
        assert_eq!(backing, None, "flattened file should have no backing");

        // Should parse as QCOW2.
        let (layer, backing) = FlattenLayer::open(path).unwrap();
        assert!(backing.is_none());
        match &layer {
            FlattenLayer::Qcow2 { virtual_size, .. } => {
                assert_eq!(*virtual_size, expected_virtual_size);
            }
            FlattenLayer::Raw { .. } => panic!("expected QCOW2, got raw"),
        }
    }

    #[test]
    fn test_flatten_standalone_qcow2() {
        // Flatten a standalone QCOW2 (no backing) → should produce a valid standalone copy.
        let dir = TempDir::new().unwrap();
        // Create a standalone QCOW2 via create_disk.
        let src = dir.path().join("src.qcow2");
        let _disk = Qcow2Helper::create_disk(&src, true).unwrap();

        let dst = dir.path().join("dst.qcow2");
        Qcow2Helper::flatten(&src, &dst).unwrap();

        verify_flatten_output(&dst, DEFAULT_DISK_SIZE_GB * 1024 * 1024 * 1024);
    }

    #[test]
    fn test_flatten_two_layer_chain() {
        // Raw base → QCOW2 child → flatten.
        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let raw_size = cluster_size * 4;

        // Create raw base with known data.
        let base = dir.path().join("base.raw");
        write_raw_disk(&base, raw_size);

        // Create COW child pointing to the raw base.
        let child = dir.path().join("child.qcow2");
        let _child_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &child, raw_size)
                .unwrap();

        // Flatten.
        let dst = dir.path().join("flat.qcow2");
        Qcow2Helper::flatten(&child, &dst).unwrap();

        verify_flatten_output(&dst, raw_size);

        // Read cluster 0 from the flattened file — should have our pattern.
        let mut chain = Qcow2Helper::open_flatten_chain(&dst).unwrap();
        let data = chain[0].read_cluster(0, cluster_size).unwrap();
        assert!(data.is_some(), "cluster 0 should have data");
        let d = data.unwrap();
        let val = u64::from_be_bytes(d[0..8].try_into().unwrap());
        assert_eq!(val, 1, "cluster 0 marker should be 1 (cluster_idx + 1)");

        // Read cluster 2.
        let data = chain[0].read_cluster(2, cluster_size).unwrap();
        assert!(data.is_some(), "cluster 2 should have data");
        let d = data.unwrap();
        let val = u64::from_be_bytes(d[0..8].try_into().unwrap());
        assert_eq!(val, 3, "cluster 2 marker should be 3 (cluster_idx + 1)");
    }

    #[test]
    fn test_flatten_three_layer_chain() {
        // Raw base → QCOW2 mid → QCOW2 top → flatten.
        // The mid layer adds no new data; top layer adds no new data.
        // All data comes from the raw base.
        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let raw_size = cluster_size * 2;

        let base = dir.path().join("base.raw");
        write_raw_disk(&base, raw_size);

        let mid = dir.path().join("mid.qcow2");
        let _mid_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &mid, raw_size).unwrap();

        let top = dir.path().join("top.qcow2");
        let _top_disk =
            Qcow2Helper::create_cow_child_disk(&mid, BackingFormat::Qcow2, &top, raw_size).unwrap();

        let dst = dir.path().join("flat.qcow2");
        Qcow2Helper::flatten(&top, &dst).unwrap();

        verify_flatten_output(&dst, raw_size);

        // Verify data from base propagated through.
        let mut chain = Qcow2Helper::open_flatten_chain(&dst).unwrap();
        let data = chain[0].read_cluster(1, cluster_size).unwrap();
        assert!(data.is_some());
        let val = u64::from_be_bytes(data.unwrap()[0..8].try_into().unwrap());
        assert_eq!(val, 2, "cluster 1 marker should be 2 (cluster_idx + 1)");
    }

    #[test]
    fn test_flatten_rejects_extended_l2_backing() {
        use std::io::{Seek, SeekFrom};

        let dir = TempDir::new().unwrap();
        let virtual_size = 1u64 << CLUSTER_BITS;
        let raw = dir.path().join("base.raw");
        write_raw_disk(&raw, virtual_size);
        let backing = dir.path().join("backing.qcow2");
        let _backing_disk =
            Qcow2Helper::create_cow_child_disk(&raw, BackingFormat::Raw, &backing, virtual_size)
                .unwrap();
        let top = dir.path().join("top.qcow2");
        let _top_disk =
            Qcow2Helper::create_cow_child_disk(&backing, BackingFormat::Qcow2, &top, virtual_size)
                .unwrap();

        // Set the extended L2 bit in the v3 incompatible features field.
        let mut file = OpenOptions::new().write(true).open(&backing).unwrap();
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&(1u64 << 4).to_be_bytes()).unwrap();

        let dst = dir.path().join("flat.qcow2");
        let err = Qcow2Helper::flatten(&top, &dst)
            .expect_err("flatten must reject a backing layer with extended_l2");
        assert!(
            matches!(err, BoxliteError::Storage(ref msg) if msg.contains("extended_l2")),
            "{err}"
        );
        assert!(!dst.exists());
    }

    #[test]
    fn test_flatten_rejects_mixed_cluster_sizes() {
        let dir = TempDir::new().unwrap();
        let backing_bits = 17; // 128 KiB; the top layer uses 64 KiB.
        let virtual_size = 1u64 << backing_bits;
        let backing = dir.path().join("backing.qcow2");
        let (rc_table, rc_block, _) = Qcow2Header::calculate_meta_params(
            virtual_size,
            backing_bits,
            REFCOUNT_ORDER,
            BLOCK_SIZE,
        );
        let mut buf =
            vec![0u8; (((1 + rc_table.1 + rc_block.1) as usize) << backing_bits) + BLOCK_SIZE];
        Qcow2Header::format_qcow2(
            &mut buf,
            virtual_size,
            backing_bits,
            REFCOUNT_ORDER,
            BLOCK_SIZE,
        )
        .unwrap();
        std::fs::write(&backing, buf).unwrap();
        let top = dir.path().join("top.qcow2");
        let _top_disk =
            Qcow2Helper::create_cow_child_disk(&backing, BackingFormat::Qcow2, &top, virtual_size)
                .unwrap();

        let dst = dir.path().join("flat.qcow2");
        let err = Qcow2Helper::flatten(&top, &dst)
            .expect_err("flatten must reject QCOW2 layers with different cluster sizes");
        let BoxliteError::Storage(msg) = err else {
            panic!("expected storage error, got: {err}");
        };
        for detail in [
            "cluster size mismatch",
            "top.qcow2",
            "backing.qcow2",
            "16",
            "17",
        ] {
            assert!(msg.contains(detail), "missing {detail:?} in: {msg}");
        }
        assert!(!dst.exists());
    }

    #[test]
    fn test_flatten_compressed_cluster_errors() {
        // Create a QCOW2 with a manually crafted compressed L2 entry.
        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 2;

        // Create a raw base.
        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);

        // Create a QCOW2 child, then tamper with its L2 table to set bit 62.
        let child = dir.path().join("child.qcow2");
        let _child_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &child, virtual_size)
                .unwrap();

        // Read the child's L1 table to find L2 offset, then write a fake compressed entry.
        {
            use std::io::{Read, Seek, SeekFrom};

            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&child)
                .unwrap();

            // Read header to get L1 offset and L1 size.
            let mut hdr = [0u8; 48];
            f.read_exact(&mut hdr).unwrap();
            let l1_size = u32::from_be_bytes(hdr[36..40].try_into().unwrap());
            let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());

            if l1_size == 0 {
                // Can't test without L1 entries — skip gracefully.
                return;
            }

            // Read first L1 entry.
            f.seek(SeekFrom::Start(l1_offset)).unwrap();
            let mut l1_buf = [0u8; 8];
            f.read_exact(&mut l1_buf).unwrap();
            let l1_entry = u64::from_be_bytes(l1_buf);
            let l2_offset = l1_entry & 0x00FF_FFFF_FFFF_FE00;

            if l2_offset == 0 {
                // L1 doesn't point to an L2 table (child has no written data).
                // Write a fake L1 entry pointing to a new cluster with a compressed L2 entry.
                // Use the cluster right after the header metadata.
                let fake_l2_cluster = 10u64 * cluster_size; // far enough from header
                let fake_l1 = fake_l2_cluster;

                // Write L1 entry.
                f.seek(SeekFrom::Start(l1_offset)).unwrap();
                f.write_all(&fake_l1.to_be_bytes()).unwrap();

                // Write a compressed L2 entry at the fake L2 table.
                f.seek(SeekFrom::Start(fake_l2_cluster)).unwrap();
                let compressed_entry: u64 = 1u64 << 62; // bit 62 = compressed
                f.write_all(&compressed_entry.to_be_bytes()).unwrap();
            } else {
                // Overwrite first L2 entry with compressed flag.
                f.seek(SeekFrom::Start(l2_offset)).unwrap();
                let compressed_entry: u64 = 1u64 << 62;
                f.write_all(&compressed_entry.to_be_bytes()).unwrap();
            }
        }

        let dst = dir.path().join("flat.qcow2");
        let result = Qcow2Helper::flatten(&child, &dst);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("compressed"),
            "error should mention compressed clusters, got: {}",
            err
        );
    }

    #[test]
    fn test_flatten_respects_zero_cluster_l2_flag() {
        use std::io::{Read, Seek, SeekFrom};

        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 2;

        // Backing image has non-zero markers in cluster 0 and cluster 1.
        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);

        let child = dir.path().join("child.qcow2");
        let _child_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &child, virtual_size)
                .unwrap();

        // Populate L1[0] -> L2 table with L2[0] = QCOW_OFLAG_ZERO (bit 0 = 1, offset = 0)
        // and L2[1] = 0 (unallocated, falls through to backing).
        {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&child)
                .unwrap();
            let mut hdr = [0u8; 48];
            f.read_exact(&mut hdr).unwrap();
            let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());

            let l2_offset = 10u64 * cluster_size;
            f.seek(SeekFrom::Start(l1_offset)).unwrap();
            f.write_all(&(l2_offset | (1u64 << 63)).to_be_bytes())
                .unwrap();

            let mut l2_cluster = vec![0u8; cluster_size as usize];
            l2_cluster[0..8].copy_from_slice(&1u64.to_be_bytes()); // bit 0 = zero cluster
            f.seek(SeekFrom::Start(l2_offset)).unwrap();
            f.write_all(&l2_cluster).unwrap();
        }

        // Layer itself must return explicit zeros for cluster 0 rather than None.
        let mut child_chain = Qcow2Helper::open_flatten_chain(&child).unwrap();
        let c0 = child_chain[0].read_cluster(0, cluster_size).unwrap();
        assert_eq!(
            c0.as_deref(),
            Some(vec![0u8; cluster_size as usize].as_slice()),
            "zero-flagged L2 entry must return explicit zero cluster, not fall through to backing"
        );

        let flat = dir.path().join("flat.qcow2");
        Qcow2Helper::flatten(&child, &flat).unwrap();

        let mut flat_chain = Qcow2Helper::open_flatten_chain(&flat).unwrap();
        // Flattened standalone image must NOT contain backing's marker in cluster 0.
        assert!(
            flat_chain[0]
                .read_cluster(0, cluster_size)
                .unwrap()
                .is_none(),
            "zeroed cluster 0 must not resurrect backing data after flatten"
        );
        // Cluster 1 should still carry backing's marker (2).
        let c1 = flat_chain[0]
            .read_cluster(1, cluster_size)
            .unwrap()
            .unwrap();
        assert_eq!(u64::from_be_bytes(c1[0..8].try_into().unwrap()), 2);
    }

    #[test]
    fn test_flatten_sets_oflag_copied_and_passes_qemu_img_check() {
        use std::io::{Read, Seek, SeekFrom};

        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 2;

        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);

        let child = dir.path().join("child.qcow2");
        let _child_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &child, virtual_size)
                .unwrap();

        let flat = dir.path().join("flat.qcow2");
        Qcow2Helper::flatten(&child, &flat).unwrap();

        // Inspect L1[0] and L2[0] directly for QCOW2_OFLAG_COPIED (bit 63).
        let mut f = std::fs::File::open(&flat).unwrap();
        let mut hdr = [0u8; 48];
        f.read_exact(&mut hdr).unwrap();
        let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());

        f.seek(SeekFrom::Start(l1_offset)).unwrap();
        let mut l1_buf = [0u8; 8];
        f.read_exact(&mut l1_buf).unwrap();
        let l1_entry = u64::from_be_bytes(l1_buf);
        assert_ne!(
            l1_entry & (1u64 << 63),
            0,
            "L1 entry must set QCOW2_OFLAG_COPIED (bit 63), got 0x{:016x}",
            l1_entry
        );

        let l2_offset = l1_entry & 0x00FF_FFFF_FFFF_FE00;
        f.seek(SeekFrom::Start(l2_offset)).unwrap();
        let mut l2_buf = [0u8; 8];
        f.read_exact(&mut l2_buf).unwrap();
        let l2_entry = u64::from_be_bytes(l2_buf);
        assert_ne!(
            l2_entry & (1u64 << 63),
            0,
            "L2 entry must set QCOW2_OFLAG_COPIED (bit 63), got 0x{:016x}",
            l2_entry
        );

        if let Ok(output) = Command::new("qemu-img")
            .args(["check", "-f", "qcow2"])
            .arg(&flat)
            .output()
        {
            assert!(
                output.status.success(),
                "qemu-img check failed (status={:?}): stdout={}, stderr={}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn test_flatten_handles_short_eof_trailing_cluster() {
        use std::io::{Read, Seek, SeekFrom};

        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 2;

        // Build a standalone flattened QCOW2 first, then simulate imago 0.2.2's
        // partial trailing cluster write (12 KiB at end of file without extending
        // the file to the full 64 KiB cluster boundary).
        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);

        let child = dir.path().join("child.qcow2");
        let _child_disk =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &child, virtual_size)
                .unwrap();

        let standalone = dir.path().join("standalone.qcow2");
        Qcow2Helper::flatten(&child, &standalone).unwrap();

        let file_len = std::fs::metadata(&standalone).unwrap().len();
        assert_eq!(file_len % cluster_size, 0);
        let trailing_cluster_offset = file_len;
        let partial_len = 12 * 1024usize;
        {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&standalone)
                .unwrap();
            let mut hdr = [0u8; 48];
            f.read_exact(&mut hdr).unwrap();
            let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());
            f.seek(SeekFrom::Start(l1_offset)).unwrap();
            let mut l1_buf = [0u8; 8];
            f.read_exact(&mut l1_buf).unwrap();
            let l2_offset = u64::from_be_bytes(l1_buf) & 0x00FF_FFFF_FFFF_FE00;

            // Point cluster 1 at `trailing_cluster_offset` and write only 12 KiB.
            f.seek(SeekFrom::Start(l2_offset + 8)).unwrap();
            f.write_all(&(trailing_cluster_offset | QCOW2_OFLAG_COPIED).to_be_bytes())
                .unwrap();
            let mut payload = vec![0u8; partial_len];
            payload[0..8].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_be_bytes());
            f.seek(SeekFrom::Start(trailing_cluster_offset)).unwrap();
            f.write_all(&payload).unwrap();
        }

        let reflattened = dir.path().join("reflattened.qcow2");
        Qcow2Helper::flatten(&standalone, &reflattened)
            .expect("flatten must zero-pad a short trailing cluster at EOF");

        let mut chain = Qcow2Helper::open_flatten_chain(&reflattened).unwrap();
        let c1 = chain[0]
            .read_cluster(1, cluster_size)
            .unwrap()
            .expect("cluster 1 must exist");
        assert_eq!(
            u64::from_be_bytes(c1[0..8].try_into().unwrap()),
            0xDEAD_BEEF_CAFE_BABEu64
        );
        assert!(
            c1[partial_len..].iter().all(|&b| b == 0),
            "unwritten tail past EOF must be zero-filled"
        );

        // Cluster pointing entirely past EOF (0 bytes readable) must still error.
        let mut chain_mut = Qcow2Helper::open_flatten_chain(&standalone).unwrap();
        let past_eof_cluster = (file_len + cluster_size * 4) | QCOW2_OFLAG_COPIED;
        {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&standalone)
                .unwrap();
            let mut hdr = [0u8; 48];
            f.read_exact(&mut hdr).unwrap();
            let l1_offset = u64::from_be_bytes(hdr[40..48].try_into().unwrap());
            f.seek(SeekFrom::Start(l1_offset)).unwrap();
            let mut l1_buf = [0u8; 8];
            f.read_exact(&mut l1_buf).unwrap();
            let l2_offset = u64::from_be_bytes(l1_buf) & 0x00FF_FFFF_FFFF_FE00;
            f.seek(SeekFrom::Start(l2_offset + 8)).unwrap();
            f.write_all(&past_eof_cluster.to_be_bytes()).unwrap();
        }
        let err = chain_mut[0]
            .read_cluster(1, cluster_size)
            .expect_err("cluster starting past EOF must still fail");
        assert!(err.to_string().contains("unexpected EOF"), "{err}");
    }

    #[test]
    fn test_create_cow_child_disk_unsynced() {
        use std::io::Read;

        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 4;

        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);
        let canonical_base = base.canonicalize().unwrap();

        let child = dir.path().join("child-unsynced.qcow2");
        let disk = Qcow2Helper::create_cow_child_disk_unsynced(
            &canonical_base,
            BackingFormat::Raw,
            &child,
            virtual_size,
        )
        .unwrap();

        assert!(child.exists(), "unsynced child disk file should exist");
        assert_eq!(disk.path(), child.as_path());
        assert_eq!(disk.format(), DiskFormat::Qcow2);
        assert!(has_qcow2_magic(&child).unwrap());

        let header = Qcow2Helper::read_qcow2_header(&child).unwrap();
        assert_eq!(header.version, 3);
        assert_eq!(header.size, virtual_size);
        assert_eq!(header.cluster_bits, CLUSTER_BITS as u32);

        let backing = read_backing_file_path(&child).unwrap();
        assert_eq!(
            backing,
            Some(base.canonicalize().unwrap().to_string_lossy().to_string())
        );

        let mut hdr_bytes = [0u8; 120];
        std::fs::File::open(&child)
            .unwrap()
            .read_exact(&mut hdr_bytes)
            .unwrap();
        let ext_type = u32::from_be_bytes(hdr_bytes[104..108].try_into().unwrap());
        let ext_len = u32::from_be_bytes(hdr_bytes[108..112].try_into().unwrap());
        assert_eq!(ext_type, 0xE2792ACA);
        assert_eq!(ext_len, 3);
        assert_eq!(&hdr_bytes[112..115], b"raw");

        drop(disk);
        assert!(
            !child.exists(),
            "non-persistent child disk should be removed on drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn flatten_rejects_symlink_cycle_and_excessive_depth() {
        let dir = TempDir::new().unwrap();
        let cluster_size = 1u64 << CLUSTER_BITS;
        let virtual_size = cluster_size * 4;

        let base = dir.path().join("base.raw");
        write_raw_disk(&base, virtual_size);

        // Symlinked final component on top file.
        let real_top = dir.path().join("real-top.qcow2");
        let _ =
            Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &real_top, virtual_size)
                .unwrap()
                .leak();
        let link_top = dir.path().join("link-top.qcow2");
        std::os::unix::fs::symlink(&real_top, &link_top).unwrap();
        let err = Qcow2Helper::flatten(&link_top, &dir.path().join("out-link-top.qcow2"))
            .expect_err("flatten must reject symlinked top layer");
        assert!(err.to_string().contains("Failed to open"), "{err}");

        // Symlinked backing layer.
        let link_base = dir.path().join("link-base.raw");
        std::os::unix::fs::symlink(&base, &link_base).unwrap();
        let top_with_link_base = dir.path().join("top-link-base.qcow2");
        let _ = Qcow2Helper::create_cow_child_disk(
            &link_base,
            BackingFormat::Raw,
            &top_with_link_base,
            virtual_size,
        )
        .unwrap()
        .leak();
        // `create_cow_child_disk` canonicalizes backing paths, so rewrite header directly.
        rewrite_backing_file_path_raw(&top_with_link_base, link_base.to_str().unwrap());
        let err =
            Qcow2Helper::flatten(&top_with_link_base, &dir.path().join("out-link-base.qcow2"))
                .expect_err("flatten must reject symlinked backing layer");
        assert!(err.to_string().contains("Failed to open"), "{err}");

        // Self-referencing backing cycle.
        let cycle = dir.path().join("cycle.qcow2");
        let _ = Qcow2Helper::create_cow_child_disk(&base, BackingFormat::Raw, &cycle, virtual_size)
            .unwrap()
            .leak();
        rewrite_backing_file_path_raw(&cycle, cycle.to_str().unwrap());
        let err = Qcow2Helper::flatten(&cycle, &dir.path().join("out-cycle.qcow2"))
            .expect_err("flatten must reject backing cycle");
        assert!(err.to_string().contains("cycle or duplicate"), "{err}");

        // Depth limit: 64 backing layers (65 total) succeeds; 65 backing layers (66 total) fails.
        let mut prev = base.clone();
        let mut prev_fmt = BackingFormat::Raw;
        for i in 0..=MAX_FLATTEN_BACKING_DEPTH {
            let layer = dir.path().join(format!("layer-{i}.qcow2"));
            let _ = Qcow2Helper::create_cow_child_disk(&prev, prev_fmt, &layer, virtual_size)
                .unwrap()
                .leak();
            prev = layer;
            prev_fmt = BackingFormat::Qcow2;
        }
        let at_limit = dir
            .path()
            .join(format!("layer-{}.qcow2", MAX_FLATTEN_BACKING_DEPTH - 1));
        Qcow2Helper::flatten(&at_limit, &dir.path().join("out-at-limit.qcow2"))
            .expect("flatten must accept MAX_FLATTEN_BACKING_DEPTH backing layers");
        let err = Qcow2Helper::flatten(&prev, &dir.path().join("out-over-limit.qcow2"))
            .expect_err("flatten must reject chain exceeding MAX_FLATTEN_BACKING_DEPTH");
        assert!(err.to_string().contains("maximum depth"), "{err}");
    }

    #[cfg(unix)]
    fn rewrite_backing_file_path_raw(qcow2_path: &Path, backing: &str) {
        use std::io::{Seek, SeekFrom, Write};

        let bytes = backing.as_bytes();
        let offset = 1024u64;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(qcow2_path)
            .unwrap();
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(bytes).unwrap();
        f.seek(SeekFrom::Start(8)).unwrap();
        f.write_all(&offset.to_be_bytes()).unwrap();
        f.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
        f.sync_all().unwrap();
    }
}

#[cfg(test)]
#[path = "tests/qcow2_cow.rs"]
mod cow_tests;
