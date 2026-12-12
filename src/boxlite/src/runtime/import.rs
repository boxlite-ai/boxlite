//! Box import from `.boxlite` archives.

use std::path::Path;
use std::sync::Arc;

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::disk::constants::filenames as disk_filenames;
use crate::litebox::LiteBox;
use crate::litebox::archive::{
    ArchiveManifest, MANAGED_MOUNTS_ARCHIVE_VERSION, OUTBOUND_POLICY_ARCHIVE_VERSION,
    PUBLISHED_PORTS_ARCHIVE_VERSION, PortableOutboundPolicy, archive_version_for_options,
    checkpoint_image_pin, extract_archive_with_manifest, move_file, sha256_file,
    validate_archive_without_extraction,
};
use crate::litebox::box_impl::outbound::CompleteOutboundControl;
use crate::runtime::advanced_options::SecurityOptions;
use crate::runtime::options::{
    ArchiveImportPolicy, BoxArchive, BoxOptions, NetworkSpec, RootfsSpec, normalize_legacy_ports,
};
use crate::runtime::rt_impl::{ProvisionedResources, RuntimeImpl};
use crate::runtime::types::BoxStatus;

/// Import a box from a `.boxlite` archive.
///
/// Creates a new box with a new ID from archived disk images and
/// configuration. The imported box starts in `Stopped` state.
pub(crate) async fn import_box(
    runtime: &Arc<RuntimeImpl>,
    archive: BoxArchive,
    name: Option<String>,
) -> BoxliteResult<LiteBox> {
    let t0 = std::time::Instant::now();
    let archive_path = archive.path().to_path_buf();
    if !archive_path.exists() {
        return Err(BoxliteError::NotFound(format!(
            "Archive not found: {}",
            archive_path.display()
        )));
    }

    // Phase 1: Extract and validate archive (blocking I/O).
    let layout = runtime.layout.clone();
    let (manifest, temp_dir, archived_policy) =
        tokio::task::spawn_blocking(move || extract_and_validate(&archive_path, &layout))
            .await
            .map_err(|e| {
                BoxliteError::Internal(format!("Import extraction task panicked: {}", e))
            })??;

    let mut options = options_from_manifest(&manifest, archive.import_policy())?;
    if archive.managed_checkpoint().is_some() && archived_policy.is_none() {
        return Err(BoxliteError::Unsupported(
            "managed checkpoint requires a complete outbound archive".into(),
        ));
    }
    let outbound = if let Some(policy) = archived_policy {
        if !matches!(&options.network, NetworkSpec::Enabled { allow_net } if allow_net.is_empty()) {
            return Err(BoxliteError::InvalidArgument(
                "complete policy archives require a NIC and empty legacy allow rules".into(),
            ));
        }
        let committed = match archive.import_policy() {
            ArchiveImportPolicy::Trusted => policy.prepare_local().await?,
            ArchiveImportPolicy::UntrustedRemote => {
                return Err(rejected_upload("complete outbound policy"));
            }
            ArchiveImportPolicy::LegacyOnly => {
                return Err(BoxliteError::Unsupported(
                    "legacy archive transport does not support complete outbound policy".into(),
                ));
            }
            ArchiveImportPolicy::Managed => {
                let proof = archive.managed_checkpoint().ok_or_else(|| {
                    BoxliteError::Internal("missing managed checkpoint import proof".into())
                })?;
                apply_managed_checkpoint(&manifest, &policy, &mut options, proof).await?
            }
        };
        Some(CompleteOutboundControl {
            committed,
            pending: None,
        })
    } else {
        None
    };

    // Phase 2: Validate disks and install into a staging directory (blocking I/O).
    // The staging dir lives inside temp_dir; provision_box will rename it.
    let staging_dir = temp_dir.path().join("staging");
    let temp_path = temp_dir.path().to_path_buf();
    let staging_clone = staging_dir.clone();
    tokio::task::spawn_blocking(move || install_disks(&temp_path, &staging_clone))
        .await
        .map_err(|e| BoxliteError::Internal(format!("Import install task panicked: {}", e)))??;

    let litebox = runtime
        // An archive carries the box's options but not what its image resolved
        // to, so an imported box has no record until one is rebuilt.
        .provision_box(
            staging_dir,
            name,
            options,
            BoxStatus::Stopped,
            None,
            ProvisionedResources {
                outbound,
                clone_dependency: None,
            },
        )
        .await?;

    tracing::info!(
        box_id = %litebox.id(),
        elapsed_ms = t0.elapsed().as_millis() as u64,
        "Imported box from archive"
    );

    Ok(litebox)
}

