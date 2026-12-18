// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The synchronous imago backend: raw and qcow2 images, with a qcow2 backing
//! chain resolved by imago, every request run inline on the worker thread.

use std::{fs::File, io, path::Path};

use imago::{
    DenyImplicitOpenGate, DynStorage, FormatAccess, FormatDriverBuilder,
    PermissiveImplicitOpenGate, format::PreallocateMode, qcow2::Qcow2, raw::Raw,
};

use super::{
    SECTOR_SHIFT, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    backend::{CompletedRequest, DiskBackend, DiskInfo, Request, RequestKind, SubmitOutcome},
};
use crate::{config::DiskFormat, virtio::EventSource};

/// An image served through imago's format driver.
pub(crate) struct ImagoBackend {
    image: FormatAccess<Box<dyn DynStorage>>,
    disk_info: DiskInfo,
}

/// A layer chain that passed read-only preflight checks and has not yet been
/// opened through `imago`.
pub(crate) struct ValidatedFdChain {
    layers: Vec<(File, DiskFormat)>,
    read_only: bool,
}

impl ImagoBackend {
    /// Opens `path` as `format`, writable unless `read_only`. A qcow2 image
    /// opens the backing chain its header names.
    pub(crate) fn open(path: &Path, format: DiskFormat, read_only: bool) -> io::Result<Self> {
        let writable = !read_only;
        let gate = PermissiveImplicitOpenGate::default();
        let image = match format {
            DiskFormat::Raw => FormatAccess::new(
                Raw::<Box<dyn DynStorage>>::builder_path(path)
                    .write(writable)
                    .open(gate)?,
            ),
            DiskFormat::Qcow2 => FormatAccess::new(
                Qcow2::<Box<dyn DynStorage>>::builder_path(path)
                    .write(writable)
                    .open(gate)?,
            ),
        };
        Ok(Self::from_image(image, read_only))
    }

