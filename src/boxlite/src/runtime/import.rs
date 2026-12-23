//! Box import from `.boxlite` archives.

use std::path::Path;
use std::sync::Arc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};

use crate::disk::constants::filenames as disk_filenames;
use crate::litebox::LiteBox;
use crate::litebox::archive::disk::{ArchiveManifest, PUBLISHED_PORTS_ARCHIVE_VERSION};
use crate::litebox::archive::format::{ManifestKind, inspect_manifest_kind};
use crate::litebox::archive::{
    FullCheckpointManifest, GUEST_ROOTFS_FILENAME, MEMORY_FILENAME, MemoryCheckpointMetadata,
    STATE_FILENAME, extract_with_manifest_precheck, move_file, sha256_file, sparse_sha256_file,
};
use crate::litebox::migration::DiskRestart;
use crate::runtime::advanced_options::SecurityOptions;
use crate::runtime::layout::BoxFilesystemLayout;
use crate::runtime::options::{
    ArchiveImportPolicy, BoxArchive, BoxOptions, NetworkMode, OutboundNetworkConfig, RootfsSpec,
    normalize_legacy_ports,
};
use crate::runtime::rt_impl::RuntimeImpl;
use crate::runtime::types::ContainerID;

#[derive(Debug)]
enum ImportedManifest {
    Disk(ArchiveManifest),
    Full(FullCheckpointManifest),
}

/// Import a box from a `.boxlite` archive.
///
/// Creates a new box with a new ID from archived disk images and
/// configuration. Disk-only archives start in `Stopped` state; full memory
/// checkpoint archives (`format: "full"`) start in `Configured` state with
/// `pending_memory_restore = true`.
pub(crate) async fn import_box(
    runtime: &Arc<RuntimeImpl>,
    archive: BoxArchive,
    name: Option<String>,
) -> BoxliteResult<LiteBox> {
    import_box_inner(runtime, archive, name, None).await
}

#[cfg(test)]
pub(crate) async fn import_box_with_platform(
    runtime: &Arc<RuntimeImpl>,
    archive: BoxArchive,
    name: Option<String>,
    platform: &str,
) -> BoxliteResult<LiteBox> {
    import_box_inner(runtime, archive, name, Some(platform)).await
}

async fn import_box_inner(
    runtime: &Arc<RuntimeImpl>,
    archive: BoxArchive,
    name: Option<String>,
    platform_override: Option<&str>,
) -> BoxliteResult<LiteBox> {
    let t0 = std::time::Instant::now();
    let archive_path = archive.path().to_path_buf();
    if !archive_path.exists() {
        return Err(BoxliteError::NotFound(format!(
            "Archive not found: {}",
            archive_path.display()
        )));
    }

    let import_policy = archive.import_policy();
    let restore_key = archive.restore_key;
    let owned_platform = platform_override.map(str::to_owned);

    // Phase 1: Extract and validate archive (blocking I/O).
    let layout = runtime.layout.clone();
    let migration = archive.runner_bindings.is_some();
    let (manifest, temp_dir, bundled) = tokio::task::spawn_blocking(move || {
        extract_and_validate_with_policy(
            &archive_path,
            &layout,
            import_policy,
            owned_platform.as_deref(),
            None,
            migration,
        )
    })
    .await
    .map_err(|e| BoxliteError::Internal(format!("Import extraction task panicked: {}", e)))??;

    let mut options = options_from_manifest(&manifest, import_policy)?;
    let mut restart = None;
    if let Some(bindings) = archive.runner_bindings {
        if !options.secrets.is_empty()
            || !options.mounts.is_empty()
            || !matches!(manifest, ImportedManifest::Disk(_))
        {
            return Err(BoxliteError::InvalidArgument(
                "migration requires a disk without external bindings".into(),
            ));
        }
        let (RootfsSpec::Image(expected), RootfsSpec::Image(image)) =
            (&bindings.rootfs, &options.rootfs)
        else {
            return Err(BoxliteError::InvalidArgument(
                "migration requires an image".into(),
            ));
        };
        if image != expected {
            return Err(BoxliteError::InvalidArgument(
                "migration image differs from receipt".into(),
            ));
        }
        // The Runner has already replaced the allowlisted Agent directory.
        options.volumes.extend(bindings.volumes);
        options.secrets = bindings.secrets;
        options.validate_secrets()?;
        options.sanitize()?;
        restart = Some(DiskRestart::for_import(&runtime.image_manager, expected, bundled).await?);
    }

    let memory_checkpoint = match &manifest {
        ImportedManifest::Disk(_) => None,
        ImportedManifest::Full(full) => {
            let mem = &full.memory_checkpoint;
            let cid = ContainerID::parse(&mem.container_id).ok_or_else(|| {
                BoxliteError::Storage(format!(
                    "Invalid container_id in memory checkpoint manifest: {:?}",
                    mem.container_id
                ))
            })?;
            let outbound = mem.outbound_disabled.then_some(OutboundNetworkConfig {
                mode: NetworkMode::Disabled,
                allow_net: Vec::new(),
                deny_net: options.deny_net.clone(),
            });
            Some((cid, outbound, mem.guest_rootfs_checksum.is_some()))
        }
    };

    // Phase 2: Validate disks and install into an isolated staging directory
    // under runtime temp_dir so extra archive members cannot leak into box home.
    std::fs::create_dir_all(runtime.layout.temp_dir()).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to create import temp dir {}: {}",
            runtime.layout.temp_dir().display(),
            e
        ))
    })?;
    let staging_temp = tempfile::Builder::new()
        .prefix("import-staging-")
        .tempdir_in(runtime.layout.temp_dir())
        .map_err(|e| BoxliteError::Storage(format!("Failed to create import staging dir: {e}")))?;
    let staging_dir = staging_temp.path().to_path_buf();
    let temp_path = temp_dir.path().to_path_buf();
    let staging_clone = staging_dir.clone();
    let has_guest_rootfs = memory_checkpoint
        .as_ref()
        .is_some_and(|(_, _, has_guest_rootfs)| *has_guest_rootfs);
    let has_memory_checkpoint = memory_checkpoint.is_some();
    tokio::task::spawn_blocking(move || {
        install_disks(&temp_path, &staging_clone)?;
        if let Some(restart) = restart {
            restart.stage(&staging_clone)?;
        }
        if has_memory_checkpoint {
            install_checkpoint_artifacts(&temp_path, &staging_clone, has_guest_rootfs)?;
        }
        Ok::<(), BoxliteError>(())
    })
    .await
    .map_err(|e| BoxliteError::Internal(format!("Import install task panicked: {}", e)))??;

    let litebox = if let Some((container_id, outbound_policy, has_guest_rootfs)) = memory_checkpoint
    {
        runtime
            .provision_box_with_restore(
                staging_dir,
                name,
                options,
                restore_key,
                None,
                None,
                Some(container_id),
                outbound_policy,
                Some(has_guest_rootfs),
            )
            .await?
    } else {
        runtime
            // An archive carries the box's options but not what its image resolved
            // to, so an imported box has no record until one is rebuilt.
            .provision_box(staging_dir, name, options, restore_key, None, None)
            .await?
    };
    drop(staging_temp);

    tracing::info!(
        box_id = %litebox.id(),
        has_memory_checkpoint,
        elapsed_ms = t0.elapsed().as_millis() as u64,
        "Imported box from archive"
    );

    Ok(litebox)
}

