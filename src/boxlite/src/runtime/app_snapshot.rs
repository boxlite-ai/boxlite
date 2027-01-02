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

/// Environment variable configuring application snapshots via JSON.
pub(crate) const BOXLITE_APP_SNAPSHOTS: &str = "BOXLITE_APP_SNAPSHOTS";

/// Existing environment variable specifying a custom native kernel path,
/// used as a fallback when `kernel` is omitted in `BOXLITE_APP_SNAPSHOTS`.
pub(crate) const BOXLITE_NATIVE_KERNEL_PATH: &str = "BOXLITE_NATIVE_KERNEL_PATH";

/// Default timeout in seconds for profile `warmup_cmd` execution during preparation.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
pub(crate) const DEFAULT_WARMUP_TIMEOUT_SECS: u64 = 60;

fn default_true() -> bool {
    true
}

/// Options for internal application snapshot template preparation.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrepareAppSnapshotsOptions {
    /// Optional path to a custom ELF guest kernel image used for builder boxes.
    pub(crate) kernel: Option<PathBuf>,
    /// Security configuration applied to temporary builder boxes.
    pub(crate) security: SecurityOptions,
}

impl PrepareAppSnapshotsOptions {
    /// Set the custom ELF guest kernel path used for builder boxes.
    pub(crate) fn with_kernel(mut self, kernel: impl Into<PathBuf>) -> Self {
        self.kernel = Some(kernel.into());
        self
    }

    /// Set the security options applied to builder boxes.
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) fn with_security(mut self, security: SecurityOptions) -> Self {
        self.security = security;
        self
    }
}

/// Summary of a prepared or reused application snapshot template.
#[cfg_attr(
    not(any(
        test,
        all(feature = "native", target_os = "linux", target_arch = "x86_64")
    )),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedAppSnapshot {
    /// Configured profile image reference.
    pub(crate) image: String,
    /// Deterministic template key (`app-v1-<sha256[..32]>`).
    pub(crate) key: String,
    /// Directory containing the published template files.
    pub(crate) template_dir: PathBuf,
    /// `true` when an existing valid template was reused without launching a builder box.
    pub(crate) reused: bool,
}

/// Runtime pre-configuration controlling automatic application snapshot reuse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppSnapshotConfig {
    /// Enable automatic restore from prepared templates for boxes matching [`Self::profiles`].
    ///
    /// Defaults to `true` when omitted in JSON; `Default::default()` stays disabled.
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    /// Optional absolute directory storing published application snapshot templates.
    ///
    /// Defaults to `<home_dir>/app-snapshots` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) dir: Option<PathBuf>,
    /// Optional custom ELF guest kernel path used for builder boxes.
    ///
    /// Falls back to `BOXLITE_NATIVE_KERNEL_PATH` when omitted or `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kernel: Option<PathBuf>,
    /// Whether temporary builder boxes run with default jailer security enabled.
    ///
    /// Defaults to `true`. Set to `false` only in environments without bwrap support.
    #[serde(default = "default_true")]
    pub(crate) security_enabled: bool,
    /// Allowlist of image and resource profiles eligible for application snapshots.
    #[serde(default)]
    pub(crate) profiles: Vec<AppSnapshotProfile>,
}

impl Default for AppSnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: None,
            kernel: None,
            security_enabled: true,
            profiles: Vec::new(),
        }
    }
}

/// Match rule binding a fixed image and resource specification to an application snapshot template.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppSnapshotProfile {
    /// Image reference to match (trimmed exact string, normalized OCI reference,
    /// or same-repository `@sha256:` candidate verified against resolved digest).
    pub(crate) image: String,
    /// Required CPU core count matched against effective CPUs at millicpu precision.
    #[serde(serialize_with = "crate::runtime::cpu_count::serialize")]
    pub(crate) cpus: f64,
    /// Required memory allocation in MiB matched against effective memory.
    pub(crate) memory_mib: u32,
    /// Virtual disk capacity in GiB matched strictly (`None` matches only `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk_size_gb: Option<u64>,
    /// Optional upper vCPU limit matched strictly (`None` matches only `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_cpus: Option<u8>,
    /// Optional upper boot memory limit in MiB matched strictly (`None` matches only `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_memory_limit_mib: Option<u32>,
    /// Exact outbound network enablement match (defaults to `false`).
    #[serde(default)]
    pub(crate) network_enabled: bool,
    /// Exact nested virtualization match (defaults to `false`).
    #[serde(default)]
    pub(crate) nested_virtualization: bool,
    /// Optional command run inside the builder box before snapshot capture.
    ///
    /// Excluded from box matching, included in template key hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warmup_cmd: Option<Vec<String>>,
    /// Optional timeout in seconds for [`Self::warmup_cmd`] (defaults to
    /// [`DEFAULT_WARMUP_TIMEOUT_SECS`]).
    ///
    /// Excluded from box matching and template key hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warmup_timeout_secs: Option<u64>,
}