async fn apply_managed_checkpoint(
    manifest: &ArchiveManifest,
    archived_policy: &PortableOutboundPolicy,
    options: &mut BoxOptions,
    proof: &crate::ManagedCheckpointImport,
) -> BoxliteResult<crate::net::CompleteOutboundSnapshot> {
    let snapshot = &proof.snapshot;
    if archived_policy.policy != snapshot.policy
        || archived_policy.admission != snapshot.admission
        || snapshot.revision == crate::net::OutboundRevision::initial()
    {
        return Err(BoxliteError::InvalidState(
            "checkpoint outbound policy differs from the owned target snapshot".into(),
        ));
    }
    let pin = checkpoint_image_pin(&proof.pinned_image)?;
    let RootfsSpec::Image(image) = &options.rootfs else {
        return Err(BoxliteError::InvalidState(
            "checkpoint has no OCI image".into(),
        ));
    };
    if checkpoint_image_pin(&manifest.image)? != pin || checkpoint_image_pin(image)? != pin {
        return Err(BoxliteError::InvalidState(
            "checkpoint image differs from its captured image pin".into(),
        ));
    }
    const PLATFORM_KEYS: [&str; 6] = [
        "BOXLITE_BOX_ID",
        "BOXLITE_ORGANIZATION_ID",
        "BOXLITE_REGION_ID",
        "BOXLITE_OTEL_ENDPOINT",
        "BOXLITE_TRACEPARENT",
        "BOXLITE_TRACESTATE",
    ];
    if !proof
        .platform_env
        .get("BOXLITE_BOX_ID")
        .is_some_and(|id| !id.is_empty())
        || proof
            .platform_env
            .iter()
            .any(|(key, value)| !PLATFORM_KEYS.contains(&key.as_str()) || value.contains('\0'))
    {
        return Err(BoxliteError::InvalidArgument(
            "invalid checkpoint target environment".into(),
        ));
    }
    options
        .env
        .retain(|(key, _)| !PLATFORM_KEYS.contains(&key.as_str()));
    options.env.extend(
        proof
            .platform_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    options.rootfs = RootfsSpec::Image(proof.pinned_image.clone());
    snapshot.validate_installed()?;
    if crate::net::gvproxy::CloudScope::from_host()?.is_none()
        || (snapshot.ipv6.is_some() && !crate::net::gvproxy::CloudScope::qualifies_ipv6()?)
    {
        return Err(BoxliteError::Unsupported(
            "checkpoint restore requires a qualified Cloud outbound backend".into(),
        ));
    }
    crate::vmm::controller::probe_outbound_capabilities()
        .await?
        .require(snapshot.requirements())?;
    Ok(snapshot.clone())
}

/// Read the persisted configuration, falling back to the v1/v2 image field.
///
/// An archive is untrusted input, so its options are validated here rather
/// than after disks have been installed and box metadata persisted.
fn options_from_manifest(
    manifest: &ArchiveManifest,
    policy: ArchiveImportPolicy,
) -> BoxliteResult<BoxOptions> {
    let mut options = manifest.box_options.clone().unwrap_or_else(|| BoxOptions {
        rootfs: RootfsSpec::Image(manifest.image.clone()),
        ..Default::default()
    });
    if let crate::runtime::options::NetworkSpec::Enabled { allow_net } = &options.network
        && allow_net
            .iter()
            .any(|rule| crate::net::outbound_rule_has_port(rule))
    {
        return Err(BoxliteError::Unsupported(
            "archive contains an outbound rule requiring complete policy".into(),
        ));
    }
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
    options.validate_secret_headers()?;
    options.sanitize().map_err(|error| {
        BoxliteError::InvalidArgument(format!("invalid archive box_options: {error}"))
    })?;
    if policy != ArchiveImportPolicy::UntrustedRemote {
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
    if options.advanced.engine.is_some() {
        return Err(rejected_upload("engine selection"));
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

/// Inspect archive fields before configuration deserializers can collapse them.
struct ArchiveJson(Value);

impl<'de> serde::Deserialize<'de> for ArchiveJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ArchiveVisitor;

        impl<'de> Visitor<'de> for ArchiveVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("JSON with unique object fields")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
                let mut fields = serde_json::Map::new();
                while let Some(key) = input.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(de::Error::custom(format!("duplicate field `{key}`")));
                    }
                    fields.insert(key, input.next_value::<ArchiveJson>()?.0);
                }
                Ok(Value::Object(fields))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(ArchiveJson(value)) = input.next_element()? {
                    entries.push(value);
                }
                Ok(Value::Array(entries))
            }

            fn visit_str<E>(self, value: &str) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }
        }

        deserializer.deserialize_any(ArchiveVisitor).map(Self)
    }
}