fn parse_import_manifest(
    bytes: &[u8],
    policy: ArchiveImportPolicy,
    platform_override: Option<&str>,
    cpu_fingerprint_override: Option<Option<&str>>,
) -> BoxliteResult<ImportedManifest> {
    match inspect_manifest_kind(bytes)? {
        ManifestKind::LegacyDisk(_) | ManifestKind::TaggedDisk(_) => {
            crate::litebox::archive::disk::parse_manifest(bytes).map(ImportedManifest::Disk)
        }
        ManifestKind::LegacyFullDraft => Err(BoxliteError::Unsupported(
            "legacy v8 full memory checkpoint drafts are not supported; re-export with format \"full\""
                .into(),
        )),
        ManifestKind::FullCheckpoint(_) => {
            let manifest = FullCheckpointManifest::from_json_slice(bytes)?;
            validate_full_checkpoint_manifest(
                &manifest,
                policy,
                platform_override,
                cpu_fingerprint_override,
            )?;
            Ok(ImportedManifest::Full(manifest))
        }
    }
}

fn validate_full_checkpoint_manifest(
    manifest: &FullCheckpointManifest,
    policy: ArchiveImportPolicy,
    platform_override: Option<&str>,
    cpu_fingerprint_override: Option<Option<&str>>,
) -> BoxliteResult<()> {
    if manifest.container_disk_checksum.is_empty() {
        return Err(BoxliteError::Storage(
            "Invalid manifest: memory checkpoints require a container disk checksum".into(),
        ));
    }
    let mem = &manifest.memory_checkpoint;
    if mem.state_size_bytes == 0 {
        return Err(BoxliteError::Storage(
            "Invalid manifest: state_size_bytes must be greater than 0".into(),
        ));
    }
    if mem.memory_size_bytes == 0 {
        return Err(BoxliteError::Storage(
            "Invalid manifest: memory_size_bytes must be greater than 0".into(),
        ));
    }
    if policy != ArchiveImportPolicy::Trusted {
        return Err(BoxliteError::Unsupported(
            "full memory checkpoint archives cannot be imported from untrusted uploads".into(),
        ));
    }
    if !manifest.box_options.secrets.is_empty() {
        return Err(BoxliteError::Unsupported(
            "full memory checkpoint import is not supported for boxes with secrets".into(),
        ));
    }

    let engine_kind = manifest.box_options.advanced.vmm.unwrap_or_default();
    let nested_virtualization = manifest.box_options.advanced.nested_virtualization;
    let current_platform = match platform_override {
        Some(test_platform) => {
            if engine_kind != crate::vmm::VmmKind::Native {
                return Err(BoxliteError::Unsupported(
                    "full memory checkpoint restore requires the native engine".into(),
                ));
            }
            if nested_virtualization && test_platform != "linux-x86_64-kvm" {
                return Err(BoxliteError::Unsupported(
                    "full memory checkpoint restore does not support nested virtualization on this platform"
                        .into(),
                ));
            }
            test_platform
        }
        None => engine_kind.validate_memory_checkpoint("restore", nested_virtualization)?,
    };
    let expected_engine = engine_kind.as_checkpoint_engine_id();
    if mem.engine != expected_engine {
        return Err(BoxliteError::Unsupported(format!(
            "memory checkpoint engine '{}' is incompatible with target engine '{}'",
            mem.engine, expected_engine
        )));
    }
    if mem.platform != current_platform {
        return Err(BoxliteError::Unsupported(format!(
            "memory checkpoint platform '{}' is incompatible with host platform '{}'",
            mem.platform, current_platform
        )));
    }
    if let Some(ref archive_fp) = mem.cpu_fingerprint {
        if archive_fp.trim().is_empty() {
            return Err(BoxliteError::InvalidArgument(
                "Invalid manifest: memory_checkpoint.cpu_fingerprint must not be empty".into(),
            ));
        }
        let detected = cpu_fingerprint_override
            .is_none()
            .then(crate::litebox::archive::cpu_identity::detect_host_cpu_identity)
            .flatten();
        let host_fp = match cpu_fingerprint_override {
            Some(override_fp) => override_fp,
            None => detected.as_ref().map(|id| id.fingerprint.as_str()),
        };
        let model_suffix = mem
            .cpu_model
            .as_deref()
            .map(|m| format!(" (model: '{m}')"))
            .unwrap_or_default();
        let Some(host_fp) = host_fp else {
            return Err(BoxliteError::Unsupported(format!(
                "memory checkpoint cpu_fingerprint '{archive_fp}'{model_suffix} cannot be verified because host CPU fingerprint is unavailable"
            )));
        };
        if host_fp != archive_fp.as_str() {
            return Err(BoxliteError::Unsupported(format!(
                "memory checkpoint cpu_fingerprint '{archive_fp}'{model_suffix} is incompatible with host cpu_fingerprint '{host_fp}'"
            )));
        }
    }
    if !mem.state_checksum.starts_with("sha256:") {
        return Err(BoxliteError::Storage(format!(
            "Invalid manifest: unsupported state_checksum format (expected 'sha256:' prefix, got '{}')",
            mem.state_checksum
        )));
    }
    if !mem.memory_checksum.starts_with("sparse-sha256:") {
        return Err(BoxliteError::Storage(format!(
            "Invalid manifest: unsupported memory_checksum format (expected 'sparse-sha256:' prefix, got '{}')",
            mem.memory_checksum
        )));
    }
    Ok(())
}

