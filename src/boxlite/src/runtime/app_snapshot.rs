//! Pre-configured application snapshot settings and matching rules.

use crate::images::ReferenceIter;
use crate::runtime::advanced_options::SecurityOptions;
use crate::runtime::constants::vm_defaults;
use crate::runtime::cpu_count::CpuCount;
use crate::runtime::layout::FilesystemLayout;
use crate::runtime::options::{BoxOptions, NetworkSpec, RootfsSpec};
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Default timeout in seconds for profile `warmup_cmd` execution during preparation.
pub const DEFAULT_WARMUP_TIMEOUT_SECS: u64 = 60;

/// Options for explicit application snapshot template preparation.
#[derive(Debug, Clone, Default)]
pub struct PrepareAppSnapshotsOptions {
    /// Optional path to a custom ELF guest kernel image used for builder boxes.
    pub kernel: Option<PathBuf>,
    /// Security configuration applied to temporary builder boxes.
    pub security: SecurityOptions,
}

impl PrepareAppSnapshotsOptions {
    /// Set the custom ELF guest kernel path used for builder boxes.
    pub fn with_kernel(mut self, kernel: impl Into<PathBuf>) -> Self {
        self.kernel = Some(kernel.into());
        self
    }

    /// Set the security options applied to builder boxes.
    pub fn with_security(mut self, security: SecurityOptions) -> Self {
        self.security = security;
        self
    }
}

/// Summary of a prepared or reused application snapshot template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedAppSnapshot {
    /// Configured profile image reference.
    pub image: String,
    /// Deterministic template key (`app-v1-<sha256[..32]>`).
    pub key: String,
    /// Directory containing the published template files.
    pub template_dir: PathBuf,
    /// `true` when an existing valid template was reused without launching a builder box.
    pub reused: bool,
}

/// Runtime pre-configuration controlling automatic application snapshot reuse.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSnapshotConfig {
    /// Enable automatic restore from prepared templates for boxes matching [`Self::profiles`].
    ///
    /// Regular box starts perform read-only cache hits; templates are built via
    /// `prepare_app_snapshots*()`.
    #[serde(default)]
    pub enabled: bool,
    /// Optional absolute directory storing published application snapshot templates.
    ///
    /// Defaults to `<home_dir>/app-snapshots` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Allowlist of image and resource profiles eligible for application snapshots.
    #[serde(default)]
    pub profiles: Vec<AppSnapshotProfile>,
}

/// Match rule binding a fixed image and resource specification to an application snapshot template.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSnapshotProfile {
    /// Image reference to match (trimmed exact string or normalized OCI reference).
    pub image: String,
    /// Required CPU core count matched against effective CPUs at millicpu precision.
    #[serde(serialize_with = "crate::runtime::cpu_count::serialize")]
    pub cpus: f64,
    /// Required memory allocation in MiB matched against effective memory.
    pub memory_mib: u32,
    /// Virtual disk capacity in GiB matched strictly (`None` matches only `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_size_gb: Option<u64>,
    /// Exact outbound network enablement match (defaults to `false`).
    #[serde(default)]
    pub network_enabled: bool,
    /// Exact nested virtualization match (defaults to `false`).
    #[serde(default)]
    pub nested_virtualization: bool,
    /// Optional command run inside the builder box before snapshot capture.
    ///
    /// Excluded from box matching, included in template key hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_cmd: Option<Vec<String>>,
    /// Optional timeout in seconds for [`Self::warmup_cmd`] (defaults to
    /// [`DEFAULT_WARMUP_TIMEOUT_SECS`]).
    ///
    /// Excluded from box matching and template key hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warmup_timeout_secs: Option<u64>,
}

impl AppSnapshotProfile {
    /// Effective timeout applied to [`Self::warmup_cmd`].
    pub fn effective_warmup_timeout(&self) -> Duration {
        Duration::from_secs(
            self.warmup_timeout_secs
                .unwrap_or(DEFAULT_WARMUP_TIMEOUT_SECS),
        )
    }
}