/// Extract archive, parse manifest, verify checksums.
fn extract_and_validate(
    archive_path: &Path,
    layout: &crate::runtime::layout::FilesystemLayout,
) -> BoxliteResult<(
    ArchiveManifest,
    tempfile::TempDir,
    Option<PortableOutboundPolicy>,
)> {
    let mut outbound_policy = None;
    let (manifest, temp_dir) =
        extract_archive_with_manifest(archive_path, &layout.temp_dir(), |manifest, json| {
            outbound_policy = validate_disk_only_manifest(manifest, json)?;
            Ok(())
        })?;

    let extracted_container = temp_dir.path().join(disk_filenames::CONTAINER_DISK);
    if !extracted_container.exists() {
        return Err(BoxliteError::Storage(format!(
            "Invalid archive: {} not found",
            disk_filenames::CONTAINER_DISK
        )));
    }

    if !manifest.container_disk_checksum.is_empty() {
        let actual = sha256_file(&extracted_container)?;
        if actual != manifest.container_disk_checksum {
            return Err(BoxliteError::Storage(format!(
                "Container disk checksum mismatch: expected {}, got {}",
                manifest.container_disk_checksum, actual
            )));
        }
    }

    Ok((manifest, temp_dir, outbound_policy))
}

pub(crate) fn validate_legacy_archive_manifest(archive_path: &Path) -> BoxliteResult<()> {
    validate_archive_without_extraction(archive_path, |manifest, json| {
        if validate_disk_only_manifest(manifest, json)?.is_some() {
            return Err(BoxliteError::Unsupported(
                "legacy archive transport does not support complete outbound policy".into(),
            ));
        }
        options_from_manifest(manifest, ArchiveImportPolicy::LegacyOnly)?;
        Ok(())
    })
}