/// Read the persisted configuration, falling back to the v1/v2 image field.
///
/// An archive is untrusted input, so its options are validated here rather
/// than after disks have been installed and box metadata persisted.
fn options_from_manifest(
    manifest: &ImportedManifest,
    policy: ArchiveImportPolicy,
) -> BoxliteResult<BoxOptions> {
    match manifest {
        ImportedManifest::Disk(m) => options_from_disk_manifest(m, policy),
        ImportedManifest::Full(m) => options_from_box_options(m.box_options.clone(), policy),
    }
}

fn options_from_disk_manifest(
    manifest: &ArchiveManifest,
    policy: ArchiveImportPolicy,
) -> BoxliteResult<BoxOptions> {
    let mut options = manifest.box_options.clone().unwrap_or_else(|| BoxOptions {
        rootfs: RootfsSpec::Image(manifest.image.clone()),
        ..Default::default()
    });
    // Up to v4 an archive's ports carried no publication semantics: a null
    // host port meant the guest port, and host_ip and protocol were ignored.
    // Canonicalize before sanitize, so the rewritten mappings are validated.
    if manifest.version < PUBLISHED_PORTS_ARCHIVE_VERSION {
        let changed_mappings = normalize_legacy_ports(&mut options.ports);
        if changed_mappings > 0 {
            tracing::warn!(
                archive_version = manifest.version,
                changed_mappings,
                "Canonicalized legacy archive port mappings"
            );
        }
    }
    options_from_box_options(options, policy)
}

fn options_from_box_options(
    mut options: BoxOptions,
    policy: ArchiveImportPolicy,
) -> BoxliteResult<BoxOptions> {
    options.validate_secret_headers()?;
    options.sanitize().map_err(|error| {
        BoxliteError::InvalidArgument(format!("invalid archive box_options: {error}"))
    })?;
    if policy == ArchiveImportPolicy::Trusted {
        return Ok(options);
    }

    // An upload must not reach into the server's host or pick its own
    // isolation, so refuse everything that would and impose server defaults.
    if options.advanced.kernel.is_some() {
        return Err(rejected_upload("custom kernels"));
    }
    if options.advanced.nested_virtualization {
        return Err(rejected_upload("nested virtualization"));
    }
    if options.advanced.vmm.is_some() {
        return Err(rejected_upload("vmm selection"));
    }
    if options.advanced.privileged {
        return Err(rejected_upload("privileged mode"));
    }
    if matches!(options.rootfs, RootfsSpec::RootfsPath(_)) {
        return Err(rejected_upload("host rootfs paths"));
    }
    // Every mount, not just a host bind: a managed volume reference in an
    // uploaded archive would also select storage the uploader does not own.
    if !options.volumes.is_empty() || !options.mounts.is_empty() {
        return Err(rejected_upload("volume mounts"));
    }
    options.advanced.security = SecurityOptions::default();
    Ok(options)
}

fn rejected_upload(subject: &str) -> BoxliteError {
    BoxliteError::Unsupported(format!(
        "{subject} cannot be requested by an archive uploaded through a REST server"
    ))
}

/// Extract archive, parse manifest, verify checksums.
#[cfg(test)]
fn extract_and_validate(
    archive_path: &Path,
    layout: &crate::runtime::layout::FilesystemLayout,
) -> BoxliteResult<(ImportedManifest, tempfile::TempDir)> {
    extract_and_validate_with_policy(
        archive_path,
        layout,
        ArchiveImportPolicy::Trusted,
        None,
        None,
        false,
    )
    .map(|(manifest, temp, _)| (manifest, temp))
}

#[cfg(test)]
fn extract_and_validate_with_platform(
    archive_path: &Path,
    layout: &crate::runtime::layout::FilesystemLayout,
    policy: ArchiveImportPolicy,
    platform: &str,
) -> BoxliteResult<(ImportedManifest, tempfile::TempDir)> {
    extract_and_validate_with_policy(archive_path, layout, policy, Some(platform), None, false)
        .map(|(manifest, temp, _)| (manifest, temp))
}

#[cfg(test)]
fn extract_and_validate_with_platform_and_cpu(
    archive_path: &Path,
    layout: &crate::runtime::layout::FilesystemLayout,
    policy: ArchiveImportPolicy,
    platform: &str,
    host_cpu_fingerprint: Option<&str>,
) -> BoxliteResult<(ImportedManifest, tempfile::TempDir)> {
    extract_and_validate_with_policy(
        archive_path,
        layout,
        policy,
        Some(platform),
        Some(host_cpu_fingerprint),
        false,
    )
    .map(|(manifest, temp, _)| (manifest, temp))
}