    /// Runs read-only preflight validation on a pre-opened disk layer chain
    /// without writing to disk or invoking `imago`.
    pub(crate) fn preflight_fd_chain(
        layers: Vec<(File, DiskFormat)>,
        read_only: bool,
    ) -> io::Result<ValidatedFdChain> {
        if layers.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk layer chain must not be empty",
            ));
        }
        let len = layers.len();
        for (index, (file, format)) in layers.iter().enumerate() {
            if index + 1 < len && *format == DiskFormat::Raw {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only the bottom disk layer may be raw",
                ));
            }
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "disk layer must be a regular file",
                ));
            }
            #[cfg(unix)]
            validate_layer_access_mode(file, index, read_only)?;
        }

        let mut had_backing = false;
        for (file, format) in layers.iter().rev() {
            if *format == DiskFormat::Qcow2 {
                let header_info = inspect_qcow2_header(file)?;
                if header_info.has_external_data_file {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "qcow2 external data files are not permitted",
                    ));
                }
                if header_info.has_unsupported_incompat {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "qcow2 image has unsupported incompatible features",
                    ));
                }
                if had_backing && !header_info.has_backing {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unexpected backing layer for qcow2 image without backing file",
                    ));
                }
                if !had_backing && header_info.has_backing {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "qcow2 backing file must be provided explicitly",
                    ));
                }
            }
            had_backing = true;
        }

        Ok(ValidatedFdChain { layers, read_only })
    }

    /// Opens a preflight-validated disk layer chain through `imago` with
    /// implicit file opens disabled.
    pub(crate) fn open_validated_fd_chain(validated: ValidatedFdChain) -> io::Result<Self> {
        let ValidatedFdChain { layers, read_only } = validated;
        let mut backing: Option<FormatAccess<Box<dyn DynStorage>>> = None;
        for (index, (file, format)) in layers.into_iter().enumerate().rev() {
            let writable = index == 0 && !read_only;
            let image = match format {
                DiskFormat::Raw => {
                    let storage: Box<dyn DynStorage> = Box::new(imago::file::File::try_from(file)?);
                    FormatAccess::new(
                        Raw::<Box<dyn DynStorage>>::builder(storage)
                            .write(writable)
                            .open(DenyImplicitOpenGate::default())?,
                    )
                }
                DiskFormat::Qcow2 => {
                    let storage: Box<dyn DynStorage> = Box::new(imago::file::File::try_from(file)?);
                    let mut builder =
                        Qcow2::<Box<dyn DynStorage>>::builder(storage).write(writable);
                    if let Some(prev) = backing.take() {
                        builder = builder.backing(Some(prev));
                    }
                    let qcow2 = builder.open(DenyImplicitOpenGate::default())?;
                    FormatAccess::new(qcow2)
                }
            };
            backing = Some(image);
        }

        let image = backing.expect("non-empty layers always produces a top image");
        Ok(Self::from_image(image, read_only))
    }

    /// Opens a pre-opened disk layer chain without allowing implicit file
    /// opens. `layers[0]` is the top layer (overlay or standalone image) and
    /// `layers.last()` is the bottom base layer.
    #[cfg(test)]
    pub(crate) fn from_fd_chain(
        layers: Vec<(File, DiskFormat)>,
        read_only: bool,
    ) -> io::Result<Self> {
        Self::open_validated_fd_chain(Self::preflight_fd_chain(layers, read_only)?)
    }

    fn from_image(image: FormatAccess<Box<dyn DynStorage>>, read_only: bool) -> Self {
        let disk_info = DiskInfo {
            capacity_sectors: image.size() >> SECTOR_SHIFT,
            read_only,
            // imago zeroes what the format cannot discard, so any sector
            // boundary is acceptable.
            discard_sector_alignment: 1,
        };
        Self { image, disk_info }
    }

    /// Runs one request to completion.
    fn execute(&mut self, kind: &mut RequestKind) -> io::Result<()> {
        match kind {
            RequestKind::In { offset, buf } => self.image.read(buf.as_mut_slice(), *offset),
            RequestKind::Out { offset, buf, sync } => {
                self.image.write(buf.as_slice(), *offset)?;
                if *sync { self.flush() } else { Ok(()) }
            }
            RequestKind::Flush => self.flush(),
            RequestKind::Discard { offset, len } => self.image.discard_to_zero(*offset, *len),
        }
    }
}

impl DiskBackend for ImagoBackend {
    fn disk_info(&self) -> DiskInfo {
        self.disk_info
    }

    fn submit(&mut self, token: u32, mut request: Request) -> SubmitOutcome {
        let status = match self.execute(&mut request.kind) {
            Ok(()) => VIRTIO_BLK_S_OK,
            Err(error) => {
                tracing::debug!(%error, "block request failed");
                VIRTIO_BLK_S_IOERR
            }
        };
        SubmitOutcome::Done(CompletedRequest {
            token,
            status,
            request,
        })
    }

    fn resize_grow(&mut self, bytes: u64) -> io::Result<DiskInfo> {
        #[cfg(target_os = "linux")]
        match self.image.inner().format() {
            imago::format::Format::Qcow2 => {
                // Temporary allowance based on measurements of fresh qcow2
                // images. Existing cluster layouts can require more space.
                const GIB: u64 = 1 << 30;
                const METADATA_BYTES_PER_GIB: u64 = 1 << 20;
                let metadata_reserve = bytes.div_ceil(GIB) * METADATA_BYTES_PER_GIB;
                check_file_size_limit(bytes, metadata_reserve)?;
            }
            imago::format::Format::Raw => check_file_size_limit(bytes, 0)?,
            _ => {}
        }
        // `None` only grows metadata and the file length: the new range reads
        // as zeroes because it maps nothing, even past a shorter backing file.
        self.image.resize_grow(bytes, PreallocateMode::None)?;
        self.disk_info.capacity_sectors = self.image.size() >> SECTOR_SHIFT;
        Ok(self.disk_info)
    }

    fn completions(&mut self, _out: &mut Vec<CompletedRequest>) {}