fn validate_disk_only_manifest(
    manifest: &ArchiveManifest,
    json: &str,
) -> BoxliteResult<Option<PortableOutboundPolicy>> {
    manifest.validate_disk_version()?;
    let ArchiveJson(raw_manifest) = serde_json::from_str(json)
        .map_err(|e| BoxliteError::Storage(format!("Invalid manifest: {e}")))?;
    let has_portable_policy = raw_manifest.get("outbound_policy").is_some();
    let declared_version = raw_manifest.get("version").and_then(Value::as_u64);
    if (has_portable_policy
        && declared_version != Some(OUTBOUND_POLICY_ARCHIVE_VERSION.into())
        && declared_version != Some(MANAGED_MOUNTS_ARCHIVE_VERSION.into()))
        || [
            "/outbound_v1",
            "/box_options/outbound_policy",
            "/box_options/network/outbound_v1",
            "/box_options/network/deny_net",
            "/box_options/network/Enabled/deny_net",
            "/box_options/network/outbound/deny_net",
        ]
        .iter()
        .any(|path| raw_manifest.pointer(path).is_some())
    {
        return Err(BoxliteError::Unsupported(
            "archive contains complete outbound policy".into(),
        ));
    }
    if manifest.version == MANAGED_MOUNTS_ARCHIVE_VERSION
        && !has_portable_policy
        && !manifest.box_options.as_ref().is_some_and(|options| {
            archive_version_for_options(options) == MANAGED_MOUNTS_ARCHIVE_VERSION
        })
    {
        return Err(BoxliteError::Storage(
            "archive version 7 requires mount options or an outbound policy".into(),
        ));
    }
    let outbound_policy =
        if has_portable_policy || manifest.version == OUTBOUND_POLICY_ARCHIVE_VERSION {
            let Some(policy) = raw_manifest
                .get("outbound_policy")
                .filter(|value| !value.is_null())
            else {
                return Err(BoxliteError::Storage(format!(
                    "archive version {} requires policy",
                    manifest.version
                )));
            };
            if manifest.box_options.is_none() || manifest.container_disk_checksum.is_empty() {
                return Err(BoxliteError::Storage(format!(
                    "archive version {} requires options and disk checksum",
                    manifest.version
                )));
            }
            Some(serde_json::from_value(policy.clone()).map_err(|e| {
                BoxliteError::Storage(format!("Invalid archived outbound policy: {e}"))
            })?)
        } else {
            None
        };

    Ok(outbound_policy)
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
    use crate::litebox::archive::{MANIFEST_FILENAME, MEMORY_CHECKPOINT_ARCHIVE_VERSION};
    use tempfile::TempDir;

    fn v3_manifest(options: BoxOptions) -> ArchiveManifest {
        ArchiveManifest {
            version: 3,
            box_name: None,
            image: "alpine:latest".to_string(),
            box_options: Some(options),
            memory_checkpoint: None,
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

        let mut legacy = v3_manifest(options.clone());
        legacy.version = PUBLISHED_PORTS_ARCHIVE_VERSION - 1;
        let rewritten = options_from_manifest(&legacy, ArchiveImportPolicy::Trusted).unwrap();
        assert_eq!(
            rewritten.ports[0].host_ip, None,
            "a pre-publication archive never meant its bind IP"
        );

        let mut current = v3_manifest(options.clone());
        current.version = PUBLISHED_PORTS_ARCHIVE_VERSION;
        let preserved = options_from_manifest(&current, ArchiveImportPolicy::Trusted).unwrap();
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
    fn untrusted_import_rejects_engine_selection() {
        let mut advanced = crate::runtime::advanced_options::AdvancedBoxOptions::default();
        advanced.engine = Some(crate::vmm::VmmKind::Native);
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error =
            options_from_manifest(&v3_manifest(options), ArchiveImportPolicy::UntrustedRemote)
                .unwrap_err();

        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        assert!(error.to_string().contains("engine selection"));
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
            memory_checkpoint: None,
            guest_disk_checksum: String::new(),
            container_disk_checksum: String::new(),
            exported_at: "2026-01-01T00:00:00Z".into(),
        };

        let error = options_from_manifest(&manifest, ArchiveImportPolicy::Trusted)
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
    fn archive_policy_is_checked_before_creating_the_extraction_directory() {
        use crate::litebox::archive::{ArchiveManifestWithPolicy, build_zstd_tar_archive};
        use crate::net::{CompleteOutboundPolicy, OutboundAdmission, OutboundRevision};
        use crate::runtime::layout::FilesystemLayout;

        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().to_owned(), Default::default());
        std::fs::write(layout.temp_dir(), b"not a directory").unwrap();
        let disk_path = dir.path().join("disk");
        let manifest_path = dir.path().join(MANIFEST_FILENAME);
        let archive_path = dir.path().join("policy.boxlite");
        std::fs::write(&disk_path, b"disk").unwrap();
        let mut manifest = v3_manifest(BoxOptions::default());
        manifest.version = OUTBOUND_POLICY_ARCHIVE_VERSION;
        manifest.container_disk_checksum = sha256_file(&disk_path).unwrap();
        let policy = PortableOutboundPolicy::from(
            CompleteOutboundPolicy::default()
                .prepare(OutboundAdmission::ExtendedIpv4, OutboundRevision::initial())
                .unwrap(),
        );
        let valid = serde_json::to_value(ArchiveManifestWithPolicy {
            manifest: &manifest,
            outbound_policy: Some(&policy),
        })
        .unwrap();
        let check = |json: &str| {
            std::fs::write(&manifest_path, json).unwrap();
            build_zstd_tar_archive(&archive_path, &manifest_path, &disk_path, 1).unwrap();
            extract_and_validate(&archive_path, &layout).unwrap_err()
        };
        let duplicate = valid
            .to_string()
            .replacen('{', r#"{"outbound_policy":null,"#, 1);
        assert!(matches!(
            check(&duplicate),
            BoxliteError::Storage(s) if s.contains("duplicate field `outbound_policy`")
        ));
        let mut misplaced = valid.clone();
        misplaced["box_options"]["outbound_policy"] = misplaced["outbound_policy"].take();
        assert!(matches!(
            check(&misplaced.to_string()),
            BoxliteError::Unsupported(s) if s.contains("complete outbound policy")
        ));
        assert!(matches!(
            check(&serde_json::to_string(&manifest).unwrap()),
            BoxliteError::Storage(s) if s.contains("version 9 requires policy")
        ));
        manifest.version = MEMORY_CHECKPOINT_ARCHIVE_VERSION;
        assert!(matches!(
            check(&serde_json::to_string(&manifest).unwrap()),
            BoxliteError::Unsupported(s) if s.contains("memory checkpoint")
        ));
        assert!(matches!(
            check(&valid.to_string()),
            BoxliteError::Storage(s) if s.contains("Failed to create temp directory")
        ));

        let writable = FilesystemLayout::new(dir.path().join("import"), Default::default());
        std::fs::create_dir_all(writable.temp_dir()).unwrap();
        std::fs::write(&manifest_path, valid.to_string()).unwrap();
        std::fs::write(&disk_path, b"corrupt disk").unwrap();
        build_zstd_tar_archive(&archive_path, &manifest_path, &disk_path, 1).unwrap();
        let error = extract_and_validate(&archive_path, &writable).unwrap_err();
        assert!(matches!(
            error,
            BoxliteError::Storage(s) if s.contains("Container disk checksum mismatch")
        ));
        assert_eq!(std::fs::read_dir(writable.temp_dir()).unwrap().count(), 0);
    }

    #[test]
    fn legacy_archive_preflight_rejects_duplicate_manifest_alias() {
        let dir = TempDir::new().unwrap();
        let archive_path = dir.path().join("duplicate.boxlite");
        let extract_dir = dir.path().join("extracted");
        std::fs::create_dir(&extract_dir).unwrap();
        let manifest = serde_json::to_vec(&v3_manifest(BoxOptions::default())).unwrap();
        let mut archive = tar::Builder::new(std::fs::File::create(&archive_path).unwrap());

        for name in ["manifest.json", "/manifest.json"] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(manifest.len() as u64);
            header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            archive.append(&header, manifest.as_slice()).unwrap();
        }
        archive.finish().unwrap();

        let extracted = extract_archive_with_manifest(&archive_path, &extract_dir, |_, _| Ok(()));
        assert!(
            matches!(extracted, Err(BoxliteError::Storage(ref message)) if message.contains("duplicate manifest.json")),
            "fixture must contain two entries that unpack to the same manifest: {extracted:?}"
        );
        let checked = validate_legacy_archive_manifest(&archive_path);
        assert!(
            matches!(checked, Err(BoxliteError::Storage(ref message)) if message.contains("duplicate manifest.json")),
            "legacy archive preflight accepted two entries for the same manifest: {checked:?}"
        );
    }

    #[test]
    fn full_checkpoint_archives_are_unsupported() {
        use crate::litebox::archive::{MemoryCheckpointMetadata, build_zstd_tar_archive};
        use crate::runtime::layout::FilesystemLayout;

        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let manifest_path = dir.path().join(MANIFEST_FILENAME);
        let disk_path = dir.path().join("disk");
        let archive_path = dir.path().join("checkpoint.boxlite");
        std::fs::write(&disk_path, b"test disk").unwrap();
        let metadata = MemoryCheckpointMetadata {
            memory_size_bytes: 4096,
            engine: "libkrun".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            vmstate_checksum: "sparse-sha256:vmstate".into(),
            vmstate_size_bytes: 4096,
            guest_rootfs_checksum: "sha256:guest".into(),
            outbound_disabled: false,
        };
        for (version, memory_checkpoint) in
            [(8, Some(metadata.clone())), (8, None), (7, Some(metadata))]
        {
            let mut manifest = v3_manifest(BoxOptions::default());
            manifest.version = version;
            manifest.memory_checkpoint = memory_checkpoint;
            std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            build_zstd_tar_archive(&archive_path, &manifest_path, &disk_path, 1).unwrap();
            let error = extract_and_validate(&archive_path, &layout).unwrap_err();
            assert!(matches!(error, BoxliteError::Unsupported(_)), "{error:?}");
        }
    }

    #[test]
    fn full_checkpoint_import_skips_corrupt_member_after_manifest() {
        use crate::litebox::archive::MemoryCheckpointMetadata;
        use crate::runtime::layout::FilesystemLayout;

        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let archive_path = dir.path().join("checkpoint.boxlite");

        let metadata = MemoryCheckpointMetadata {
            memory_size_bytes: 4096,
            engine: "libkrun".into(),
            platform: "linux-x86_64-kvm".into(),
            container_id: "container".into(),
            vmstate_checksum: "sparse-sha256:vmstate".into(),
            vmstate_size_bytes: 4096,
            guest_rootfs_checksum: "sha256:guest".into(),
            outbound_disabled: false,
        };
        for (version, memory_checkpoint, full) in [
            (MEMORY_CHECKPOINT_ARCHIVE_VERSION, None, true),
            (7, Some(metadata), true),
            (MANAGED_MOUNTS_ARCHIVE_VERSION, None, false),
        ] {
            let mut options = BoxOptions::default();
            if !full {
                options
                    .mounts
                    .push(crate::runtime::options::MountSpec::volume_mount(
                        "checkpoint-data",
                        "/data",
                    ));
            }
            let mut manifest = v3_manifest(options);
            manifest.version = version;
            manifest.memory_checkpoint = memory_checkpoint;
            let json = serde_json::to_vec(&manifest).unwrap();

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
        use crate::litebox::archive::build_zstd_tar_archive;
        use crate::runtime::layout::FilesystemLayout;
        let dir = TempDir::new().unwrap();
        let layout = FilesystemLayout::new(dir.path().join("home"), Default::default());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        let container_path = dir.path().join("container");
        std::fs::write(&container_path, b"test disk").unwrap();
        let manifest_path = dir.path().join(MANIFEST_FILENAME);
        let archive_path = dir.path().join("box.boxlite");
        for version in [1, 2, 3, 4, 5, 6, 10] {
            let mut manifest = v3_manifest(BoxOptions {
                cpus: Some(if version == 6 { 1.5 } else { 2.0 }),
                ..Default::default()
            });
            manifest.version = version;
            std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            build_zstd_tar_archive(&archive_path, &manifest_path, &container_path, 1).unwrap();
            let result = extract_and_validate(&archive_path, &layout);
            if version > crate::litebox::archive::MAX_SUPPORTED_VERSION {
                let error = result.unwrap_err();
                assert!(matches!(error, BoxliteError::Storage(_)));
                assert!(error.to_string().contains(&format!("version {version}")));
            } else {
                assert_eq!(
                    result.unwrap().0.box_options.unwrap().cpus,
                    manifest.box_options.unwrap().cpus
                );
            }
        }
        let mut value = serde_json::to_value(v3_manifest(BoxOptions::default())).unwrap();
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
    async fn outbound_import_refuses_complete_policy_before_provisioning() {
        let home = tempfile::tempdir().unwrap();
        let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home.path().join("runtime"),
            ..Default::default()
        })
        .unwrap();
        let disk = home.path().join("disk.qcow2");
        crate::disk::qcow2::write_test_qcow2(&disk, None);
        let manifest = ArchiveManifest {
            version: 3,
            box_name: None,
            image: "alpine:latest".into(),
            box_options: Some(BoxOptions::default()),
            guest_disk_checksum: String::new(),
            container_disk_checksum: sha256_file(&disk).unwrap(),
            exported_at: "2026-11-19T00:00:00Z".into(),
            memory_checkpoint: None,
        };
        let manifest_path = home.path().join("manifest.json");
        let archive_path = home.path().join("policy.boxlite");
        let mut marked = serde_json::to_value(&manifest).unwrap();
        marked["box_options"]["outbound_policy"] =
            serde_json::json!({"mode":"enabled","allow_net":[],"deny_net":[]});
        std::fs::write(&manifest_path, serde_json::to_vec(&marked).unwrap()).unwrap();
        crate::litebox::archive::build_zstd_tar_archive(&archive_path, &manifest_path, &disk, 1)
            .unwrap();
        let result = import_box(
            &runtime,
            BoxArchive::new(&archive_path),
            Some("protected".into()),
        )
        .await;
        assert!(matches!(result, Err(BoxliteError::Unsupported(_))));
        assert!(runtime.list_info().await.unwrap().is_empty());
        assert_eq!(
            std::fs::read_dir(runtime.layout.boxes_dir())
                .unwrap()
                .count(),
            0
        );

        let original = serde_json::to_string(&manifest).unwrap();
        let network =
            serde_json::to_string(&manifest.box_options.as_ref().unwrap().network).unwrap();
        let network_member = format!(r#""network":{network}"#);
        assert!(original.contains(&network_member));
        let nested_duplicate = original.replacen(
            &network_member,
            &format!("{network_member},{network_member}"),
            1,
        );
        let root_duplicate = format!(r#"{{"version":2,{}"#, original.strip_prefix('{').unwrap());
        for (field, duplicate) in [("version", root_duplicate), ("network", nested_duplicate)] {
            std::fs::write(&manifest_path, duplicate).unwrap();
            crate::litebox::archive::build_zstd_tar_archive(
                &archive_path,
                &manifest_path,
                &disk,
                1,
            )
            .unwrap();
            let rejected = runtime
                .import_box(BoxArchive::new(&archive_path), Some("duplicate".into()))
                .await
                .err();
            assert!(
                matches!(&rejected, Some(BoxliteError::Storage(reason)) if reason.contains(&format!("duplicate field `{field}`"))),
                "unexpected result for repeated {field}: {rejected:?}"
            );
            assert!(runtime.list_info().await.unwrap().is_empty());
            assert_eq!(
                std::fs::read_dir(runtime.layout.boxes_dir())
                    .unwrap()
                    .count(),
                0
            );
        }

        std::fs::write(&manifest_path, original).unwrap();
        crate::litebox::archive::build_zstd_tar_archive(&archive_path, &manifest_path, &disk, 1)
            .unwrap();
        let imported = import_box(
            &runtime,
            BoxArchive::new(archive_path),
            Some("legacy".into()),
        )
        .await
        .unwrap();
        assert_eq!(imported.name(), Some("legacy"));
    }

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
                let manifest = ArchiveManifest {
                    version: 3,
                    box_name: None,
                    image: "alpine:latest".into(),
                    box_options: Some(BoxOptions {
                        secrets: vec![secret],
                        ..Default::default()
                    }),
                    memory_checkpoint: None,
                    guest_disk_checksum: String::new(),
                    container_disk_checksum: sha256_file(&disk).unwrap(),
                    exported_at: "2026-11-10T00:00:00Z".into(),
                };
                let manifest_path = home.path().join("manifest.json");
                std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
                let path = home.path().join("saved.boxlite");
                crate::litebox::archive::build_zstd_tar_archive(&path, &manifest_path, &disk, 1)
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
        let manifest = ArchiveManifest {
            version: crate::litebox::archive::MANAGED_MOUNTS_ARCHIVE_VERSION,
            box_name: None,
            image: "alpine:latest".into(),
            box_options: Some(BoxOptions {
                mounts: vec![crate::runtime::options::MountSpec::volume_mount(
                    &missing_id,
                    "/workspace",
                )],
                ..Default::default()
            }),
            memory_checkpoint: None,
            guest_disk_checksum: String::new(),
            container_disk_checksum: sha256_file(&disk).unwrap(),
            exported_at: "2026-11-15T00:00:00Z".into(),
        };
        let manifest_path = home.path().join("manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let path = home.path().join("saved.boxlite");
        crate::litebox::archive::build_zstd_tar_archive(&path, &manifest_path, &disk, 1).unwrap();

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