/// Validate the manifest before extracting and hashing archive members.
fn extract_and_validate_with_policy(
    archive_path: &Path,
    layout: &crate::runtime::layout::FilesystemLayout,
    policy: ArchiveImportPolicy,
    platform_override: Option<&str>,
    cpu_fingerprint_override: Option<Option<&str>>,
    migration: bool,
) -> BoxliteResult<(ImportedManifest, tempfile::TempDir, Option<DiskRestart>)> {
    #[derive(serde::Deserialize)]
    struct MigrationFields {
        runner_restart: Option<DiskRestart>,
    }
    let ((manifest, restart), temp_dir) =
        extract_with_manifest_precheck(archive_path, &layout.temp_dir(), |bytes| {
            let manifest =
                parse_import_manifest(bytes, policy, platform_override, cpu_fingerprint_override)?;
            let restart = if migration {
                serde_json::from_slice::<MigrationFields>(bytes)?.runner_restart
            } else {
                None
            };
            Ok((manifest, restart))
        })?;

    let container_disk_checksum = match &manifest {
        ImportedManifest::Disk(m) => m.container_disk_checksum.as_str(),
        ImportedManifest::Full(m) => m.container_disk_checksum.as_str(),
    };
    let mem_checkpoint: Option<&MemoryCheckpointMetadata> = match &manifest {
        ImportedManifest::Disk(_) => None,
        ImportedManifest::Full(m) => Some(&m.memory_checkpoint),
    };

    // Phase 1: verify required extracted files exist, stay inside extraction dir,
    // and match declared sizes before spawning parallel checksum workers.
    let extracted_container = temp_dir.path().join(disk_filenames::CONTAINER_DISK);
    if !extracted_container.exists() {
        return Err(BoxliteError::Storage(format!(
            "Invalid archive: {} not found",
            disk_filenames::CONTAINER_DISK
        )));
    }
    ensure_within_extraction_dir(&extracted_container, temp_dir.path())?;

    let extracted_state = temp_dir.path().join(STATE_FILENAME);
    let extracted_memory = temp_dir.path().join(MEMORY_FILENAME);
    let extracted_guest_rootfs = temp_dir.path().join(GUEST_ROOTFS_FILENAME);

    if let Some(mem) = mem_checkpoint {
        if !extracted_state.exists() {
            return Err(BoxliteError::Storage(format!(
                "Invalid archive: {} not found",
                STATE_FILENAME
            )));
        }
        ensure_within_extraction_dir(&extracted_state, temp_dir.path())?;
        let state_size = std::fs::metadata(&extracted_state)?.len();
        if state_size != mem.state_size_bytes {
            return Err(BoxliteError::Storage(format!(
                "State size mismatch: expected {}, got {}",
                mem.state_size_bytes, state_size
            )));
        }

        if !extracted_memory.exists() {
            return Err(BoxliteError::Storage(format!(
                "Invalid archive: {} not found",
                MEMORY_FILENAME
            )));
        }
        ensure_within_extraction_dir(&extracted_memory, temp_dir.path())?;
        let memory_size = std::fs::metadata(&extracted_memory)?.len();
        if memory_size != mem.memory_size_bytes {
            return Err(BoxliteError::Storage(format!(
                "Memory size mismatch: expected {}, got {}",
                mem.memory_size_bytes, memory_size
            )));
        }

        match &mem.guest_rootfs_checksum {
            Some(_) => {
                if !extracted_guest_rootfs.exists() {
                    return Err(BoxliteError::Storage(format!(
                        "Invalid archive: {} not found",
                        GUEST_ROOTFS_FILENAME
                    )));
                }
                ensure_within_extraction_dir(&extracted_guest_rootfs, temp_dir.path())?;
            }
            None => match extracted_guest_rootfs.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(BoxliteError::Storage(format!(
                        "Invalid archive: unexpected {} when guest_rootfs_checksum is omitted",
                        GUEST_ROOTFS_FILENAME
                    )));
                }
                Err(error) => {
                    return Err(BoxliteError::Storage(format!(
                        "Failed to inspect extracted {}: {error}",
                        GUEST_ROOTFS_FILENAME
                    )));
                }
            },
        }
    }

    // Phase 2: verify all checksums in parallel (`disk`, `state`, `memory`, `guest-rootfs`).
    std::thread::scope(|s| -> BoxliteResult<()> {
        let container_handle = (!container_disk_checksum.is_empty()).then(|| {
            s.spawn(|| -> BoxliteResult<()> {
                let actual = sha256_file(&extracted_container)?;
                if actual != container_disk_checksum {
                    return Err(BoxliteError::Storage(format!(
                        "Container disk checksum mismatch: expected {}, got {}",
                        container_disk_checksum, actual
                    )));
                }
                Ok(())
            })
        });

        let state_handle = mem_checkpoint.map(|mem| {
            s.spawn(|| -> BoxliteResult<()> {
                let actual = sha256_file(&extracted_state)?;
                if actual != mem.state_checksum {
                    return Err(BoxliteError::Storage(format!(
                        "State checksum mismatch: expected {}, got {}",
                        mem.state_checksum, actual
                    )));
                }
                Ok(())
            })
        });

        let memory_handle = mem_checkpoint.map(|mem| {
            s.spawn(|| -> BoxliteResult<()> {
                let actual = sparse_sha256_file(&extracted_memory)?;
                if actual != mem.memory_checksum {
                    return Err(BoxliteError::Storage(format!(
                        "Memory checksum mismatch: expected {}, got {}",
                        mem.memory_checksum, actual
                    )));
                }
                Ok(())
            })
        });

        let guest_rootfs_res = if let Some(expected) =
            mem_checkpoint.and_then(|mem| mem.guest_rootfs_checksum.as_deref())
        {
            let actual = sha256_file(&extracted_guest_rootfs)?;
            if actual != expected {
                Err(BoxliteError::Storage(format!(
                    "Guest rootfs checksum mismatch: expected {}, got {}",
                    expected, actual
                )))
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };

        if let Some(h) = container_handle {
            h.join().map_err(|_| {
                BoxliteError::Storage("Checksum worker thread panicked for container disk".into())
            })??;
        }
        if let Some(h) = state_handle {
            h.join().map_err(|_| {
                BoxliteError::Storage("Checksum worker thread panicked for state".into())
            })??;
        }
        if let Some(h) = memory_handle {
            h.join().map_err(|_| {
                BoxliteError::Storage("Checksum worker thread panicked for memory".into())
            })??;
        }
        guest_rootfs_res
    })?;

    Ok((manifest, temp_dir, restart))
}