    fn event_source(&mut self) -> Option<Box<dyn EventSource>> {
        None
    }

    fn flush(&mut self) -> io::Result<()> {
        self.image.flush()?;
        self.image.sync()
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Qcow2HeaderInfo {
    pub(super) has_backing: bool,
    pub(super) has_external_data_file: bool,
    pub(super) has_unsupported_incompat: bool,
}

const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";
const QCOW2_INCOMPAT_DATA_FILE: u64 = 1 << 2;
const QCOW2_V2_MIN_HEADER_LEN: usize = 72;
const QCOW2_V3_MIN_HEADER_LEN: usize = 104;
// Matches imago-0.2.6 MIN_CLUSTER_SIZE (512) ..= MAX_CLUSTER_SIZE (2 MiB).
const QCOW2_MIN_CLUSTER_BITS: u32 = 9;
const QCOW2_MAX_CLUSTER_BITS: u32 = 21;

/// Validates the qcow2 header prefix and file length without moving the file
/// descriptor offset.
pub(super) fn inspect_qcow2_header(file: &File) -> io::Result<Qcow2HeaderInfo> {
    let file_len = file.metadata()?.len();
    let mut buf = [0u8; QCOW2_V3_MIN_HEADER_LEN];
    let n = read_prefix_at_zero(file, &mut buf)?;
    if n < QCOW2_V2_MIN_HEADER_LEN || file_len < QCOW2_V2_MIN_HEADER_LEN as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated qcow2 header",
        ));
    }
    if buf[0..4] != QCOW2_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid qcow2 magic",
        ));
    }
    let version = u32::from_be_bytes(buf[4..8].try_into().expect("four bytes"));
    let (has_external_data_file, has_unsupported_incompat) = match version {
        2 => (false, false),
        3 => {
            if n < QCOW2_V3_MIN_HEADER_LEN || file_len < QCOW2_V3_MIN_HEADER_LEN as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated qcow2 v3 header",
                ));
            }
            let header_length = u32::from_be_bytes(buf[100..104].try_into().expect("four bytes"));
            if (header_length as usize) < QCOW2_V3_MIN_HEADER_LEN
                || u64::from(header_length) > file_len
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid qcow2 v3 header length",
                ));
            }
            let incompat = u64::from_be_bytes(buf[72..80].try_into().expect("eight bytes"));
            (
                (incompat & QCOW2_INCOMPAT_DATA_FILE) != 0,
                (incompat & !QCOW2_INCOMPAT_DATA_FILE) != 0,
            )
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported qcow2 version {version}"),
            ));
        }
    };
    let cluster_bits = u32::from_be_bytes(buf[20..24].try_into().expect("four bytes"));
    if !(QCOW2_MIN_CLUSTER_BITS..=QCOW2_MAX_CLUSTER_BITS).contains(&cluster_bits) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid qcow2 cluster_bits {cluster_bits}"),
        ));
    }
    let cluster_size = 1u64 << cluster_bits;
    let virtual_size = u64::from_be_bytes(buf[24..32].try_into().expect("eight bytes"));

    let l1_size = u32::from_be_bytes(buf[36..40].try_into().expect("four bytes"));
    let l1_table_offset = u64::from_be_bytes(buf[40..48].try_into().expect("eight bytes"));
    if !l1_table_offset.is_multiple_of(cluster_size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated or invalid qcow2 L1 table",
        ));
    }
    let l2_entries = cluster_size / 8;
    let l2_coverage = cluster_size * l2_entries;
    let min_l1_entries = virtual_size.div_ceil(l2_coverage);
    if u64::from(l1_size) < min_l1_entries {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "qcow2 L1 table too small for virtual size",
        ));
    }
    if l1_size > 0 {
        let l1_bytes = u64::from(l1_size).checked_mul(8).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "qcow2 L1 table size overflow")
        })?;
        let l1_end = l1_table_offset.checked_add(l1_bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "qcow2 L1 table offset overflow")
        })?;
        if l1_table_offset == 0 || l1_end > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated or invalid qcow2 L1 table",
            ));
        }
    }

    let refcount_table_offset = u64::from_be_bytes(buf[48..56].try_into().expect("eight bytes"));
    let refcount_table_clusters = u32::from_be_bytes(buf[56..60].try_into().expect("four bytes"));
    // Both imago-0.2.6 and qemu-img allocate a non-empty refcount table even
    // for virtual_size == 0 images; an empty table risks clobbering cluster 0
    // on the first allocation.
    if refcount_table_clusters == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing qcow2 refcount table",
        ));
    }
    let refcount_bytes = u64::from(refcount_table_clusters)
        .checked_mul(cluster_size)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "qcow2 refcount table size overflow",
            )
        })?;
    let refcount_end = refcount_table_offset
        .checked_add(refcount_bytes)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "qcow2 refcount table offset overflow",
            )
        })?;
    if refcount_table_offset == 0
        || !refcount_table_offset.is_multiple_of(cluster_size)
        || refcount_end > file_len
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated or invalid qcow2 refcount table",
        ));
    }

    let backing_file_offset = u64::from_be_bytes(buf[8..16].try_into().expect("eight bytes"));
    // Match imago-0.2.6 (`qcow2/metadata.rs`), which treats any non-zero
    // `backing_file_offset` as a backing reference even when size is 0.
    let has_backing = backing_file_offset != 0;
    Ok(Qcow2HeaderInfo {
        has_backing,
        has_external_data_file,
        has_unsupported_incompat,
    })
}