impl AppSnapshotProfile {
    /// Effective timeout applied to [`Self::warmup_cmd`].
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) fn effective_warmup_timeout(&self) -> Duration {
        Duration::from_secs(
            self.warmup_timeout_secs
                .unwrap_or(DEFAULT_WARMUP_TIMEOUT_SECS),
        )
    }
}

impl AppSnapshotConfig {
    /// Build preparation options derived from `kernel` and `security_enabled`.
    #[cfg_attr(
        not(any(
            test,
            all(feature = "native", target_os = "linux", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    pub(crate) fn effective_prepare_options(&self) -> PrepareAppSnapshotsOptions {
        let security = if self.security_enabled {
            SecurityOptions::default()
        } else {
            SecurityOptions::disabled()
        };
        let mut opts = PrepareAppSnapshotsOptions::default().with_security(security);
        if let Some(kernel) = &self.kernel {
            opts = opts.with_kernel(kernel);
        }
        opts
    }

    /// Parse and validate `BOXLITE_APP_SNAPSHOTS` from the process environment,
    /// falling back to `BOXLITE_NATIVE_KERNEL_PATH` when `kernel` is omitted.
    ///
    /// Fail-open: returns disabled default config on unset, falsey, malformed
    /// JSON, or invalid values without blocking runtime startup.
    pub(crate) fn from_env() -> Self {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    /// Parse and validate `BOXLITE_APP_SNAPSHOTS` using an injected env lookup
    /// closure so unit tests never mutate process-global environment variables.
    pub(crate) fn from_env_with(get: impl Fn(&str) -> Option<String>) -> Self {
        let raw = get(BOXLITE_APP_SNAPSHOTS);
        let fallback_kernel = get(BOXLITE_NATIVE_KERNEL_PATH);
        Self::from_env_str(raw.as_deref(), fallback_kernel.as_deref())
    }

    /// Pure parser for [`Self::from_env`], allowing race-free unit testing.
    pub(crate) fn from_env_str(raw: Option<&str>, fallback_kernel: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::default();
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false" | "off")
        {
            return Self::default();
        }

        // Enforce JSON object shapes before serde deserialization so positional
        // arrays cannot bypass field names or silently toggle `security_enabled`.
        let value: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    env = BOXLITE_APP_SNAPSHOTS,
                    error = %err,
                    "Failed to parse BOXLITE_APP_SNAPSHOTS; disabling app snapshots (fail-open)"
                );
                return Self::default();
            }
        };
        let Some(root_obj) = value.as_object() else {
            tracing::warn!(
                env = BOXLITE_APP_SNAPSHOTS,
                "BOXLITE_APP_SNAPSHOTS must be a JSON object; disabling app snapshots (fail-open)"
            );
            return Self::default();
        };
        if let Some(profiles_val) = root_obj.get("profiles") {
            let Some(profiles_arr) = profiles_val.as_array() else {
                tracing::warn!(
                    env = BOXLITE_APP_SNAPSHOTS,
                    "BOXLITE_APP_SNAPSHOTS.profiles must be a JSON array; disabling app snapshots (fail-open)"
                );
                return Self::default();
            };
            if profiles_arr.iter().any(|entry| !entry.is_object()) {
                tracing::warn!(
                    env = BOXLITE_APP_SNAPSHOTS,
                    "Each entry in BOXLITE_APP_SNAPSHOTS.profiles must be a JSON object; disabling app snapshots (fail-open)"
                );
                return Self::default();
            }
        }

        let mut config: Self = match serde_json::from_value(value) {
            Ok(config) => config,
            Err(err) => {
                tracing::warn!(
                    env = BOXLITE_APP_SNAPSHOTS,
                    error = %err,
                    "Failed to parse BOXLITE_APP_SNAPSHOTS; disabling app snapshots (fail-open)"
                );
                return Self::default();
            }
        };

        if !config.enabled || config.profiles.is_empty() {
            return Self::default();
        }

        if config
            .kernel
            .as_ref()
            .is_some_and(|path| path.as_os_str().to_string_lossy().trim().is_empty())
        {
            config.kernel = None;
        }

        if config.kernel.is_none()
            && let Some(kernel_path) = fallback_kernel
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            config.kernel = Some(PathBuf::from(kernel_path));
        }

        if let Err(err) = config.validate() {
            tracing::warn!(
                env = BOXLITE_APP_SNAPSHOTS,
                error = %err,
                "Invalid BOXLITE_APP_SNAPSHOTS configuration; disabling app snapshots (fail-open)"
            );
            return Self::default();
        }

        config
    }