/// Validate and stage memory checkpoint artifacts into `box_home/checkpoint/`.
fn install_checkpoint_artifacts(
    temp_dir: &Path,
    box_home: &Path,
    has_guest_rootfs: bool,
) -> BoxliteResult<()> {
    let checkpoint_dir = BoxFilesystemLayout::checkpoint_dir_for(box_home);
    std::fs::create_dir_all(&checkpoint_dir).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to create checkpoint directory {}: {}",
            checkpoint_dir.display(),
            e
        ))
    })?;

    for filename in [STATE_FILENAME, MEMORY_FILENAME] {
        let extracted = temp_dir.join(filename);
        ensure_within_extraction_dir(&extracted, temp_dir)?;
        move_file(&extracted, &checkpoint_dir.join(filename))?;
    }
    if has_guest_rootfs {
        let extracted = temp_dir.join(GUEST_ROOTFS_FILENAME);
        ensure_within_extraction_dir(&extracted, temp_dir)?;
        move_file(&extracted, &checkpoint_dir.join(GUEST_ROOTFS_FILENAME))?;
    }
    Ok(())
}

/// Validate disk security and move disks into box_home/disks/.
fn install_disks(temp_dir: &Path, box_home: &Path) -> BoxliteResult<()> {
    // Security: the disk about to become a box's own must be a file this
    // extraction produced, and must not reach any further on its own. A
    // crafted archive would otherwise point it at /etc/shadow or another
    // box's disk, leaking data on first read.
    let extracted_container = temp_dir.join(disk_filenames::CONTAINER_DISK);
    ensure_within_extraction_dir(&extracted_container, temp_dir)?;
    validate_no_backing_references(&extracted_container)?;

    let disks_dir = box_home.join("disks");
    std::fs::create_dir_all(&disks_dir).map_err(|e| {
        BoxliteError::Storage(format!(
            "Failed to create disks directory {}: {}",
            disks_dir.display(),
            e
        ))
    })?;

    move_file(
        &extracted_container,
        &disks_dir.join(disk_filenames::CONTAINER_DISK),
    )?;

    Ok(())
}

/// Reject an imported disk that resolves outside the extraction directory.
///
/// Extraction already refuses link members, so this is the assertion rather
/// than the control — but it is the last look before the rename turns this
/// path into a box's own disk, and a path that escaped would hand the new box
/// someone else's.
fn ensure_within_extraction_dir(disk_path: &Path, extraction_dir: &Path) -> BoxliteResult<()> {
    let resolve = |path: &Path| -> BoxliteResult<std::path::PathBuf> {
        path.canonicalize().map_err(|e| {
            BoxliteError::Storage(format!("Failed to resolve {}: {}", path.display(), e))
        })
    };

    // Both sides are resolved: the extraction directory itself can sit under a
    // symlinked home, and comparing a resolved disk against an unresolved root
    // would reject every such install.
    let resolved_disk = resolve(disk_path)?;
    let resolved_root = resolve(extraction_dir)?;

    if !resolved_disk.starts_with(&resolved_root) {
        return Err(BoxliteError::InvalidState(format!(
            "Imported disk '{}' resolves outside the extraction directory. \
             This is not allowed for security reasons.",
            disk_path.display()
        )));
    }

    Ok(())
}