impl AppSnapshotConfig {
    /// Validate directory, profile list, and numeric bounds.
    pub fn validate(&self) -> BoxliteResult<()> {
        if let Some(dir) = &self.dir
            && !dir.is_absolute()
        {
            return Err(BoxliteError::Config(format!(
                "app_snapshots.dir must be an absolute path, got: {}",
                dir.display()
            )));
        }

        if self.enabled && self.profiles.is_empty() {
            return Err(BoxliteError::Config(
                "app_snapshots.profiles must not be empty when enabled is true".into(),
            ));
        }

        for (index, profile) in self.profiles.iter().enumerate() {
            if profile.image.trim().is_empty() {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].image must not be empty"
                )));
            }

            CpuCount::new(profile.cpus).map_err(|err| {
                BoxliteError::Config(format!(
                    "invalid app_snapshots.profiles[{index}].cpus: {err}"
                ))
            })?;

            if profile.memory_mib == 0 {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].memory_mib must be greater than 0"
                )));
            }

            if profile.disk_size_gb == Some(0) {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].disk_size_gb must be greater than 0"
                )));
            }

            if let Some(cmd) = &profile.warmup_cmd
                && (cmd.is_empty() || cmd[0].trim().is_empty())
            {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].warmup_cmd must be non-empty with a non-blank command name"
                )));
            }

            if profile.warmup_timeout_secs == Some(0) {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].warmup_timeout_secs must be greater than 0"
                )));
            }
        }

        Ok(())
    }

    /// Reject duplicate profiles sharing the same normalized image and fixed resource spec.
    ///
    /// Guarantees a strict 1:1 mapping between matching boxes and `warmup_cmd`.
    pub fn validate_unique_profiles(&self, image_registries: &[String]) -> BoxliteResult<()> {
        for (index, profile) in self.profiles.iter().enumerate() {
            let cpu = CpuCount::new(profile.cpus).map_err(|err| {
                BoxliteError::Config(format!(
                    "invalid app_snapshots.profiles[{index}].cpus: {err}"
                ))
            })?;
            for (prev_index, prev) in self.profiles[..index].iter().enumerate() {
                let prev_cpu = CpuCount::new(prev.cpus).map_err(|err| {
                    BoxliteError::Config(format!(
                        "invalid app_snapshots.profiles[{prev_index}].cpus: {err}"
                    ))
                })?;
                if cpu == prev_cpu
                    && profile.memory_mib == prev.memory_mib
                    && profile.disk_size_gb == prev.disk_size_gb
                    && profile.network_enabled == prev.network_enabled
                    && profile.nested_virtualization == prev.nested_virtualization
                    && image_matches(&prev.image, &profile.image, image_registries)
                {
                    return Err(BoxliteError::Config(format!(
                        "app_snapshots.profiles[{index}] duplicates profiles[{prev_index}] \
                         (image={}, cpus={}, memory_mib={}, disk_size_gb={:?}, network_enabled={}, nested_virtualization={})",
                        profile.image,
                        profile.cpus,
                        profile.memory_mib,
                        profile.disk_size_gb,
                        profile.network_enabled,
                        profile.nested_virtualization
                    )));
                }
            }
        }
        Ok(())
    }

    /// Resolve and validate the explicit application snapshot configuration.
    ///
    /// Returns the disabled default configuration when `explicit` is `None`.
    pub fn resolve(explicit: Option<AppSnapshotConfig>) -> BoxliteResult<Self> {
        let Some(config) = explicit else {
            return Ok(Self::default());
        };

        config.validate()?;
        Ok(config)
    }

    /// Reject the effective template root directory when it overlaps
    /// `layout.temp_dir()`, `layout.boxes_dir()`, `layout.bases_dir()`, or
    /// `layout.images_dir()`, whether configured explicitly or resolved from
    /// the default `<home_dir>/app-snapshots`.
    ///
    /// Skips layout validation when application snapshots are disabled and no
    /// explicit directory is configured so unrelated homes with a pre-existing
    /// `<home_dir>/app-snapshots` path are unaffected.
    pub fn validate_against_layout(&self, layout: &FilesystemLayout) -> BoxliteResult<()> {
        if !self.enabled && self.dir.is_none() {
            return Ok(());
        }
        let dir = self.template_root(layout);
        let normalized_dir = normalize_path(&dir);
        for (label, forbidden) in [
            ("temp_dir", layout.temp_dir()),
            ("boxes_dir", layout.boxes_dir()),
            ("bases_dir", layout.bases_dir()),
            ("images_dir", layout.images_dir()),
        ] {
            let normalized_forbidden = normalize_path(&forbidden);
            if normalized_dir.starts_with(&normalized_forbidden)
                || normalized_forbidden.starts_with(&normalized_dir)
            {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.dir ({}) must not overlap {label} ({})",
                    dir.display(),
                    forbidden.display()
                )));
            }
        }
        Ok(())
    }

    /// Return the directory where published application snapshot templates live.
    pub fn template_root(&self, layout: &FilesystemLayout) -> PathBuf {
        self.dir
            .clone()
            .unwrap_or_else(|| layout.app_snapshots_dir())
    }

    /// Return `true` when `options` specifies any container-level override
    /// incompatible with reusing a pre-warmed application snapshot template.
    ///
    /// Environment overrides (`options.env`) are injected after restore via
    /// `Container.PostRestore` and therefore do not disqualify template reuse.
    pub(crate) fn has_container_overrides(options: &BoxOptions) -> bool {
        options.cmd.is_some()
            || options.entrypoint.is_some()
            || options.working_dir.is_some()
            || options.user.is_some()
            || options.tty
            || options.advanced.privileged
            || options
                .advanced
                .capabilities()
                .is_some_and(|caps| !caps.is_empty())
    }

    /// Return the configured profile strictly matching `options`, or `None` when
    /// disabled, specifying `max_cpus` or `boot_memory_limit_mib`, carrying
    /// container overrides, non-image-backed, or unmatched.
    pub(crate) fn find_matching_profile<'a>(
        &'a self,
        options: &BoxOptions,
        image_registries: &[String],
    ) -> Option<&'a AppSnapshotProfile> {
        if !self.enabled
            || options.max_cpus.is_some()
            || options.advanced.boot_memory_limit_mib.is_some()
            || Self::has_container_overrides(options)
        {
            return None;
        }

        let RootfsSpec::Image(image_ref) = &options.rootfs else {
            return None;
        };

        self.profiles
            .iter()
            .find(|profile| matches_profile(profile, options, image_ref, image_registries))
    }

    /// Check whether `options` matches a configured profile when enabled.
    ///
    /// `image_registries` lists the configured search registry hosts used for
    /// unqualified image resolution.
    pub fn matches_box(&self, options: &BoxOptions, image_registries: &[String]) -> bool {
        self.find_matching_profile(options, image_registries)
            .is_some()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::collections::VecDeque;

    const MAX_SYMLINK_HOPS: usize = 40;

    let mut pending: VecDeque<PathBuf> = path
        .components()
        .map(|component| PathBuf::from(component.as_os_str()))
        .collect();
    let mut resolved = PathBuf::new();
    let mut remaining_hops = MAX_SYMLINK_HOPS;

    while let Some(raw_component) = pending.pop_front() {
        let Some(component) = raw_component.components().next() else {
            continue;
        };
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                if remaining_hops > 0
                    && let Ok(meta) = std::fs::symlink_metadata(&resolved)
                    && meta.file_type().is_symlink()
                    && let Ok(target) = std::fs::read_link(&resolved)
                {
                    remaining_hops -= 1;
                    resolved.pop();
                    if target.is_absolute() {
                        resolved.clear();
                    }
                    for target_component in target.components().rev() {
                        pending.push_front(PathBuf::from(target_component.as_os_str()));
                    }
                }
            }
        }
    }
    resolved
}