#[cfg(unix)]
fn read_prefix_at_zero(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;

    let mut total = 0;
    while total < buf.len() {
        match file.read_at(&mut buf[total..], total as u64) {
            Ok(0) => break,
            Ok(read) => total += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

#[cfg(not(unix))]
fn read_prefix_at_zero(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};

    let mut cloned = file.try_clone()?;
    let saved = cloned.stream_position()?;
    cloned.seek(SeekFrom::Start(0))?;
    let mut total = 0;
    let result = loop {
        if total == buf.len() {
            break Ok(total);
        }
        match cloned.read(&mut buf[total..]) {
            Ok(0) => break Ok(total),
            Ok(read) => total += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(err),
        }
    };
    let _ = cloned.seek(SeekFrom::Start(saved));
    result
}

#[cfg(unix)]
fn validate_layer_access_mode(file: &File, index: usize, read_only: bool) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `F_GETFL` takes no extra arguments and inspects the open file
    // description flags of `file`.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    if flags & (libc::O_PATH | libc::O_DIRECT) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "disk layer file descriptor must not be opened with O_PATH or O_DIRECT",
        ));
    }
    let mode = flags & libc::O_ACCMODE;
    if !matches!(mode, libc::O_RDONLY | libc::O_RDWR) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "disk layer file descriptor must be readable",
        ));
    }
    if index == 0 {
        if !read_only {
            if mode != libc::O_RDWR {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "writable top disk layer must be opened read-write",
                ));
            }
            if flags & libc::O_APPEND != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "writable top disk layer must not be opened with O_APPEND",
                ));
            }
        }
    } else if mode != libc::O_RDONLY {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backing disk layer must be opened read-only",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_file_size_limit(bytes: u64, metadata_reserve: u64) -> io::Result<()> {
    let mut limit = libc::rlimit64 {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit64 writes the calling process's limits to this struct.
    if unsafe { libc::getrlimit64(libc::RLIMIT_FSIZE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let soft_limit = limit.rlim_cur;
    let required = u128::from(bytes) + u128::from(metadata_reserve);
    if soft_limit != u64::MAX && required > u128::from(soft_limit) {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "Resize to {bytes} bytes needs an estimated host file size of {required} bytes \
                 (including {metadata_reserve} bytes for metadata), above the RLIMIT_FSIZE \
                 soft limit of {soft_limit} bytes"
            ),
        ));
    }
    Ok(())
}