    /// Validate directory, profile list, and numeric bounds.
    pub(crate) fn validate(&self) -> BoxliteResult<()> {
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

            let cpu = CpuCount::new(profile.cpus).map_err(|err| {
                BoxliteError::Config(format!(
                    "invalid app_snapshots.profiles[{index}].cpus: {err}"
                ))
            })?;

            if let Some(max_cpus) = profile.max_cpus {
                let min_cpus = cpu.vcpus();
                if max_cpus < min_cpus || max_cpus > 64 {
                    return Err(BoxliteError::Config(format!(
                        "app_snapshots.profiles[{index}].max_cpus ({max_cpus}) must satisfy {min_cpus} <= max_cpus <= 64"
                    )));
                }
            }

            if profile.memory_mib == 0 {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].memory_mib must be greater than 0"
                )));
            }

            if let Some(boot_mem_limit) = profile.boot_memory_limit_mib
                && boot_mem_limit < profile.memory_mib
            {
                return Err(BoxliteError::Config(format!(
                    "app_snapshots.profiles[{index}].boot_memory_limit_mib ({boot_mem_limit}) must be >= memory_mib ({})",
                    profile.memory_mib
                )));
            }

            if let Some(disk_size_gb) = profile.disk_size_gb {
                if disk_size_gb == 0 {
                    return Err(BoxliteError::Config(format!(
                        "app_snapshots.profiles[{index}].disk_size_gb must be greater than 0"
                    )));
                }
                if disk_size_gb.checked_mul(1024 * 1024 * 1024).is_none() {
                    return Err(BoxliteError::Config(format!(
                        "app_snapshots.profiles[{index}].disk_size_gb ({disk_size_gb}) overflows bytes"
                    )));
                }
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

    /// Reject duplicate profiles sharing the same normalized image, fixed
    /// resource spec, and boot limits.
    ///
    /// Guarantees a strict 1:1 mapping between matching boxes and `warmup_cmd`.
    pub(crate) fn validate_unique_profiles(
        &self,
        image_registries: &[String],
    ) -> BoxliteResult<()> {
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
                    && profile.max_cpus == prev.max_cpus
                    && profile.boot_memory_limit_mib == prev.boot_memory_limit_mib
                    && profile.network_enabled == prev.network_enabled
                    && profile.nested_virtualization == prev.nested_virtualization
                    && image_matches(&prev.image, &profile.image, image_registries)
                {
                    return Err(BoxliteError::Config(format!(
                        "app_snapshots.profiles[{index}] duplicates profiles[{prev_index}] \
                         (image={}, cpus={}, memory_mib={}, disk_size_gb={:?}, max_cpus={:?}, boot_memory_limit_mib={:?}, network_enabled={}, nested_virtualization={})",
                        profile.image,
                        profile.cpus,
                        profile.memory_mib,
                        profile.disk_size_gb,
                        profile.max_cpus,
                        profile.boot_memory_limit_mib,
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
    #[cfg(test)]
    pub(crate) fn resolve(explicit: Option<AppSnapshotConfig>) -> BoxliteResult<Self> {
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
    pub(crate) fn validate_against_layout(&self, layout: &FilesystemLayout) -> BoxliteResult<()> {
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
    pub(crate) fn template_root(&self, layout: &FilesystemLayout) -> PathBuf {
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

    /// Return the configured profile strictly matching `options` (including
    /// exact image reference and boot limits), or `None` when disabled,
    /// carrying container overrides, non-image-backed, or unmatched.
    #[cfg(test)]
    pub(crate) fn find_matching_profile<'a>(
        &'a self,
        options: &BoxOptions,
        image_registries: &[String],
    ) -> Option<&'a AppSnapshotProfile> {
        if !self.enabled || Self::has_container_overrides(options) {
            return None;
        }

        let RootfsSpec::Image(image_ref) = &options.rootfs else {
            return None;
        };

        self.profiles
            .iter()
            .find(|profile| matches_profile(profile, options, image_ref, image_registries))
    }

    /// Return all configured profiles matching `options`'s fixed specs and
    /// boot limits whose image either matches exactly or shares a canonical
    /// `(registry, repository)` with a `@sha256:` requested reference.
    ///
    /// Exact image matches are ordered before digest-repository candidates so
    /// the caller checks exact matches first.
    pub(crate) fn find_matching_profiles<'a>(
        &'a self,
        options: &BoxOptions,
        image_registries: &[String],
    ) -> Vec<&'a AppSnapshotProfile> {
        if !self.enabled || Self::has_container_overrides(options) {
            return Vec::new();
        }

        let RootfsSpec::Image(image_ref) = &options.rootfs else {
            return Vec::new();
        };

        let mut exact = Vec::new();
        let mut digest_repo = Vec::new();
        for profile in &self.profiles {
            if !matches_profile_specs(profile, options) {
                continue;
            }
            if image_matches(&profile.image, image_ref, image_registries) {
                exact.push(profile);
            } else if image_repo_matches(&profile.image, image_ref, image_registries) {
                digest_repo.push(profile);
            }
        }
        exact.extend(digest_repo);
        exact
    }

    /// Check whether `options` matches a configured profile candidate when enabled.
    ///
    /// `image_registries` lists the configured search registry hosts used for
    /// unqualified image resolution.
    pub(crate) fn matches_box(&self, options: &BoxOptions, image_registries: &[String]) -> bool {
        !self
            .find_matching_profiles(options, image_registries)
            .is_empty()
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

fn matches_profile_specs(profile: &AppSnapshotProfile, options: &BoxOptions) -> bool {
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

    if options.max_cpus != profile.max_cpus
        || options.advanced.boot_memory_limit_mib != profile.boot_memory_limit_mib
    {
        return false;
    }

    let network_enabled = matches!(options.network, NetworkSpec::Enabled { .. });
    network_enabled == profile.network_enabled
        && options.advanced.nested_virtualization == profile.nested_virtualization
}

#[cfg(test)]
fn matches_profile(
    profile: &AppSnapshotProfile,
    options: &BoxOptions,
    image_ref: &str,
    image_registries: &[String],
) -> bool {
    image_matches(&profile.image, image_ref, image_registries)
        && matches_profile_specs(profile, options)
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

/// Candidate image matcher allowing `@sha256:` pinned requests to match a
/// tag-based profile pointing to the same canonical `(registry, repository)`.
///
/// Final template selection still hashes the resolved `image_manifest_digest`
/// into the template key and validates the template on disk.
pub(crate) fn image_repo_matches(
    profile_image: &str,
    requested_image: &str,
    image_registries: &[String],
) -> bool {
    if image_matches(profile_image, requested_image, image_registries) {
        return true;
    }

    let profile_trimmed = profile_image.trim();
    let requested_trimmed = requested_image.trim();
    if profile_trimmed.is_empty() || requested_trimmed.is_empty() {
        return false;
    }

    let Ok(requested_iter) = ReferenceIter::new(requested_trimmed, image_registries) else {
        return false;
    };
    let requested_repos: Vec<(String, String)> = requested_iter
        .filter(|reference| {
            reference
                .digest()
                .is_some_and(|digest| digest.starts_with("sha256:"))
        })
        .map(|reference| {
            (
                reference.registry().to_string(),
                reference.repository().to_string(),
            )
        })
        .collect();
    if requested_repos.is_empty() {
        return false;
    }

    let Ok(profile_iter) = ReferenceIter::new(profile_trimmed, image_registries) else {
        return false;
    };
    // Only tag/untagged profiles may match a `@sha256:` request by repository.
    // An explicit digest profile must never match a different digest.
    let profile_repos: Vec<(String, String)> = profile_iter
        .filter(|reference| reference.digest().is_none())
        .map(|reference| {
            (
                reference.registry().to_string(),
                reference.repository().to_string(),
            )
        })
        .collect();
    if profile_repos.is_empty() {
        return false;
    }

    profile_repos
        .iter()
        .any(|candidate| requested_repos.contains(candidate))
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
            kernel: None,
            security_enabled: true,
            profiles,
        }
    }

    fn default_profile(image: &str) -> AppSnapshotProfile {
        AppSnapshotProfile {
            image: image.to_string(),
            cpus: f64::from(vm_defaults::DEFAULT_CPUS),
            memory_mib: vm_defaults::DEFAULT_MEMORY_MIB,
            disk_size_gb: None,
            max_cpus: None,
            boot_memory_limit_mib: None,
            network_enabled: false,
            nested_virtualization: false,
            warmup_cmd: None,
            warmup_timeout_secs: None,
        }
    }

    #[test]
    fn boxlite_options_default_has_no_app_snapshots_field() {
        let options = BoxliteOptions {
            home_dir: PathBuf::from("/tmp/boxlite-test"),
            ..Default::default()
        };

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
            max_cpus: Some(4),
            boot_memory_limit_mib: Some(8192),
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
                "max_cpus": 4,
                "boot_memory_limit_mib": 8192,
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
        assert!(default.security_enabled);
        assert!(default.kernel.is_none());
        assert!(default.profiles.is_empty());

        let temp = TempDir::new().unwrap();
        let explicit = AppSnapshotConfig {
            enabled: true,
            dir: Some(temp.path().join("templates")),
            kernel: Some(temp.path().join("vmlinux")),
            security_enabled: false,
            profiles: vec![AppSnapshotProfile {
                image: "python:3.12-slim".to_string(),
                cpus: 2.0,
                memory_mib: 512,
                disk_size_gb: None,
                max_cpus: Some(4),
                boot_memory_limit_mib: Some(4096),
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
        assert_eq!(
            resolved.effective_prepare_options().security,
            SecurityOptions::disabled()
        );
        assert_eq!(
            resolved.effective_prepare_options().kernel,
            Some(temp.path().join("vmlinux"))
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
                ..Default::default()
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
                cpus: 2.0,
                max_cpus: Some(1),
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                max_cpus: Some(65),
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                memory_mib: 0,
                ..default_profile("alpine:latest")
            }]))),
            AppSnapshotConfig::resolve(Some(enabled_config(vec![AppSnapshotProfile {
                memory_mib: 512,
                boot_memory_limit_mib: Some(256),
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
                max_cpus: Some(4),
                boot_memory_limit_mib: Some(8192),
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                max_cpus: Some(8),
                boot_memory_limit_mib: Some(16384),
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                max_cpus: None,
                boot_memory_limit_mib: Some(8192),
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

        let dup_limits = enabled_config(vec![
            AppSnapshotProfile {
                max_cpus: Some(4),
                boot_memory_limit_mib: Some(8192),
                ..default_profile("alpine:latest")
            },
            AppSnapshotProfile {
                max_cpus: Some(4),
                boot_memory_limit_mib: Some(8192),
                ..default_profile("alpine:latest")
            },
        ]);
        assert!(matches!(
            dup_limits.validate_unique_profiles(&[]),
            Err(BoxliteError::Config(_))
        ));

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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            max_cpus: None,
            boot_memory_limit_mib: None,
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
    fn matches_box_enforces_exact_boot_limits_and_coexistence() {
        let unlimited = default_profile("alpine:latest");
        let plan_default = AppSnapshotProfile {
            max_cpus: Some(4),
            boot_memory_limit_mib: Some(8192),
            ..default_profile("alpine:latest")
        };
        let plan_large = AppSnapshotProfile {
            max_cpus: Some(8),
            boot_memory_limit_mib: Some(16384),
            ..default_profile("alpine:latest")
        };
        let mem_only = AppSnapshotProfile {
            max_cpus: None,
            boot_memory_limit_mib: Some(8192),
            ..default_profile("alpine:latest")
        };
        let cfg = enabled_config(vec![
            unlimited.clone(),
            plan_default.clone(),
            plan_large.clone(),
            mem_only.clone(),
        ]);
        assert!(cfg.validate_unique_profiles(&[]).is_ok());

        let base = image_box("alpine:latest");
        assert_eq!(cfg.find_matching_profile(&base, &[]), Some(&unlimited));

        let mut with_default_limits = base.clone();
        with_default_limits.max_cpus = Some(4);
        with_default_limits.advanced.boot_memory_limit_mib = Some(8192);
        assert_eq!(
            cfg.find_matching_profile(&with_default_limits, &[]),
            Some(&plan_default)
        );
        assert!(cfg.matches_box(&with_default_limits, &[]));

        let mut with_large_limits = base.clone();
        with_large_limits.max_cpus = Some(8);
        with_large_limits.advanced.boot_memory_limit_mib = Some(16384);
        assert_eq!(
            cfg.find_matching_profile(&with_large_limits, &[]),
            Some(&plan_large)
        );

        let mut with_mem_only = base.clone();
        with_mem_only.advanced.boot_memory_limit_mib = Some(8192);
        assert_eq!(
            cfg.find_matching_profile(&with_mem_only, &[]),
            Some(&mem_only)
        );

        let mut mismatch_cpu = base.clone();
        mismatch_cpu.max_cpus = Some(2);
        mismatch_cpu.advanced.boot_memory_limit_mib = Some(8192);
        assert!(!AppSnapshotConfig::has_container_overrides(&mismatch_cpu));
        assert!(cfg.find_matching_profile(&mismatch_cpu, &[]).is_none());
        assert!(!cfg.matches_box(&mismatch_cpu, &[]));

        let mut mismatch_mem = base;
        mismatch_mem.max_cpus = Some(4);
        mismatch_mem.advanced.boot_memory_limit_mib = Some(4096);
        assert!(cfg.find_matching_profile(&mismatch_mem, &[]).is_none());
        assert!(!cfg.matches_box(&mismatch_mem, &[]));
    }

    #[test]
    fn image_repo_matches_supports_same_repo_sha256_and_orders_exact_first() {
        const DIGEST_A: &str =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        const DIGEST_B: &str =
            "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        let profile_v1 = "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0";
        let requested_digest = format!("ghcr.io/boxlite-ai/boxlite-agent-node@{DIGEST_A}");
        let requested_other_tag = "ghcr.io/boxlite-ai/boxlite-agent-node:v0.2.0";
        let requested_other_repo = format!("ghcr.io/boxlite-ai/other-agent@{DIGEST_A}");
        let requested_sha512 = format!(
            "ghcr.io/boxlite-ai/boxlite-agent-node@sha512:{}",
            "0".repeat(128)
        );

        assert!(image_repo_matches(profile_v1, profile_v1, &[]));
        assert!(image_repo_matches(profile_v1, &requested_digest, &[]));
        assert!(!image_repo_matches(profile_v1, requested_other_tag, &[]));
        assert!(!image_repo_matches(profile_v1, &requested_other_repo, &[]));
        assert!(!image_repo_matches(profile_v1, &requested_sha512, &[]));

        // Unqualified profile + qualified digest share canonical docker.io repo.
        assert!(image_repo_matches(
            "alpine",
            &format!("docker.io/library/alpine@{DIGEST_A}"),
            &[]
        ));
        assert!(image_repo_matches(
            "alpine",
            &format!("docker.io/library/alpine@{DIGEST_A}"),
            &["ghcr.io".to_string(), "docker.io".to_string()]
        ));

        // Exact digest profile matches itself, never a different digest in the same repo.
        assert!(image_repo_matches(
            &format!("ghcr.io/boxlite-ai/boxlite-agent-node@{DIGEST_A}"),
            &requested_digest,
            &[]
        ));
        assert!(!image_repo_matches(
            &format!("ghcr.io/boxlite-ai/boxlite-agent-node@{DIGEST_B}"),
            &requested_digest,
            &[]
        ));

        // Exact digest profile is ordered ahead of tag-based same-repo fallback;
        // conflicting explicit-digest profile is excluded entirely.
        let tag_profile = default_profile(profile_v1);
        let exact_profile =
            default_profile(&format!("ghcr.io/boxlite-ai/boxlite-agent-node@{DIGEST_A}"));
        let other_digest_profile =
            default_profile(&format!("ghcr.io/boxlite-ai/boxlite-agent-node@{DIGEST_B}"));
        let cfg = enabled_config(vec![
            tag_profile.clone(),
            other_digest_profile,
            exact_profile.clone(),
        ]);

        let opts = image_box(&requested_digest);
        let matches = cfg.find_matching_profiles(&opts, &[]);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0], &exact_profile);
        assert_eq!(matches[1], &tag_profile);
        assert!(cfg.matches_box(&opts, &[]));
    }

    #[test]
    fn from_env_str_parses_defaults_and_fails_open() {
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("0"),
            Some("false"),
            Some("FALSE"),
            Some("off"),
            Some(" Off "),
        ] {
            assert_eq!(
                AppSnapshotConfig::from_env_str(raw, Some("/tmp/vmlinux")),
                AppSnapshotConfig::default(),
                "expected disabled for {raw:?}"
            );
        }

        let explicit_disabled =
            r#"{"enabled":false,"profiles":[{"image":"alpine","cpus":1,"memory_mib":256}]}"#;
        assert_eq!(
            AppSnapshotConfig::from_env_str(Some(explicit_disabled), None),
            AppSnapshotConfig::default()
        );

        let empty_profiles = r#"{"enabled":true,"profiles":[]}"#;
        assert_eq!(
            AppSnapshotConfig::from_env_str(Some(empty_profiles), None),
            AppSnapshotConfig::default()
        );

        // Omitted enabled/security_enabled default to true; kernel falls back to env.
        let minimal = r#"{
            "profiles": [{
                "image": "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
                "cpus": 1,
                "memory_mib": 256,
                "disk_size_gb": 10,
                "max_cpus": 4,
                "boot_memory_limit_mib": 8192,
                "network_enabled": true
            }]
        }"#;
        let parsed =
            AppSnapshotConfig::from_env_str(Some(minimal), Some("  /opt/kernel/vmlinux  "));
        assert!(parsed.enabled);
        assert!(parsed.security_enabled);
        assert_eq!(parsed.kernel, Some(PathBuf::from("/opt/kernel/vmlinux")));
        assert_eq!(parsed.profiles.len(), 1);
        assert_eq!(parsed.profiles[0].max_cpus, Some(4));
        assert_eq!(parsed.profiles[0].boot_memory_limit_mib, Some(8192));
        assert_eq!(
            parsed.effective_prepare_options().security,
            SecurityOptions::default()
        );

        // Explicit kernel overrides fallback; explicit security_enabled=false disables jailer.
        let explicit = r#"{
            "kernel": "/custom/vmlinux",
            "security_enabled": false,
            "profiles": [{
                "image": "alpine:latest",
                "cpus": 1,
                "memory_mib": 256
            }]
        }"#;
        let parsed_explicit =
            AppSnapshotConfig::from_env_str(Some(explicit), Some("/fallback/vmlinux"));
        assert!(parsed_explicit.enabled);
        assert!(!parsed_explicit.security_enabled);
        assert_eq!(
            parsed_explicit.kernel,
            Some(PathBuf::from("/custom/vmlinux"))
        );
        assert_eq!(
            parsed_explicit.effective_prepare_options().security,
            SecurityOptions::disabled()
        );

        // Blank fallback kernel is ignored.
        let parsed_blank_fallback = AppSnapshotConfig::from_env_str(Some(minimal), Some("   "));
        assert!(parsed_blank_fallback.enabled);
        assert_eq!(parsed_blank_fallback.kernel, None);

        // Malformed JSON, positional JSON arrays, and invalid fields fail open without errors.
        for bad in [
            "{not-json",
            r#"[true, null, null, false, []]"#,
            r#"{"profiles":[["alpine:latest", 1, 256]]}"#,
            r#"{"profiles":{"image":"alpine:latest","cpus":1,"memory_mib":256}}"#,
            r#"{"unknown":true,"profiles":[{"image":"alpine","cpus":1,"memory_mib":256}]}"#,
            r#"{"dir":"relative/path","profiles":[{"image":"alpine","cpus":1,"memory_mib":256}]}"#,
            r#"{"profiles":[{"image":"alpine","cpus":2,"memory_mib":256,"max_cpus":1}]}"#,
            r#"{"profiles":[{"image":"alpine","cpus":1,"memory_mib":512,"boot_memory_limit_mib":256}]}"#,
            r#"{"profiles":[{"image":"alpine","cpus":1,"memory_mib":256,"disk_size_gb":18446744073709551615}]}"#,
        ] {
            assert_eq!(
                AppSnapshotConfig::from_env_str(Some(bad), None),
                AppSnapshotConfig::default(),
                "expected fail-open disabled for {bad}"
            );
        }

        // Blank/whitespace kernel falls back to BOXLITE_NATIVE_KERNEL_PATH.
        for empty_kernel in [r#""""#, r#""   ""#] {
            let json = format!(
                r#"{{"kernel":{empty_kernel},"profiles":[{{"image":"alpine:latest","cpus":1,"memory_mib":256}}]}}"#
            );
            let parsed = AppSnapshotConfig::from_env_str(Some(&json), Some("/fallback/vmlinux"));
            assert!(parsed.enabled);
            assert_eq!(parsed.kernel, Some(PathBuf::from("/fallback/vmlinux")));
        }
    }

    #[test]
    fn from_env_with_reads_snapshot_and_kernel_fallback_without_mutating_env() {
        let parsed = AppSnapshotConfig::from_env_with(|key| match key {
            BOXLITE_APP_SNAPSHOTS => {
                Some(r#"{"profiles":[{"image":"alpine:latest","cpus":1,"memory_mib":256}]}"#.into())
            }
            BOXLITE_NATIVE_KERNEL_PATH => Some("/tmp/env-fallback-vmlinux".into()),
            _ => None,
        });
        assert!(parsed.enabled);
        assert!(parsed.security_enabled);
        assert_eq!(
            parsed.kernel,
            Some(PathBuf::from("/tmp/env-fallback-vmlinux"))
        );

        let bad_json = AppSnapshotConfig::from_env_with(|key| match key {
            BOXLITE_APP_SNAPSHOTS => Some("{invalid-json".into()),
            _ => None,
        });
        assert_eq!(bad_json, AppSnapshotConfig::default());

        let array_bypass = AppSnapshotConfig::from_env_with(|key| match key {
            BOXLITE_APP_SNAPSHOTS => {
                Some(r#"[true, null, null, false, [["alpine:latest", 1, 256]]]"#.into())
            }
            _ => None,
        });
        assert_eq!(array_bypass, AppSnapshotConfig::default());
    }

    #[test]
    fn runtime_init_fails_open_on_duplicate_profiles_without_mutating_env() {
        use crate::runtime::rt_impl::RuntimeImpl;

        let temp = TempDir::new().unwrap();
        let dup_cfg = AppSnapshotConfig::from_env_str(
            Some(
                r#"{"profiles":[{"image":"alpine","cpus":1,"memory_mib":256},{"image":"docker.io/library/alpine:latest","cpus":1,"memory_mib":256}]}"#,
            ),
            None,
        );
        assert!(dup_cfg.enabled);
        let rt_dup = RuntimeImpl::initialize_with_app_snapshots_fail_open_for_test(
            BoxliteOptions {
                home_dir: temp.path().join("dup"),
                ..Default::default()
            },
            dup_cfg,
        );
        assert!(rt_dup.is_ok(), "duplicate profiles must fail-open");
        assert!(!rt_dup.unwrap().app_snapshots().enabled);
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
        let disabled_default = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: home1,
                ..Default::default()
            },
            Some(AppSnapshotConfig {
                enabled: false,
                dir: None,
                profiles: Vec::new(),
                ..Default::default()
            }),
        );
        assert!(
            disabled_default.is_ok(),
            "disabled default app_snapshots must allow conflicting <home>/app-snapshots symlink"
        );

        let (_t2, home2, _layout2) = make_home();
        let enabled_default = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: home2,
                ..Default::default()
            },
            Some(enabled_config(vec![default_profile("alpine:latest")])),
        );
        assert!(
            matches!(enabled_default, Err(BoxliteError::Config(_))),
            "enabled app_snapshots must still reject conflicting <home>/app-snapshots symlink"
        );

        let (_t3, home3, layout3) = make_home();
        let disabled_explicit = RuntimeImpl::new_for_test_with_app_snapshots(
            BoxliteOptions {
                home_dir: home3,
                ..Default::default()
            },
            Some(AppSnapshotConfig {
                enabled: false,
                dir: Some(layout3.temp_dir().join("sub")),
                profiles: Vec::new(),
                ..Default::default()
            }),
        );
        assert!(
            matches!(disabled_explicit, Err(BoxliteError::Config(_))),
            "explicit app_snapshots.dir must still reject layout overlap even when disabled"
        );
    }
}