fn matches_profile(
    profile: &AppSnapshotProfile,
    options: &BoxOptions,
    image_ref: &str,
    image_registries: &[String],
) -> bool {
    if !image_matches(&profile.image, image_ref, image_registries) {
        return false;
    }

    let effective_cpus = options.cpus.unwrap_or(f64::from(vm_defaults::DEFAULT_CPUS));
    let (Ok(expected), Ok(effective)) =
        (CpuCount::new(profile.cpus), CpuCount::new(effective_cpus))
    else {
        return false;
    };
    if expected != effective {
        return false;
    }

    let effective_memory_mib = options
        .memory_mib
        .unwrap_or(vm_defaults::DEFAULT_MEMORY_MIB);
    if profile.memory_mib != effective_memory_mib {
        return false;
    }

    if options.disk_size_gb != profile.disk_size_gb {
        return false;
    }

    let network_enabled = matches!(options.network, NetworkSpec::Enabled { .. });
    network_enabled == profile.network_enabled
        && options.advanced.nested_virtualization == profile.nested_virtualization
}

fn image_matches(profile_image: &str, requested_image: &str, image_registries: &[String]) -> bool {
    let profile_trimmed = profile_image.trim();
    let requested_trimmed = requested_image.trim();
    if profile_trimmed.is_empty() || requested_trimmed.is_empty() {
        return false;
    }
    if profile_trimmed == requested_trimmed {
        return true;
    }

    let Some(profile_candidates) = canonical_candidates(profile_trimmed, image_registries) else {
        return false;
    };
    let Some(requested_candidates) = canonical_candidates(requested_trimmed, image_registries)
    else {
        return false;
    };

    profile_candidates == requested_candidates
}