/// Reject qcow2 disks with backing file references (security check).
pub(crate) fn validate_no_backing_references(disk_path: &Path) -> BoxliteResult<()> {
    match crate::disk::read_backing_file_path(disk_path) {
        Ok(None) => Ok(()),
        Ok(Some(backing)) => Err(BoxliteError::InvalidState(format!(
            "Imported disk '{}' has backing file reference '{}'. \
             This is not allowed for security reasons.",
            disk_path.display(),
            backing
        ))),
        // A disk the parser cannot read is a disk this check cannot clear.
        // Reading the error as "no backing reference" hands the verdict to
        // whatever the file happens to be.
        Err(error) => Err(BoxliteError::InvalidState(format!(
            "Imported disk '{}' is not a readable qcow2 image: {error}",
            disk_path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    pub(super) fn v3_manifest(options: BoxOptions) -> ImportedManifest {
        ImportedManifest::Disk(v3_disk_manifest(options))
    }

    pub(super) fn v3_disk_manifest(options: BoxOptions) -> ArchiveManifest {
        ArchiveManifest {
            version: 3,
            box_name: None,
            image: "alpine:latest".to_string(),
            box_options: Some(options),
            guest_disk_checksum: String::new(),
            container_disk_checksum: String::new(),
            exported_at: "2026-07-26T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn required_headers_import_rejects_before_install() {
        for suffix in ["", ",\"headers\":null", ",\"headers\":{}"] {
            let secret = serde_json::from_str(&format!(r#"{{"name":"x","hosts":["api.test.com"],"placeholder":"dummy","value":"private-token"{suffix}}}"#)).unwrap();
            let manifest = v3_manifest(BoxOptions {
                secrets: vec![secret],
                ..Default::default()
            });
            for policy in [
                ArchiveImportPolicy::Trusted,
                ArchiveImportPolicy::UntrustedRemote,
            ] {
                let error = options_from_manifest(&manifest, policy)
                    .expect_err("import accepted missing headers");
                assert!(
                    error
                        .to_string()
                        .contains("secret \"x\" has no headers; recreate the box with headers")
                );
            }
        }
    }

    fn loopback_port() -> crate::runtime::options::PortSpec {
        crate::runtime::options::PortSpec {
            host_port: Some(18080),
            guest_port: 80,
            protocol: crate::runtime::options::PortProtocol::Tcp,
            host_ip: Some("127.0.0.1".to_string()),
        }
    }

    /// The importer's canonicalization window is the other half of the archive
    /// version contract: below v5 a mapping predates publication semantics and
    /// must be rewritten, at v5 it carries them and must be left exactly alone.
    /// A window that swallowed v5 would clear `host_ip` and turn a loopback
    /// publication into one on every interface.
    #[test]
    fn canonicalization_window_stops_at_the_published_ports_version() {
        let options = BoxOptions {
            ports: vec![loopback_port()],
            ..Default::default()
        };

        let mut legacy = v3_disk_manifest(options.clone());
        legacy.version = PUBLISHED_PORTS_ARCHIVE_VERSION - 1;
        let rewritten = options_from_manifest(
            &ImportedManifest::Disk(legacy),
            ArchiveImportPolicy::Trusted,
        )
        .unwrap();
        assert_eq!(
            rewritten.ports[0].host_ip, None,
            "a pre-publication archive never meant its bind IP"
        );

        let mut current = v3_disk_manifest(options.clone());
        current.version = PUBLISHED_PORTS_ARCHIVE_VERSION;
        let preserved = options_from_manifest(
            &ImportedManifest::Disk(current),
            ArchiveImportPolicy::Trusted,
        )
        .unwrap();
        assert_eq!(
            preserved.ports, options.ports,
            "a v5 archive carries publication semantics and must survive import intact"
        );
    }

    #[test]
    fn untrusted_import_rejects_nested_virtualization() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.nested_virtualization = true;
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap_err();

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("nested virtualization"));
    }

    #[test]
    fn untrusted_import_rejects_vmm_selection() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.vmm = Some(crate::vmm::VmmKind::Native);
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap_err();

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("vmm selection"));
    }

    #[test]
    fn untrusted_import_rejects_privileged() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.privileged = true;
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap_err();

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("privileged mode"));
    }

    #[test]
    fn untrusted_import_rejects_custom_kernel() {
        // A real file, so `sanitize()` passes and the upload policy — not path
        // validation — is what rejects the archive.
        let kernel = tempfile::NamedTempFile::new().unwrap();
        let mut options = BoxOptions::default();
        options.advanced.kernel = Some(crate::experimental::custom_kernel::KernelOptions::new(
            kernel.path(),
        ));

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap_err();

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("custom kernels"));
    }

    #[test]
    fn untrusted_import_rejects_host_volumes() {
        let mut options = BoxOptions::default();
        options
            .volumes
            .push(crate::runtime::options::VolumeSpec::bind_mount(
                "/", "/host",
            ));

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .expect_err("untrusted archives must not select server host paths");

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("volume mounts"));
    }

    /// The second mount kind is refused by the same gate. A managed volume
    /// names storage the uploader does not necessarily own, so an archive
    /// arriving over REST must not be able to select one either.
    #[test]
    fn untrusted_import_rejects_managed_volumes() {
        let mut options = BoxOptions::default();
        options
            .volumes
            .push(crate::runtime::options::VolumeSpec::managed_volume(
                "someone-elses-data",
                "/data",
            ));

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .expect_err("untrusted archives must not select managed volumes");

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("volume mounts"));
    }

    #[test]
    fn import_typed_mount_policy_depends_on_trust() {
        use crate::runtime::options::MountSpec;

        let trusted = BoxOptions {
            mounts: vec![MountSpec::bind_mount("/srv/data", "/data")],
            ..Default::default()
        };
        options_from_manifest(&v3_manifest(trusted), ArchiveImportPolicy::Trusted)
            .expect("trusted archives may carry typed mounts");

        for mount in [
            MountSpec::bind_mount("/srv/data", "/data"),
            MountSpec::volume_mount("workspace", "/workspace"),
        ] {
            let options = BoxOptions {
                mounts: vec![mount],
                ..Default::default()
            };
            let error =
                options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                    .expect_err("untrusted archives must not select server storage");
            assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
            assert!(error.to_string().contains("volume mounts"), "{error}");
        }
    }

    #[test]
    fn untrusted_import_rejects_host_rootfs_paths() {
        let options = BoxOptions {
            rootfs: RootfsSpec::RootfsPath("/".to_string()),
            ..Default::default()
        };

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .expect_err("untrusted archives must not select a server rootfs path");

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("host rootfs paths"));
    }

    #[test]
    fn untrusted_import_replaces_archive_security_with_server_default() {
        let mut options = BoxOptions::default();
        options.advanced.security = SecurityOptions::disabled();

        let resolved =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap();

        assert_eq!(resolved.advanced.security, SecurityOptions::default());
    }

    #[test]
    fn trusted_import_preserves_archive_configuration() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.nested_virtualization = true;
        advanced.privileged = true;
        advanced.security = SecurityOptions::disabled();
        advanced.security.resource_limits.max_file_size = Some(1 << 30);
        let security = advanced.security.clone();
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let resolved =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::Trusted).unwrap();

        assert!(resolved.advanced.nested_virtualization);
        assert!(resolved.advanced.privileged);

        assert_eq!(resolved.advanced.security, security);
    }

    #[test]
    fn imported_capability_policy_is_validated_before_install() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced
            .set_capabilities(Some(
                crate::runtime::advanced_options::ContainerCapabilities {
                    drop: vec!["NET-ADMIN".into()],
                    ..Default::default()
                },
            ))
            .unwrap();
        let manifest = ArchiveManifest {
            version: 3,
            box_name: Some("untrusted".into()),
            image: "alpine:latest".into(),
            box_options: Some(BoxOptions {
                advanced,
                ..Default::default()
            }),
            guest_disk_checksum: String::new(),
            container_disk_checksum: String::new(),
            exported_at: "2026-01-01T00:00:00Z".into(),
        };

        let error = options_from_manifest(
            &ImportedManifest::Disk(manifest),
            ArchiveImportPolicy::Trusted,
        )
        .expect_err("malformed archived capability policy must be rejected");
        assert!(matches!(error, BoxliteError::InvalidArgument(_)));
        assert!(error.to_string().contains("NET-ADMIN"));
    }

    #[test]
    fn test_validate_no_backing_references_rejects_absolute() {
        let dir = TempDir::new_in("/tmp").unwrap();
        let disk = dir.path().join("evil.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, Some("/etc/shadow"));

        let result = validate_no_backing_references(&disk);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("backing file reference"), "Got: {msg}");
        assert!(msg.contains("/etc/shadow"), "Got: {msg}");
    }

    #[test]
    fn test_validate_no_backing_references_rejects_relative() {
        let dir = TempDir::new_in("/tmp").unwrap();
        let disk = dir.path().join("evil.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, Some("../../other/disk.qcow2"));

        let result = validate_no_backing_references(&disk);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_no_backing_references_accepts_standalone() {
        let dir = TempDir::new_in("/tmp").unwrap();
        let disk = dir.path().join("clean.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, None);

        let result = validate_no_backing_references(&disk);
        assert!(result.is_ok());
    }

    /// The backing-file scan is the import path's only disk-level security
    /// decision, so it has to fail closed. A disk it cannot parse is a disk it
    /// cannot clear — treating the parse error as "no backing reference" hands
    /// the verdict to whatever the file happens to be.
    #[test]
    fn test_validate_no_backing_references_rejects_unparsable_disk() {
        let dir = TempDir::new_in("/tmp").unwrap();
        let disk = dir.path().join("not-a-qcow2.qcow2");
        std::fs::write(&disk, b"this is not a qcow2 header at all").unwrap();

        let error = validate_no_backing_references(&disk)
            .expect_err("an unparsable disk must not be treated as safe");
        assert!(
            error.to_string().contains("qcow2"),
            "the error must say the disk is not a usable qcow2, got: {error}"
        );
    }
    #[test]
    fn full_checkpoint_archives_are_unsupported() {
        use crate::litebox::archive::build_zstd_tar_archive;
        use crate::runtime::layout::FilesystemLayout;
        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let (disk_path, archive_path) = (
            dir.path().join("disk"),
            dir.path().join("checkpoint.boxlite"),
        );
        std::fs::write(&disk_path, b"test disk").unwrap();
        for (json, expect_unsupported) in [
            (
                serde_json::json!({"version": 8, "image": "alpine:latest", "memory_checkpoint": {"memory_size_bytes": 4096}, "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
            (
                serde_json::json!({"version": 8, "image": "alpine:latest", "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
            (
                serde_json::json!({"version": 7, "image": "alpine:latest", "memory_checkpoint": {"memory_size_bytes": 4096}, "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
            (
                serde_json::json!({"format": "full", "format_version": 1, "image": "alpine:latest", "box_options": {}, "memory_checkpoint": {"memory_size_bytes": 4096}, "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                false,
            ),
            (
                serde_json::json!({"format": "full", "format_version": 1, "image": "alpine:latest", "box_options": {}, "memory_checkpoint": {"memory_size_bytes": 4096, "engine": "native", "platform": "linux-x86_64-kvm", "container_id": "container", "state_checksum": "sha256:state", "state_size_bytes": 256, "memory_checksum": "sparse-sha256:memory", "guest_rootfs_checksum": "sha256:guest", "outbound_disabled": false}, "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                false,
            ),
            (
                serde_json::json!({"format": "full", "format_version": 1, "image": "alpine:latest", "box_options": {}, "memory_checkpoint": {"memory_size_bytes": 4096, "engine": "native", "platform": "linux-x86_64-kvm", "container_id": "container", "state_checksum": "sha256:state", "state_size_bytes": 256, "memory_checksum": "sparse-sha256:memory", "guest_rootfs_checksum": "sha256:guest", "outbound_disabled": false}, "container_disk_checksum": "sha256:disk", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
        ] {
            build_zstd_tar_archive(
                &archive_path,
                &serde_json::to_vec(&json).unwrap(),
                &[(disk_path.as_path(), "disk.qcow2")],
                1,
            )
            .unwrap();
            let err = extract_and_validate(&archive_path, &layout).unwrap_err();
            if expect_unsupported {
                assert!(matches!(err, BoxliteError::Unsupported(_)), "{err:?}");
            } else {
                assert!(matches!(err, BoxliteError::Storage(_)), "{err:?}");
            }
        }
    }

    #[test]
    fn full_checkpoint_import_skips_corrupt_member_after_manifest() {
        use crate::litebox::archive::MANIFEST_FILENAME;
        use crate::runtime::layout::FilesystemLayout;

        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let archive_path = dir.path().join("checkpoint.boxlite");

        for (manifest_json, full) in [
            (
                serde_json::json!({"version": 8, "image": "alpine:latest", "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
            (
                serde_json::json!({"version": 7, "image": "alpine:latest", "memory_checkpoint": {"memory_size_bytes": 4096}, "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                true,
            ),
            (
                serde_json::json!({"version": 7, "image": "alpine:latest", "guest_disk_checksum": "", "container_disk_checksum": "", "exported_at": "2026-07-26T00:00:00Z"}),
                false,
            ),
        ] {
            let json = serde_json::to_vec(&manifest_json).unwrap();

            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(json.len() as u64);
            builder
                .append_data(&mut header, MANIFEST_FILENAME, json.as_slice())
                .unwrap();
            // A nonzero but invalid tar header must fail if extraction advances.
            builder.get_mut().extend([0xff; 512]);
            let tar = builder.into_inner().unwrap();
            let compressed = zstd::encode_all(tar.as_slice(), 1).unwrap();

            for archive in [&tar, &compressed] {
                std::fs::write(&archive_path, archive).unwrap();
                let error = extract_and_validate(&archive_path, &layout).unwrap_err();
                if full {
                    assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
                } else {
                    assert!(
                        matches!(&error, BoxliteError::Storage(message)
                            if message.contains("Failed to read archive member")),
                        "{error:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn fractional_cpus_archive_versions_and_legacy_options() {
        use crate::litebox::archive::{build_zstd_tar_archive, disk::MAX_SUPPORTED_VERSION};
        use crate::runtime::layout::FilesystemLayout;
        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let (container_path, archive_path) =
            (dir.path().join("container"), dir.path().join("box.boxlite"));
        std::fs::write(&container_path, b"test disk").unwrap();
        for version in [1, 2, 3, 4, 5, 6, 7, 9] {
            let mut manifest = v3_disk_manifest(BoxOptions {
                cpus: Some(if version == 6 { 1.5 } else { 2.0 }),
                ..Default::default()
            });
            let manifest_bytes = if version <= MAX_SUPPORTED_VERSION {
                manifest.version = version;
                serde_json::to_vec(&manifest).unwrap()
            } else {
                let mut value = serde_json::to_value(&manifest).unwrap();
                value["version"] = serde_json::json!(version);
                serde_json::to_vec(&value).unwrap()
            };
            build_zstd_tar_archive(
                &archive_path,
                &manifest_bytes,
                &[(container_path.as_path(), "disk.qcow2")],
                1,
            )
            .unwrap();
            let result = extract_and_validate(&archive_path, &layout);
            if version > MAX_SUPPORTED_VERSION {
                let error = result.unwrap_err();
                assert!(matches!(error, BoxliteError::Storage(_)));
                assert!(error.to_string().contains(&format!("version {version}")));
            } else {
                let ImportedManifest::Disk(parsed) = result.unwrap().0 else {
                    panic!("expected disk manifest");
                };
                assert_eq!(
                    parsed.box_options.unwrap().cpus,
                    manifest.box_options.unwrap().cpus
                );
            }
        }
        let mut value = serde_json::to_value(v3_disk_manifest(BoxOptions::default())).unwrap();
        for field in ["cpu_limit", "cpu_limit_millicpu"] {
            value["box_options"][field] = serde_json::json!(125);
            let error = serde_json::from_value::<ArchiveManifest>(value.clone()).unwrap_err();
            assert!(error.to_string().contains(field));
            value["box_options"][field] = serde_json::Value::Null;
            serde_json::from_value::<ArchiveManifest>(value.clone()).unwrap();
        }
    }
}

#[cfg(test)]
mod required_import_safety_tests {
    use super::*;
    use crate::runtime::options::BoxliteOptions;

    #[tokio::test]
    async fn required_headers_import_preserves_archive_and_store() {
        for extra in [
            ",\"headers\":{\"Host\":\"{value}\"}",
            "",
            ",\"headers\":null",
            ",\"headers\":{}",
            ",\"headers\":{\"X-Key\":\"{value}\"}",
        ] {
            for untrusted in [false, true] {
                let home = tempfile::tempdir().unwrap();
                let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
                    home_dir: home.path().join("runtime"),
                    ..Default::default()
                })
                .unwrap();
                let disk = home.path().join("disk.qcow2");
                crate::disk::qcow2::write_test_qcow2(&disk, None);
                let secret = serde_json::from_str(&format!(r#"{{"name":"x","hosts":["api.test.com"],"placeholder":"dummy","value":"token"{extra}}}"#)).unwrap();
                let mut manifest = super::tests::v3_disk_manifest(BoxOptions {
                    secrets: vec![secret],
                    ..Default::default()
                });
                manifest.container_disk_checksum =
                    crate::litebox::archive::sha256_file(&disk).unwrap();
                manifest.exported_at = "2026-11-10T00:00:00Z".into();
                let path = home.path().join("saved.boxlite");
                crate::litebox::archive::build_zstd_tar_archive(
                    &path,
                    &serde_json::to_vec(&manifest).unwrap(),
                    &[(disk.as_path(), "disk.qcow2")],
                    1,
                )
                .unwrap();
                let before = std::fs::read(&path).unwrap();
                let sentinel = runtime.layout.boxes_dir().join("keep");
                std::fs::create_dir_all(&sentinel).unwrap();
                std::fs::write(sentinel.join("data"), "original").unwrap();
                let archive = if untrusted {
                    BoxArchive::from_untrusted_upload(&path)
                } else {
                    BoxArchive::new(&path)
                };
                let result = import_box(&runtime, archive, None).await;
                if extra.contains("X-Key") {
                    let imported = result.expect("valid headers must remain importable");
                    let (config, _) = runtime
                        .box_manager
                        .box_by_id(imported.id())
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        serde_json::to_value(config.options).unwrap()["secrets"][0]["headers"]["X-Key"],
                        "{value}"
                    );
                    assert_eq!(std::fs::read(&path).unwrap(), before);
                    assert_eq!(
                        std::fs::read_to_string(sentinel.join("data")).unwrap(),
                        "original"
                    );
                    assert_eq!(
                        std::fs::read_dir(runtime.layout.temp_dir())
                            .unwrap()
                            .count(),
                        0
                    );
                    continue;
                }
                assert!(result.is_err(), "import accepted headers {extra:?}");
                let message = result.err().unwrap().to_string();
                assert!(
                    message.contains(if extra.contains("Host") {
                        "header cannot be"
                    } else {
                        "secret \"x\" has no headers; recreate the box with headers"
                    }),
                    "{message}"
                );
                assert!(runtime.list_info().await.unwrap().is_empty());
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert_eq!(
                    std::fs::read_to_string(sentinel.join("data")).unwrap(),
                    "original"
                );
                assert_eq!(
                    std::fs::read_dir(runtime.layout.boxes_dir())
                        .unwrap()
                        .count(),
                    1
                );
                assert_eq!(
                    std::fs::read_dir(runtime.layout.temp_dir())
                        .unwrap()
                        .count(),
                    0
                );
            }
        }
    }

    #[tokio::test]
    async fn trusted_import_rejects_missing_canonical_volume_without_leaking_box() {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let disk = home.path().join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, None);
        let missing_id = uuid::Uuid::new_v4().to_string();
        let mut manifest = super::tests::v3_disk_manifest(BoxOptions {
            mounts: vec![crate::runtime::options::MountSpec::volume_mount(
                &missing_id,
                "/workspace",
            )],
            ..Default::default()
        });
        manifest.version = crate::litebox::archive::disk::MANAGED_MOUNTS_ARCHIVE_VERSION;
        manifest.container_disk_checksum = crate::litebox::archive::sha256_file(&disk).unwrap();
        let path = home.path().join("saved.boxlite");
        crate::litebox::archive::build_zstd_tar_archive(
            &path,
            &serde_json::to_vec(&manifest).unwrap(),
            &[(disk.as_path(), "disk.qcow2")],
            1,
        )
        .unwrap();

        let error = import_box(&runtime, BoxArchive::new(&path), None)
            .await
            .err()
            .expect("an archive must not acquire a missing canonical volume");
        assert!(matches!(error, BoxliteError::NotFound(_)), "{error:?}");
        assert!(error.to_string().contains(&missing_id));
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.boxes_dir())
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(runtime.layout.temp_dir())
                .unwrap()
                .count(),
            0
        );
    }
}

#[cfg(test)]
#[path = "tests/import_checkpoint.rs"]
mod import_checkpoint_tests;