fn canonical_candidates(image_ref: &str, image_registries: &[String]) -> Option<Vec<String>> {
    let iter = ReferenceIter::new(image_ref, image_registries).ok()?;
    let candidates = iter
        .map(|reference| match reference.digest() {
            Some(digest) => format!(
                "{}/{}@{digest}",
                reference.registry(),
                reference.repository()
            ),
            None => format!(
                "{}/{}:{}",
                reference.registry(),
                reference.repository(),
                reference.tag().unwrap_or("latest")
            ),
        })
        .collect::<Vec<_>>();
    (!candidates.is_empty()).then_some(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::advanced_options::ContainerCapabilities;
    use crate::runtime::layout::FsLayoutConfig;
    use crate::runtime::options::BoxliteOptions;
    use serde_json::json;
    use tempfile::TempDir;

    fn image_box(image: &str) -> BoxOptions {
        BoxOptions {
            rootfs: RootfsSpec::Image(image.to_string()),
            network: NetworkSpec::Disabled,
            ..Default::default()
        }
    }

    fn enabled_config(profiles: Vec<AppSnapshotProfile>) -> AppSnapshotConfig {
        AppSnapshotConfig {
            enabled: true,
            dir: None,
            profiles,
        }
    }

    fn default_profile(image: &str) -> AppSnapshotProfile {
        AppSnapshotProfile {
            image: image.to_string(),
            cpus: f64::from(vm_defaults::DEFAULT_CPUS),
            memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
            disk_size_gb: None,
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        }
    }

    #[test]
    fn boxlite_options_default_omits_app_snapshots_field() {
        let options = BoxliteOptions {
            home_dir: PathBuf::from("/tmp/boxlite-test"),
            ..Default::default()
        };
        assert_eq!(options.app_snapshots, None);

        let value = serde_json::to_value(options).unwrap();
        assert!(value.get("app_snapshots").is_none(), "{value}");
    }

    #[test]
    fn config_and_profile_deny_unknown_fields() {
        let unknown_top = json!({
            "enabled": true,
            "use_thp": true,
            "profiles": [{ "image": "alpine:latest", "cpus": 1, "memory_mib": 512 }]
        });
        assert!(serde_json::from_value::<AppSnapshotConfig>(unknown_top).is_err());

        let unknown_profile = json!({
            "enabled": true,
            "profiles": [{ "image": "alpine:latest", "cpus": 1, "memory_mb": 1024 }]
        });
        assert!(serde_json::from_value::<AppSnapshotConfig>(unknown_profile).is_err());
    }

    #[test]
    fn profile_requires_cpus_and_memory_mib_and_defaults_network_enabled_false() {
        let missing_cpus = json!({
            "image": "alpine:latest",
            "memory_mib": 512
        });
        assert!(serde_json::from_value::<AppSnapshotProfile>(missing_cpus).is_err());

        let missing_memory = json!({
            "image": "alpine:latest",
            "cpus": 1
        });
        assert!(serde_json::from_value::<AppSnapshotProfile>(missing_memory).is_err());

        let minimal: AppSnapshotProfile = serde_json::from_value(json!({
            "image": "alpine:latest",
            "cpus": 1,
            "memory_mib": 512
        }))
        .unwrap();
        assert_eq!(minimal.disk_size_gb, None);
        assert!(!minimal.network_enabled);
        assert!(!minimal.nested_virtualization);
        assert_eq!(minimal.warmup_cmd, None);
        assert_eq!(minimal.warmup_timeout_secs, None);
        assert_eq!(
            minimal.effective_warmup_timeout(),
            Duration::from_secs(DEFAULT_WARMUP_TIMEOUT_SECS)
        );
    }

    #[test]
    fn profile_serialization_omits_none_and_uses_cpu_format() {
        let profile = AppSnapshotProfile {
            image: "alpine:latest".to_string(),
            cpus: 2.0,
            memory_mib: 512,
            disk_size_gb: Some(10),
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        };
        assert_eq!(
            serde_json::to_value(profile).unwrap(),
            json!({
                "image": "alpine:latest",
                "cpus": 2,
                "memory_mib": 512,
                "disk_size_gb": 10,
                "network_enabled": false,
                "nested_virtualization": false
            })
        );
    }

    #[test]
    fn resolve_returns_default_for_none_and_validates_explicit_config() {
        let default = AppSnapshotConfig::resolve(None).unwrap();
        assert_eq!(default, AppSnapshotConfig::default());
        assert!(!default.enabled);
        assert!(default.profiles.is_empty());

        let temp = TempDir::new().unwrap();
        let explicit = AppSnapshotConfig {
            enabled: true,
            dir: Some(temp.path().join("templates")),
            profiles: vec![AppSnapshotProfile {
                image: "python:3.12-slim".to_string(),
                cpus: 2.0,
                memory_mib: 512,
                disk_size_gb: None,
                network_enabled: false,
                nested_virtualization: false,
                warmup_cmd: Some(vec![
                    "python3".to_string(),
                    "-c".to_string(),
                    "print('ok')".to_string(),
                ]),
                warmup_timeout_secs: Some(30),
            }],
        };

        let resolved = AppSnapshotConfig::resolve(Some(explicit.clone())).unwrap();
        assert_eq!(resolved, explicit);
        assert_eq!(
            resolved.profiles[0].effective_warmup_timeout(),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn resolve_and_validate_return_config_error_on_invalid_inputs() {
        let cases = [
            AppSnapshotConfig::resolve(Some(enabled_config(vec![]))),
            AppSnapshotConfig::resolve(Some(AppSnapshotConfig {
                enabled: true,
                dir: Some(PathBuf::from("relative/dir")),
                profiles: vec![default_profile("alpine:latest")],
            })),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![default_profile("   ")]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                cpus: 0.0,
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                cpus: 1.0001,
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                memory_mib: 0,
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                disk_size_gb: Some(0),
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                warmup_cmd: Some(vec![]),
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                warmup_cmd: Some(vec!["   ".to_string()]),
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                warmup_timeout_secs: Some(0),
                ..default_profile("alpine:latest")
            }]))),
        ];

        for (index, result) in cases.into_iter().enumerate() {
            assert!(
                matches!(result, Err(BoxliteError::Config(_))),
                "case {index} expected BoxliteError::Config, got {result:?}"
            );
        }
    }

    #[test]
    fn validate_unique_profiles_rejects_duplicates_and_allows_distinct_specs() {
        let dup_image = enabled_config(vec![
            default_profile("alpine"),
            default_profile("docker.io/library/alpine:latest"),
        ]);
        assert!(matches!(
            dup_image.validate_unique_profiles(&[]),
            Err(BoxliteError::Config(_))
        ));

        let custom_reg = vec!["ghcr.io".to_string()];
        assert!(dup_image.validate_unique_profiles(&custom_reg).is_ok());

        let distinct = enabled_config(vec![
            default_profile("alpine:latest"),
            AppSnapshotProfile {
                disk_size_gb: Some(10),
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                network_enabled: true,
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                nested_virtualization: true,
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                cpus: 2.0,
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                memory_mib: 2048,
                ..default_profile("alpine:latest")
            },
        ]);
        assert!(distinct.validate_unique_profiles(&[]).is_ok());

        let dup_nested = enabled_config(vec![
            AppSnapshotProfile {
                nested_virtualization: true,
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                nested_virtualization: true,
                ..default_profile("alpine:latest")
            },
        ]);
        assert!(matches!(
            dup_nested.validate_unique_profiles(&[]),
            Err(BoxliteError::Config(_))
        ));

        let invalid_cpu = enabled_config(vec![AppSnapshotProfile {
            cpus: 0.0,
            ..default_profile("alpine:latest")
        }]);
        assert!(matches!(
            invalid_cpu.validate_unique_profiles(&[]),
            Err(BoxliteError::Config(_))
        ));
    }

    #[test]
    fn template_root_defaults_to_layout_dir_and_respects_override() {
        let layout = FilesystemLayout::new(
            PathBuf::from("/tmp/boxlite-home"),
            FsLayoutConfig::without_bind_mount(),
        );
        let default_cfg = AppSnapshotConfig::default();
        assert_eq!(
            default_cfg.template_root(&layout),
            PathBuf::from("/tmp/boxlite-home/app-snapshots")
        );

        let override_cfg = AppSnapshotConfig {
            dir: Some(PathBuf::from("/var/cache/boxlite-app-snapshots")),
            ..Default::default()
        };
        assert_eq!(
            override_cfg.template_root(&layout),
            PathBuf::from("/var/cache/boxlite-app-snapshots")
        );
    }

    #[test]
    fn validate_against_layout_rejects_temp_and_boxes_overlap_and_allows_valid_dirs() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let layout = FilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount());
        std::fs::create_dir_all(layout.temp_dir()).unwrap();
        std::fs::create_dir_all(layout.boxes_dir()).unwrap();
        std::fs::create_dir_all(layout.bases_dir()).unwrap();
        std::fs::create_dir_all(layout.images_dir()).unwrap();

        let link_to_temp = temp.path().join("link-to-temp");
        let link_to_boxes = temp.path().join("link-to-boxes");
        let link_to_bases = temp.path().join("link-to-bases");
        let link_to_images = temp.path().join("link-to-images");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(layout.temp_dir(), &link_to_temp).unwrap();
            std::os::unix::fs::symlink(layout.boxes_dir(), &link_to_boxes).unwrap();
            std::os::unix::fs::symlink(layout.bases_dir(), &link_to_bases).unwrap();
            std::os::unix::fs::symlink(layout.images_dir(), &link_to_images).unwrap();
        }

        let mut rejected = vec![
            layout.temp_dir(),
            layout.temp_dir().join("sub"),
            layout.boxes_dir(),
            layout.boxes_dir().join("sub"),
            layout.bases_dir(),
            layout.bases_dir().join("sub"),
            layout.images_dir(),
            layout.images_dir().join("sub"),
            home.join("other").join("..").join("tmp").join("nested"),
            home.join("other").join("..").join("boxes").join("nested"),
            home.join("other").join("..").join("bases").join("nested"),
            home.join("other").join("..").join("images").join("nested"),
            home.clone(),
        ];
        #[cfg(unix)]
        {
            rejected.push(link_to_temp.join("nested"));
            rejected.push(link_to_boxes.join("nested"));
            rejected.push(link_to_bases.join("nested"));
            rejected.push(link_to_images.join("nested"));
        }

        for bad_dir in rejected {
            let cfg = AppSnapshotConfig {
                enabled: true,
                dir: Some(bad_dir.clone()),
                profiles: vec![default_profile("alpine:latest")],
            };
            let result = cfg.validate_against_layout(&layout);
            assert!(
                matches!(result, Err(BoxliteError::Config(_))),
                "expected Config error for {}, got {result:?}",
                bad_dir.display()
            );
        }

        for good_dir in [
            None,
            Some(layout.app_snapshots_dir()),
            Some(temp.path().join("external-snapshots")),
        ] {
            let cfg = AppSnapshotConfig {
                enabled: true,
                dir: good_dir.clone(),
                profiles: vec![default_profile("alpine:latest")],
            };
            cfg.validate_against_layout(&layout).unwrap_or_else(|err| {
                panic!("expected valid dir {good_dir:?}, got {err:?}");
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_against_layout_rejects_default_symlink_and_dangling_symlink_overlap() {
        // Case 1: default `<home>/app-snapshots` is a symlink to existing `tmp` / `boxes`.
        for target_kind in ["tmp", "boxes"] {
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            let layout = FilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount());
            let target = if target_kind == "tmp" {
                layout.temp_dir()
            } else {
                layout.boxes_dir()
            };
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, layout.app_snapshots_dir()).unwrap();

            let cfg = AppSnapshotConfig {
                enabled: true,
                dir: None,
                profiles: vec![default_profile("alpine:latest")],
            };
            let result = cfg.validate_against_layout(&layout);
            assert!(
                matches!(result, Err(BoxliteError::Config(_))),
                "default template dir symlink to {target_kind} must be rejected, got {result:?}"
            );
        }

        // Case 2: configured and default dangling symlinks pointing to not-yet-created `tmp`.
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let layout = FilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount());
        assert!(!layout.temp_dir().exists());

        let dangling_abs = temp.path().join("dangling-to-tmp");
        std::os::unix::fs::symlink(layout.temp_dir(), &dangling_abs).unwrap();
        let cfg_abs = AppSnapshotConfig {
            enabled: true,
            dir: Some(dangling_abs.join("nested")),
            profiles: vec![default_profile("alpine:latest")],
        };
        assert!(matches!(
            cfg_abs.validate_against_layout(&layout),
            Err(BoxliteError::Config(_))
        ));

        // Relative dangling symlink on the default `<home>/app-snapshots` path.
        std::os::unix::fs::symlink("tmp", layout.app_snapshots_dir()).unwrap();
        let cfg_default_dangling = AppSnapshotConfig {
            enabled: true,
            dir: None,
            profiles: vec![default_profile("alpine:latest")],
        };
        assert!(matches!(
            cfg_default_dangling.validate_against_layout(&layout),
            Err(BoxliteError::Config(_))
        ));

        // Case 3: symlink cycle must terminate without hanging or panicking.
        let loop_a = temp.path().join("loop-a");
        let loop_b = temp.path().join("loop-b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        let cfg_loop = AppSnapshotConfig {
            enabled: true,
            dir: Some(loop_a),
            profiles: vec![default_profile("alpine:latest")],
        };
        assert!(cfg_loop.validate_against_layout(&layout).is_ok());
    }

    #[test]
    fn matches_box_handles_image_normalization_and_search_registries() {
        let cfg = enabled_config(vec![default_profile("alpine")]);
        assert!(cfg.matches_box(&image_box("alpine"), &[]));
        assert!(cfg.matches_box(&image_box("  alpine  "), &[]));
        assert!(cfg.matches_box(&image_box("alpine:latest"), &[]));
        assert!(cfg.matches_box(&image_box("docker.io/library/alpine:latest"), &[]));
        assert!(!cfg.matches_box(&image_box("alpine:3.20"), &[]));

        let custom = vec!["ghcr.io".to_string()];
        assert!(cfg.matches_box(&image_box("alpine:latest"), &custom));
        assert!(!cfg.matches_box(&image_box("docker.io/library/alpine:latest"), &custom));

        let multi = vec!["ghcr.io".to_string(), "docker.io".to_string()];
        assert!(!cfg.matches_box(&image_box("docker.io/library/alpine:latest"), &multi));

        let qualified_cfg = enabled_config(vec![default_profile("ghcr.io/org/app")]);
        assert!(qualified_cfg.matches_box(&image_box("ghcr.io/org/app:latest"), &custom));
        assert!(!qualified_cfg.matches_box(&image_box("ghcr.io/org/app:v1"), &custom));

        let disabled = AppSnapshotConfig {
            enabled: false,
            ..cfg
        };
        assert!(!disabled.matches_box(&image_box("alpine"), &[]));

        let rootfs_path = BoxOptions {
            rootfs: RootfsSpec::RootfsPath("/tmp/rootfs".to_string()),
            network: NetworkSpec::Disabled,
            ..Default::default()
        };
        assert!(!enabled_config(vec![default_profile("alpine")]).matches_box(&rootfs_path, &[]));
    }

    #[test]
    fn matches_box_enforces_exact_fixed_specs_without_wildcards() {
        let profile = AppSnapshotProfile {
            image: "alpine:latest".to_string(),
            cpus: 1.0,
            memory_mib: 1024,
            disk_size_gb: Some(20),
            network_enabled: true,
            nested_virtualization: false,
            warmup_cmd: Some(vec!["true".to_string()]),
            warmup_timeout_secs: Some(30),
        };
        let cfg = enabled_config(vec![profile.clone()]);

        let mut matching = image_box("alpine:latest");
        matching.disk_size_gb = Some(20);
        matching.network = NetworkSpec::Enabled { allow_net: vec![] };
        assert_eq!(cfg.find_matching_profile(&matching, &[]), Some(&profile));
        assert!(cfg.matches_box(&matching, &[]));

        let mut explicit_defaults = matching.clone();
        explicit_defaults.cpus = Some(1.0);
        explicit_defaults.memory_mib = Some(1024);
        assert!(cfg.matches_box(&explicit_defaults, &[]));

        let mut wrong_cpus = matching.clone();
        wrong_cpus.cpus = Some(1.5);
        assert!(!cfg.matches_box(&wrong_cpus, &[]));

        let mut wrong_mem = matching.clone();
        wrong_mem.memory_mib = Some(2048);
        assert!(!cfg.matches_box(&wrong_mem, &[]));

        let mut missing_disk = matching.clone();
        missing_disk.disk_size_gb = None;
        assert!(!cfg.matches_box(&missing_disk, &[]));

        let mut wrong_disk = matching.clone();
        wrong_disk.disk_size_gb = Some(30);
        assert!(!cfg.matches_box(&wrong_disk, &[]));

        let mut with_boot_mem_limit = matching.clone();
        with_boot_mem_limit.advanced.boot_memory_limit_mib = Some(2048);
        assert!(!cfg.matches_box(&with_boot_mem_limit, &[]));

        let mut disabled_net = matching;
        disabled_net.network = NetworkSpec::Disabled;
        assert!(!cfg.matches_box(&disabled_net, &[]));

        // `disk_size_gb: None` and `network_enabled: false` reject `Some(_)` and `Enabled`.
        let none_cfg = enabled_config(vec![default_profile("alpine:latest")]);
        let base = image_box("alpine:latest");
        assert!(none_cfg.matches_box(&base, &[]));

        let mut with_disk = base.clone();
        with_disk.disk_size_gb = Some(10);
        assert!(!none_cfg.matches_box(&with_disk, &[]));

        let mut with_net = base.clone();
        with_net.network = NetworkSpec::Enabled { allow_net: vec![] };
        assert!(!none_cfg.matches_box(&with_net, &[]));

        let mut with_nested = base.clone();
        with_nested.advanced.nested_virtualization = true;
        assert!(!none_cfg.matches_box(&with_nested, &[]));

        let nested_profile = AppSnapshotProfile {
            nested_virtualization: true,
            ..default_profile("alpine:latest")
        };
        let both_cfg = enabled_config(vec![
            default_profile("alpine:latest"),
            nested_profile.clone(),
        ]);
        assert_eq!(
            both_cfg.find_matching_profile(&base, &[]),
            Some(&default_profile("alpine:latest"))
        );
        assert_eq!(
            both_cfg.find_matching_profile(&with_nested, &[]),
            Some(&nested_profile)
        );
        let nested_only_cfg = enabled_config(vec![nested_profile.clone()]);
        assert_eq!(
            nested_only_cfg.find_matching_profile(&with_nested, &[]),
            Some(&nested_profile)
        );
        assert!(nested_only_cfg.find_matching_profile(&base, &[]).is_none());
    }

    #[test]
    fn matches_box_rejects_max_cpus_and_accepts_none() {
        let cfg = enabled_config(vec![default_profile("alpine:latest")]);
        let mut opts = image_box("alpine:latest");
        assert_eq!(opts.max_cpus, None);
        assert!(cfg.find_matching_profile(&opts, &[]).is_some());
        assert!(cfg.matches_box(&opts, &[]));

        opts.max_cpus = Some(4);
        assert!(!AppSnapshotConfig::has_container_overrides(&opts));
        assert!(cfg.find_matching_profile(&opts, &[]).is_none());
        assert!(!cfg.matches_box(&opts, &[]));
    }

    #[test]
    fn has_container_overrides_rejects_all_seven_override_categories_and_allows_env() {
        let cfg = enabled_config(vec![default_profile("alpine:latest")]);
        let base = image_box("alpine:latest");
        assert!(!AppSnapshotConfig::has_container_overrides(&base));
        assert!(cfg.matches_box(&base, &[]));

        // Empty explicit capabilities policy is allowed.
        let mut empty_caps = base.clone();
        empty_caps
            .advanced
            .set_capabilities(Some(ContainerCapabilities::default()))
            .unwrap();
        assert!(!AppSnapshotConfig::has_container_overrides(&empty_caps));
        assert!(cfg.matches_box(&empty_caps, &[]));

        // Per-box env is injected post-restore and must not disqualify matching.
        let mut with_env = base.clone();
        with_env.env = vec![("K".into(), "V".into())];
        assert!(!AppSnapshotConfig::has_container_overrides(&with_env));
        assert!(cfg.matches_box(&with_env, &[]));

        let cases: Vec<(&str, BoxOptions)> = vec![
            ("cmd non-empty", {
                let mut o = base.clone();
                o.cmd = Some(vec!["echo".into()]);
                o
            }),
            ("cmd empty vec", {
                let mut o = base.clone();
                o.cmd = Some(vec![]);
                o
            }),
            ("entrypoint non-empty", {
                let mut o = base.clone();
                o.entrypoint = Some(vec!["/bin/sh".into()]);
                o
            }),
            ("entrypoint empty vec", {
                let mut o = base.clone();
                o.entrypoint = Some(vec![]);
                o
            }),
            ("working_dir", {
                let mut o = base.clone();
                o.working_dir = Some("/app".into());
                o
            }),
            ("user", {
                let mut o = base.clone();
                o.user = Some("1000:1000".into());
                o
            }),
            ("tty", {
                let mut o = base.clone();
                o.tty = true;
                o
            }),
            ("privileged", {
                let mut o = base.clone();
                o.advanced.privileged = true;
                o
            }),
            ("capabilities", {
                let mut o = base.clone();
                o.advanced
                    .set_capabilities(Some(ContainerCapabilities {
                        add: vec!["NET_ADMIN".into()],
                        ..Default::default()
                    }))
                    .unwrap();
                o
            }),
        ];

        for (label, opts) in cases {
            assert!(
                AppSnapshotConfig::has_container_overrides(&opts),
                "expected has_container_overrides for {label}"
            );
            assert!(
                cfg.find_matching_profile(&opts, &[]).is_none(),
                "expected find_matching_profile None for {label}"
            );
            assert!(
                !cfg.matches_box(&opts, &[]),
                "expected matches_box false for {label}"
            );
        }
    }

    #[test]
    fn prepare_options_builder_and_prepared_result_fields() {
        let opts = PrepareAppSnapshotsOptions::default()
            .with_kernel("/tmp/vmlinux")
            .with_security(SecurityOptions::disabled());
        assert_eq!(opts.kernel, Some(PathBuf::from("/tmp/vmlinux")));
        assert_eq!(opts.security, SecurityOptions::disabled());

        let result = PreparedAppSnapshot {
            image: "alpine:latest".to_string(),
            key: "app-v1-0123456789abcdef0123456789abcdef".to_string(),
            template_dir: PathBuf::from("/tmp/templates/app-v1-0123456789abcdef0123456789abcdef"),
            reused: true,
        };
        assert!(result.reused);
        assert_eq!(result.image, "alpine:latest");
    }

    #[cfg(unix)]
    #[test]
    fn runtime_init_skips_layout_validation_only_when_disabled_and_default_dir() {
        use crate::runtime::options::BoxliteOptions;
        use crate::runtime::rt_impl::RuntimeImpl;

        let make_home = || {
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            let layout = FilesystemLayout::new(home.clone(), FsLayoutConfig::without_bind_mount());
            std::fs::create_dir_all(layout.temp_dir()).unwrap();
            std::os::unix::fs::symlink(layout.temp_dir(), layout.app_snapshots_dir()).unwrap();
            (temp, home, layout)
        };

        let (_t1, home1, _layout1) = make_home();
        let disabled_default = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home1,
            app_snapshots: Some(AppSnapshotConfig {
                enabled: false,
                dir: None,
                profiles: Vec::new(),
            }),
            ..Default::default()
        });
        assert!(
            disabled_default.is_ok(),
            "disabled default app_snapshots must allow conflicting <home>/app-snapshots symlink"
        );

        let (_t2, home2, _layout2) = make_home();
        let enabled_default = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home2,
            app_snapshots: Some(enabled_config(vec![default_profile("alpine:latest")])),
            ..Default::default()
        });
        assert!(
            matches!(enabled_default, Err(BoxliteError::Config(_))),
            "enabled app_snapshots must still reject conflicting <home>/app-snapshots symlink"
        );

        let (_t3, home3, layout3) = make_home();
        let disabled_explicit = RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: home3,
            app_snapshots: Some(AppSnapshotConfig {
                enabled: false,
                dir: Some(layout3.temp_dir().join("sub")),
                profiles: Vec::new(),
            }),
            ..Default::default()
        });
        assert!(
            matches!(disabled_explicit, Err(BoxliteError::Config(_))),
            "explicit app_snapshots.dir must still reject layout overlap even when disabled"
        );
    }
}
