//! Configuration for Boxlite.

use crate::runtime::constants::envs as const_envs;
use crate::runtime::layout::dirs as const_dirs;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use dirs::home_dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime::advanced_options::AdvancedBoxOptions;
use crate::runtime::constants::vm_defaults::MAX_CPUS;
use std::fmt;

// ============================================================================
// Runtime Options
// ============================================================================
/// Configuration options for BoxliteRuntime.
///
/// Users can create it with defaults and modify fields as needed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoxliteOptions {
    #[serde(default = "default_home_dir")]
    pub home_dir: PathBuf,
    /// OCI registry configuration for image pulls.
    ///
    /// Use this to configure registry transport, TLS verification, auth, and
    /// whether the registry participates in unqualified image resolution.
    ///
    /// - Empty list (default): Uses docker.io as the implicit default for
    ///   unqualified references
    /// - `search = true`: Includes the registry when resolving unqualified
    ///   image references
    /// - Fully qualified refs (e.g., `"quay.io/foo"`) use the matching
    ///   registry entry for transport, TLS, and auth
    ///
    /// # Example
    ///
    /// ```ignore
    /// BoxliteOptions {
    ///     image_registries: vec![
    ///         ImageRegistry::https("ghcr.io/myorg").with_search(true),
    ///         ImageRegistry::https("docker.io").with_search(true),
    ///     ],
    ///     ..Default::default()
    /// }
    /// // "alpine" tries ghcr.io/myorg/alpine, then docker.io/alpine
    /// ```
    #[serde(default)]
    pub image_registries: Vec<ImageRegistry>,
    /// Proxy for image pulls.
    ///
    /// `None` (default) keeps reading `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`,
    /// and `NO_PROXY` from the process environment. Box traffic never uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_registry_proxy: Option<ImageRegistryProxy>,
    /// Maximum number of boxes in this runtime that may concurrently execute
    /// the VM startup/readiness critical section (`VmmSpawnTask` -> `GuestConnectTask`).
    ///
    /// `None` (default) derives the limit from host CPU count clamped to `1..=32`
    /// (falling back to `4` if host parallelism cannot be queried).
    /// Setting `Some(0)` or a value above [`tokio::sync::Semaphore::MAX_PERMITS`]
    /// is invalid and fails runtime initialization with [`BoxliteError::Config`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_starts: Option<usize>,
    /// Timeout waiting for a newly spawned guest VM to signal readiness.
    ///
    /// `None` (default) uses [`DEFAULT_GUEST_READY_TIMEOUT`] (30 seconds).
    /// Time spent queued behind `max_concurrent_starts` is not counted toward
    /// this timeout. Setting `Some(Duration::ZERO)` is invalid and fails runtime
    /// initialization with [`BoxliteError::Config`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_ready_timeout: Option<Duration>,
}

/// Default timeout waiting for a guest VM to signal readiness after spawn.
pub const DEFAULT_GUEST_READY_TIMEOUT: Duration = Duration::from_secs(30);

impl BoxliteOptions {
    /// Default concurrency limit for simultaneous VM starts when
    /// `max_concurrent_starts` is `None`.
    pub fn default_max_concurrent_starts() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 32)
    }

    /// Resolve `max_concurrent_starts`, returning [`BoxliteError::Config`] if set to `Some(0)`
    /// or above [`tokio::sync::Semaphore::MAX_PERMITS`].
    pub fn resolve_max_concurrent_starts(&self) -> BoxliteResult<usize> {
        match self.max_concurrent_starts {
            Some(0) => Err(BoxliteError::Config(
                "max_concurrent_starts must be at least 1".into(),
            )),
            Some(n) if n > tokio::sync::Semaphore::MAX_PERMITS => {
                Err(BoxliteError::Config(format!(
                    "max_concurrent_starts ({n}) exceeds maximum supported limit ({})",
                    tokio::sync::Semaphore::MAX_PERMITS
                )))
            }
            Some(n) => Ok(n),
            None => Ok(Self::default_max_concurrent_starts()),
        }
    }

    /// Resolve `guest_ready_timeout`, returning [`BoxliteError::Config`] if set to zero.
    pub fn resolve_guest_ready_timeout(&self) -> BoxliteResult<Duration> {
        match self.guest_ready_timeout {
            Some(timeout) if timeout.is_zero() => Err(BoxliteError::Config(
                "guest_ready_timeout must be greater than zero".into(),
            )),
            Some(timeout) => Ok(timeout),
            None => Ok(DEFAULT_GUEST_READY_TIMEOUT),
        }
    }
}

/// Proxy settings for the registry requests made while pulling images.
///
/// Setting `http_proxy` or `https_proxy` replaces every proxy environment
/// variable, `NO_PROXY` included. Invalid settings fail runtime creation.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRegistryProxy {
    /// Proxy URL (`http://` or `https://`) for `RegistryTransport::Http` registries.
    pub http_proxy: Option<String>,
    /// Proxy URL (`http://` or `https://`) for `RegistryTransport::Https` registries.
    pub https_proxy: Option<String>,
    /// Comma-separated hosts, domains, IPs, or CIDRs that bypass the proxy.
    pub no_proxy: Option<String>,
}

impl fmt::Debug for ImageRegistryProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |url: &Option<String>| url.as_deref().map(redact_url_credentials);
        f.debug_struct("ImageRegistryProxy")
            .field("http_proxy", &redact(&self.http_proxy))
            .field("https_proxy", &redact(&self.https_proxy))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// Mask everything between `scheme://` and the last `@`, such as `user:password@`.
fn redact_url_credentials(url: &str) -> String {
    let start = url.find("://").map_or(0, |i| i + "://".len());
    match url.rfind('@') {
        Some(at) if at >= start => format!("{}***{}", &url[..start], &url[at..]),
        _ => url.to_string(),
    }
}

/// Registry host configuration for OCI image pulls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRegistry {
    /// Registry host name, optionally including a port. Do not include a URL scheme.
    pub host: String,
    /// Transport to use when contacting this registry.
    #[serde(default)]
    pub transport: RegistryTransport,
    /// Disable TLS certificate and hostname verification for HTTPS registries.
    #[serde(default)]
    pub skip_verify: bool,
    /// Include this host when resolving unqualified image references.
    #[serde(default)]
    pub search: bool,
    /// Authentication credentials for this registry.
    #[serde(default)]
    pub auth: ImageRegistryAuth,
}

impl ImageRegistry {
    pub fn https(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            transport: RegistryTransport::Https,
            skip_verify: false,
            search: false,
            auth: ImageRegistryAuth::Anonymous,
        }
    }

    pub fn http(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            transport: RegistryTransport::Http,
            skip_verify: false,
            search: false,
            auth: ImageRegistryAuth::Anonymous,
        }
    }

    pub fn with_skip_verify(mut self, skip_verify: bool) -> Self {
        self.skip_verify = skip_verify;
        self
    }

    pub fn with_search(mut self, search: bool) -> Self {
        self.search = search;
        self
    }

    pub fn with_basic_auth(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.auth = ImageRegistryAuth::Basic {
            username: username.into(),
            password: password.into(),
        };
        self
    }

    pub fn with_bearer_auth(mut self, token: impl Into<String>) -> Self {
        self.auth = ImageRegistryAuth::Bearer {
            token: token.into(),
        };
        self
    }
}

/// Transport used for OCI registry requests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistryTransport {
    #[default]
    Https,
    Http,
}

/// Authentication for an OCI registry host.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageRegistryAuth {
    #[default]
    Anonymous,
    Basic {
        username: String,
        password: String,
    },
    Bearer {
        token: String,
    },
}

impl fmt::Debug for ImageRegistryAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => f.write_str("Anonymous"),
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &"***")
                .finish(),
            Self::Bearer { .. } => f.debug_struct("Bearer").field("token", &"***").finish(),
        }
    }
}

fn default_home_dir() -> PathBuf {
    std::env::var(const_envs::BOXLITE_HOME)
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let mut path = home_dir().unwrap_or_else(|| PathBuf::from("."));
            path.push(const_dirs::BOXLITE_DIR);
            path
        })
}

impl Default for BoxliteOptions {
    fn default() -> Self {
        Self {
            home_dir: default_home_dir(),
            image_registries: Vec::new(),
            image_registry_proxy: None,
            max_concurrent_starts: None,
            guest_ready_timeout: None,
        }
    }
}

#[cfg(test)]
mod registry_options_tests {
    use super::*;
    use serde_json::json;

    fn test_registry_password() -> String {
        String::from_utf8(vec![115, 101, 99, 114, 101, 116]).unwrap()
    }

    fn test_bearer_token() -> String {
        String::from_utf8(vec![111, 112, 97, 113, 117, 101]).unwrap()
    }

    #[test]
    fn options_deserialize_structured_image_registries() {
        let password = test_registry_password();
        let token = test_bearer_token();
        let json = json!({
            "home_dir": "/tmp/boxlite-test",
            "image_registries": [
                {"host": "ghcr.io", "search": true},
                {
                    "host": "registry.local:5000",
                    "transport": "http",
                    "skip_verify": true,
                    "search": true,
                    "auth": {
                        "type": "basic",
                        "username": "alice",
                        "password": password.clone(),
                    }
                },
                {
                    "host": "registry.example.com",
                    "auth": {
                        "type": "bearer",
                        "token": token.clone(),
                    }
                }
            ]
        })
        .to_string();

        let options: BoxliteOptions = serde_json::from_str(&json).unwrap();

        assert_eq!(options.home_dir, PathBuf::from("/tmp/boxlite-test"));
        assert_eq!(
            options.image_registries,
            vec![
                ImageRegistry::https("ghcr.io").with_search(true),
                ImageRegistry::http("registry.local:5000")
                    .with_skip_verify(true)
                    .with_search(true)
                    .with_basic_auth("alice", password),
                ImageRegistry::https("registry.example.com").with_bearer_auth(token),
            ]
        );
    }

    #[test]
    fn image_registry_proxy_rejects_docker_spelling() {
        // Docker's daemon.json spells it `https-proxy`; ignoring that key would
        // leave pulls on the environment proxy without a word.
        let config = json!({ "image_registry_proxy": { "https-proxy": "http://proxy:3128" } });
        assert!(serde_json::from_value::<BoxliteOptions>(config).is_err());
    }

    #[test]
    fn image_registry_proxy_debug_masks_credentials() {
        let password = test_registry_password();
        let url = format!("http://alice:{password}@proxy.corp:3128");
        let config = json!({ "image_registry_proxy": { "https_proxy": url } });
        let options: BoxliteOptions = serde_json::from_value(config).unwrap();

        let debug = format!("{options:?}");
        assert!(debug.contains("http://***@proxy.corp:3128"), "{debug}");
        assert!(!debug.contains(&password), "{debug}");
    }

    #[test]
    fn options_reject_legacy_string_image_registries() {
        let result =
            serde_json::from_str::<BoxliteOptions>(r#"{"image_registries": ["docker.io"]}"#);

        assert!(result.is_err());
    }

    #[test]
    fn options_serialize_structured_image_registries() {
        let password = test_registry_password();
        let token = test_bearer_token();
        let options = BoxliteOptions {
            home_dir: PathBuf::from("/tmp/boxlite-test"),
            image_registries: vec![
                ImageRegistry::http("registry.local:5000")
                    .with_skip_verify(true)
                    .with_search(true)
                    .with_basic_auth("alice", password.as_str()),
                ImageRegistry::https("registry.example.com").with_bearer_auth(token.as_str()),
            ],
            ..Default::default()
        };

        let value = serde_json::to_value(options).unwrap();

        assert_eq!(
            value,
            json!({
                "home_dir": "/tmp/boxlite-test",
                "image_registries": [
                    {
                        "host": "registry.local:5000",
                        "transport": "http",
                        "skip_verify": true,
                        "search": true,
                        "auth": {
                            "type": "basic",
                            "username": "alice",
                            "password": password
                        }
                    },
                    {
                        "host": "registry.example.com",
                        "transport": "https",
                        "skip_verify": false,
                        "search": false,
                        "auth": {
                            "type": "bearer",
                            "token": token
                        }
                    }
                ]
            })
        );
    }

    #[test]
    fn image_registry_debug_redacts_credentials() {
        let password = test_registry_password();
        let token = test_bearer_token();
        let basic = format!(
            "{:?}",
            ImageRegistry::https("registry.example.com")
                .with_basic_auth("alice", password.as_str())
        );
        let bearer = format!(
            "{:?}",
            ImageRegistry::https("registry.example.com").with_bearer_auth(token.as_str())
        );

        assert!(basic.contains("alice"));
        assert!(!basic.contains(&password));
        assert!(!bearer.contains(&token));
    }

    #[test]
    fn startup_options_defaults_and_serde_roundtrip() {
        let default_opts = BoxliteOptions::default();
        assert_eq!(default_opts.max_concurrent_starts, None);
        assert_eq!(default_opts.guest_ready_timeout, None);

        let expected_default_concurrency = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 32);
        assert_eq!(
            default_opts.resolve_max_concurrent_starts().unwrap(),
            expected_default_concurrency
        );
        assert!((1..=32).contains(&BoxliteOptions::default_max_concurrent_starts()));
        assert_eq!(
            default_opts.resolve_guest_ready_timeout().unwrap(),
            DEFAULT_GUEST_READY_TIMEOUT
        );
        assert_eq!(DEFAULT_GUEST_READY_TIMEOUT, Duration::from_secs(30));

        // None fields must be omitted when serializing.
        let serialized_default = serde_json::to_value(&default_opts).unwrap();
        assert!(serialized_default.get("max_concurrent_starts").is_none());
        assert!(serialized_default.get("guest_ready_timeout").is_none());

        // Explicit non-zero values serialize and deserialize cleanly.
        let custom_opts = BoxliteOptions {
            max_concurrent_starts: Some(8),
            guest_ready_timeout: Some(Duration::from_secs(90)),
            ..Default::default()
        };
        assert_eq!(custom_opts.resolve_max_concurrent_starts().unwrap(), 8);
        assert_eq!(
            custom_opts.resolve_guest_ready_timeout().unwrap(),
            Duration::from_secs(90)
        );
        let serialized_custom = serde_json::to_value(&custom_opts).unwrap();
        assert_eq!(serialized_custom["max_concurrent_starts"], json!(8));
        assert!(serialized_custom.get("guest_ready_timeout").is_some());

        let roundtrip: BoxliteOptions = serde_json::from_value(serialized_custom).unwrap();
        assert_eq!(roundtrip.max_concurrent_starts, Some(8));
        assert_eq!(roundtrip.guest_ready_timeout, Some(Duration::from_secs(90)));
    }

    #[test]
    fn startup_options_reject_zero_values() {
        let zero_concurrency = BoxliteOptions {
            max_concurrent_starts: Some(0),
            ..Default::default()
        };
        assert!(matches!(
            zero_concurrency.resolve_max_concurrent_starts(),
            Err(BoxliteError::Config(_))
        ));

        let zero_timeout = BoxliteOptions {
            guest_ready_timeout: Some(Duration::ZERO),
            ..Default::default()
        };
        assert!(matches!(
            zero_timeout.resolve_guest_ready_timeout(),
            Err(BoxliteError::Config(_))
        ));

        // RuntimeImpl::new_for_test must also reject invalid startup options early.
        let dir = tempfile::tempdir().unwrap();
        let bad_concurrency_rt =
            crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
                home_dir: dir.path().join("bad-concurrency"),
                max_concurrent_starts: Some(0),
                ..Default::default()
            });
        assert!(matches!(bad_concurrency_rt, Err(BoxliteError::Config(_))));

        let bad_timeout_rt = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("bad-timeout"),
            guest_ready_timeout: Some(Duration::ZERO),
            ..Default::default()
        });
        assert!(matches!(bad_timeout_rt, Err(BoxliteError::Config(_))));

        // Custom valid values propagate to RuntimeImpl.
        let good_rt = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("good-rt"),
            max_concurrent_starts: Some(5),
            guest_ready_timeout: Some(Duration::from_secs(45)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(good_rt.startup_semaphore.available_permits(), 5);
        assert_eq!(good_rt.guest_ready_timeout, Duration::from_secs(45));
    }

    #[test]
    fn startup_options_enforce_semaphore_max_permits_bound() {
        let max_permits = tokio::sync::Semaphore::MAX_PERMITS;

        let at_limit = BoxliteOptions {
            max_concurrent_starts: Some(max_permits),
            ..Default::default()
        };
        assert_eq!(
            at_limit.resolve_max_concurrent_starts().unwrap(),
            max_permits
        );

        let dir = tempfile::tempdir().unwrap();
        let at_limit_rt = crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
            home_dir: dir.path().join("at-limit"),
            max_concurrent_starts: Some(max_permits),
            ..Default::default()
        })
        .expect("Semaphore::MAX_PERMITS must initialize RuntimeImpl cleanly");
        assert_eq!(
            at_limit_rt.startup_semaphore.available_permits(),
            max_permits
        );

        for invalid in [max_permits + 1, usize::MAX] {
            let over_limit = BoxliteOptions {
                max_concurrent_starts: Some(invalid),
                ..Default::default()
            };
            assert!(
                matches!(
                    over_limit.resolve_max_concurrent_starts(),
                    Err(BoxliteError::Config(_))
                ),
                "expected Config error for max_concurrent_starts={invalid}"
            );

            let over_limit_rt =
                crate::runtime::rt_impl::RuntimeImpl::new_for_test(BoxliteOptions {
                    home_dir: dir.path().join(format!("over-limit-{invalid}")),
                    max_concurrent_starts: Some(invalid),
                    ..Default::default()
                });
            assert!(
                matches!(over_limit_rt, Err(BoxliteError::Config(_))),
                "RuntimeImpl must return Config error (not panic) for max_concurrent_starts={invalid}"
            );
        }
    }
}

/// Box options with inline secret values. Use [`BoxOptions::with_secret_reference`] to
/// include hosted organization secrets when creating a box.
pub type BoxOptions = CreateBoxOptions<Vec<Secret>>;

/// Box creation options with an ordered list of secret entries.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(
    rename = "BoxOptions",
    default = "CreateBoxOptions::defaults",
    bound(deserialize = "S: Default + serde::Deserialize<'de>")
)]
pub struct CreateBoxOptions<S = SecretBindings> {
    /// CPU allocation; fractional values require a Linux execution host.
    /// For REST runtimes, this requirement applies to the server.
    #[serde(serialize_with = "super::cpu_count::serialize_optional")]
    pub cpus: Option<f64>,
    pub memory_mib: Option<u32>,
    /// Requested virtual capacity of the container rootfs at creation, in GiB.
    ///
    /// A new sparse COW disk is at least as large as the base image.
    pub disk_size_gb: Option<u64>,

    pub working_dir: Option<String>,
    pub env: Vec<(String, String)>,
    pub rootfs: RootfsSpec,
    pub volumes: Vec<VolumeSpec>,
    /// Typed mounts, kept apart from `volumes` so the `-v` shorthand keeps its
    /// meaning. A runtime refuses the mounts it does not take rather than
    /// dropping them.
    pub mounts: Vec<MountSpec>,
    pub network: NetworkSpec,
    /// Inbound reachability of the services this box exposes. A sibling of
    /// `network` rather than a field inside it: the two directions are
    /// independent, and `network` keeps its pre-split meaning (egress
    /// only). Same type as `network` — both directions have identical
    /// shape. Defaults to `Disabled`, unlike `network`.
    #[serde(default = "NetworkSpec::disabled")]
    pub inbound_network: NetworkSpec,
    /// Explicit host publication for the local runtime.
    ///
    /// Remote runtimes reject port mappings; use a box network tunnel for
    /// portable local/remote access to a guest service.
    pub ports: Vec<PortSpec>,
    /// Automatically remove the box when stopped.
    ///
    /// Deprecated: use [`BoxOptions::auto_delete`]. When `auto_delete` is set,
    /// it takes precedence over this field. REST runtimes do not transmit this
    /// legacy field and preserve the remote server's lifecycle defaults.
    #[deprecated(note = "use auto_delete instead")]
    #[serde(default = "default_auto_remove")]
    pub auto_remove: bool,

    /// Idle time in seconds before AutoStop. `Some(0)` disables AutoStop.
    /// Only REST runtimes implement AutoStop; local runtimes return
    /// `Unsupported`.
    #[serde(default)]
    pub auto_stop: Option<u32>,

    /// Time in seconds after a successful stop before AutoDelete.
    ///
    /// - `Some(0)`: keep the box after stop.
    /// - `Some(n>0)`: REST runtimes delete after `n` seconds; local runtimes
    ///   remove immediately on stop because they have no sweeper.
    /// - `None` (default): local runtimes fall back to deprecated `auto_remove`;
    ///   REST runtimes preserve the remote server's AutoDelete default.
    #[serde(default)]
    pub auto_delete: Option<u32>,

    /// Whether the box should automatically resume when accessed after AutoStop.
    /// `None` lets the runtime/server pick its default (typically `true`).
    #[serde(default)]
    pub auto_resume: Option<bool>,

    /// Whether the box should outlive the process that created it.
    ///
    /// When false (default), the box stops when the runtime that created
    /// it is dropped. Similar to running a process in the foreground.
    ///
    /// When true, the box runs independently and survives the host
    /// process exiting — clean exit, panic, or SIGKILL. A new runtime in
    /// any process can reattach via `runtime.get(box_id)`. The only ways
    /// to stop a detached box are `runtime.get(box_id).stop()` and
    /// `boxlite stop <id>`. Similar to Docker's `-d` (detach) flag.
    #[serde(default = "default_detach")]
    pub detach: bool,

    /// Advanced options for expert users (capabilities, security, mount isolation).
    ///
    /// Defaults are secure — most users can ignore this entirely.
    /// See [`AdvancedBoxOptions`] for details.
    #[serde(default)]
    pub advanced: AdvancedBoxOptions,

    /// Override the image's ENTRYPOINT directive.
    ///
    /// A nonempty value also discards the image's default CMD.
    /// `[]` clears only ENTRYPOINT. Applies on first start and restart.
    /// Use with `cmd` to build the full command:
    ///   Final execution = entrypoint + cmd
    ///
    /// Example: For `docker:dind`, bypass the failing entrypoint script:
    ///   `entrypoint = vec!["dockerd"]`, `cmd = vec!["--iptables=false"]`
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,

    /// Override the image's CMD directive.
    ///
    /// A nonempty value replaces the image's CMD; an empty value is treated as omitted.
    /// Combined with the selected entrypoint to form the main command.
    ///
    /// Example: For `docker:dind` (ENTRYPOINT=["dockerd-entrypoint.sh"]),
    /// setting `cmd = vec!["--iptables=false"]` produces:
    /// `["dockerd-entrypoint.sh", "--iptables=false"]`
    #[serde(default)]
    pub cmd: Option<Vec<String>>,

    /// Username or UID (format: <name|uid>[:<group|gid>]).
    /// If None, uses the image's USER directive (defaults to root).
    #[serde(default)]
    pub user: Option<String>,

    /// Run the box's main command on a PTY rather than pipes (docker `run -t`).
    ///
    /// This is a property of the *box*, not of an attach: the main command is
    /// the container's init, so whether it gets a terminal is decided when the
    /// container is created and cannot be changed by a later client. The
    /// terminal's size is not fixed here — the attaching client sets it, since
    /// a box outlives any one client.
    #[serde(default)]
    pub tty: bool,

    /// Inline secrets and hosted organization secret references, in request order.
    ///
    /// When the box makes an HTTPS request to a host a secret lists, the proxy
    /// overwrites the secret's configured header only if the original request
    /// contains it, including an empty value. Missing headers are not added.
    ///
    /// The placeholder (e.g., `<BOXLITE_SECRET:openai>`) is only a dummy value
    /// for the guest's environment; the real value never enters the VM.
    #[serde(default)]
    pub secrets: S,
}

/// Ordered secrets for a Box creation request that can include organization references.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct SecretBindings {
    pub(crate) entries: Vec<SecretBinding>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) enum SecretBinding {
    #[serde(rename = "secret")]
    Named(String),
    #[serde(untagged)]
    Inline(Secret),
}

impl SecretBindings {
    /// Append a Box-specific value after the existing bindings.
    pub fn push(&mut self, secret: Secret) {
        self.entries.push(SecretBinding::Inline(secret));
    }

    /// Append an organization secret by name after the existing bindings.
    pub fn push_reference(&mut self, name: impl Into<String>) {
        self.entries.push(SecretBinding::Named(name.into()));
    }
}

impl From<Vec<Secret>> for SecretBindings {
    fn from(secrets: Vec<Secret>) -> Self {
        Self {
            entries: secrets.into_iter().map(SecretBinding::Inline).collect(),
        }
    }
}

/// A secret for MITM proxy injection.
///
/// When the guest sends an HTTPS request to one of the listed hosts, the MITM
/// proxy writes `value` only if the original request contains the configured
/// header. An upstream that echoes that header returns the value to the guest,
/// so bind secrets only to trusted hosts.
/// Otherwise the real `value` never enters the guest VM.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Secret {
    /// Human-readable name for this secret (e.g., "openai_api_key").
    pub name: String,
    /// Hosts where this secret should be injected (e.g., ["api.openai.com"]).
    /// Supports exact match and wildcard patterns (e.g., "*.example.com").
    pub hosts: Vec<String>,
    /// Dummy value for the guest's environment (e.g., "<BOXLITE_SECRET:openai>"),
    /// so SDKs that require a key can start. The proxy never parses it.
    pub placeholder: String,
    /// The actual secret value (e.g., "sk-..."). Never enters the VM.
    ///
    /// This field IS serialized (needed for DB persistence and shim config pipe).
    /// Debug/Display impls redact it. GvproxySecretConfig also redacts in Debug.
    /// The serialized config is protected by stdin pipe (no /proc/cmdline) and
    /// DB file permissions.
    pub value: String,
    /// Request header names mapped to templates containing exactly one `{value}`.
    /// Required and non-empty for creation and activation. Optional only so legacy
    /// stored configurations remain readable without inventing a template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
}

impl Secret {
    /// Require explicit injection targets before creation or activation.
    pub(crate) fn require_headers(&self) -> BoxliteResult<&BTreeMap<String, String>> {
        self.headers
            .as_ref()
            .filter(|headers| !headers.is_empty())
            .ok_or_else(|| {
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "secret {:?} has no headers; recreate the box with headers",
                    self.name
                ))
            })
    }
    /// Validate injection targets and rendered values independently of host policy.
    fn validate_headers(&self) -> BoxliteResult<()> {
        use boxlite_shared::errors::BoxliteError;
        let name = &self.name;
        let headers = self.require_headers()?;
        let mut names = std::collections::HashSet::new();
        for (effective, template) in headers.iter() {
            if http::header::HeaderName::from_bytes(effective.as_bytes()).is_err() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} has invalid header name {effective:?}"
                )));
            }

            // Go net/http/httputil reverseproxy.go hopHeaders, plus Host and
            // Content-Length: these control routing, framing, or the connection.
            const FORBIDDEN_HEADERS: [&str; 11] = [
                "host",
                "connection",
                "proxy-connection",
                "proxy-authenticate",
                "proxy-authorization",
                "keep-alive",
                "te",
                "trailer",
                "upgrade",
                "content-length",
                "transfer-encoding",
            ];
            if FORBIDDEN_HEADERS
                .iter()
                .any(|forbidden| effective.eq_ignore_ascii_case(forbidden))
            {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} header cannot be {effective:?}"
                )));
            }
            if !names.insert(effective.to_ascii_lowercase()) {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} has duplicate header names"
                )));
            }
            let Some((prefix, suffix)) = template.split_once("{value}") else {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} template must contain exactly one {{value}}"
                )));
            };
            if prefix.contains(['{', '}']) || suffix.contains(['{', '}']) {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} template must contain exactly one {{value}} and no other braces"
                )));
            }
            // Check the rendered bytes without interpreting braces in the secret.
            if prefix
                .bytes()
                .chain(self.value.bytes())
                .chain(suffix.bytes())
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
            {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} has prohibited control characters in its header value"
                )));
            }
        }
        Ok(())
    }

    /// Environment variable key for this secret's placeholder (e.g., `BOXLITE_SECRET_OPENAI`).
    ///
    /// Sanitizes the name: replaces non-alphanumeric chars with `_`, ensures non-empty.
    pub fn env_key(&self) -> String {
        let sanitized: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        if sanitized.is_empty() {
            return "BOXLITE_SECRET__UNNAMED".to_string();
        }
        format!("BOXLITE_SECRET_{sanitized}")
    }

    /// Environment variable key-value pair: (env_key, placeholder).
    pub fn env_pair(&self) -> (String, String) {
        (self.env_key(), self.placeholder.clone())
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("name", &self.name)
            .field("hosts", &self.hosts)
            .field("placeholder", &self.placeholder)
            .field("headers", &self.headers)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Secret{{name:{}, placeholder:{}, value:[REDACTED]}}",
            self.name, self.placeholder
        )
    }
}

fn default_auto_remove() -> bool {
    true
}

fn default_detach() -> bool {
    false
}

impl Default for BoxOptions {
    fn default() -> Self {
        Self::defaults()
    }
}

impl<S> CreateBoxOptions<S> {
    /// Append a hosted organization secret by name. Multiple calls preserve their order.
    #[must_use]
    pub fn with_secret_reference(self, name: impl Into<String>) -> CreateBoxOptions
    where
        S: Into<SecretBindings>,
    {
        let mut options = self.into_entries();
        options.secrets.push_reference(name);
        options
    }

    #[allow(deprecated)]
    fn defaults() -> Self
    where
        S: Default,
    {
        Self {
            cpus: None,
            memory_mib: None,
            disk_size_gb: None,
            working_dir: None,
            env: Vec::new(),
            rootfs: RootfsSpec::default(),
            volumes: Vec::new(),
            mounts: Vec::new(),
            network: NetworkSpec::default(),
            inbound_network: NetworkSpec::disabled(),
            ports: Vec::new(),
            auto_remove: default_auto_remove(),
            auto_stop: None,
            auto_delete: None,
            auto_resume: None,
            detach: default_detach(),
            advanced: AdvancedBoxOptions::default(),
            entrypoint: None,
            cmd: None,
            user: None,
            tty: false,
            secrets: S::default(),
        }
    }

    #[allow(deprecated)]
    fn split_secrets<T: Default>(self) -> (CreateBoxOptions<T>, S) {
        (
            CreateBoxOptions {
                cpus: self.cpus,
                memory_mib: self.memory_mib,
                disk_size_gb: self.disk_size_gb,
                working_dir: self.working_dir,
                env: self.env,
                rootfs: self.rootfs,
                volumes: self.volumes,
                mounts: self.mounts,
                network: self.network,
                inbound_network: self.inbound_network,
                ports: self.ports,
                auto_remove: self.auto_remove,
                auto_stop: self.auto_stop,
                auto_delete: self.auto_delete,
                auto_resume: self.auto_resume,
                detach: self.detach,
                advanced: self.advanced,
                entrypoint: self.entrypoint,
                cmd: self.cmd,
                user: self.user,
                tty: self.tty,
                secrets: T::default(),
            },
            self.secrets,
        )
    }

    pub(crate) fn into_entries(self) -> CreateBoxOptions
    where
        S: Into<SecretBindings>,
    {
        let (mut options, entries) = self.split_secrets();
        options.secrets = entries.into();
        options
    }

    /// Resolve the modern and deprecated deletion inputs to one policy.
    #[allow(deprecated)]
    pub(crate) fn effective_auto_delete(&self) -> u32 {
        self.auto_delete
            .unwrap_or_else(|| u32::from(self.auto_remove))
    }

    /// Whether the box is removed when it stops.
    ///
    /// Explicit `auto_delete` takes precedence over deprecated `auto_remove`.
    pub(crate) fn removes_on_stop(&self) -> bool {
        self.effective_auto_delete() > 0
    }

    /// The checkpoint this box is created from, if that is its rootfs source.
    ///
    /// A checkpoint box inherits the saved execution settings, and the server
    /// accepts no overrides. Any other option that differs from its default is
    /// therefore rejected here instead of being dropped on the wire.
    #[cfg(feature = "rest")]
    pub(crate) fn checkpoint_source(&self) -> BoxliteResult<Option<&str>>
    where
        S: Default + serde::Serialize,
    {
        let RootfsSpec::Checkpoint(checkpoint) = &self.rootfs else {
            return Ok(None);
        };
        let inherited = Self {
            rootfs: self.rootfs.clone(),
            ..Self::defaults()
        };
        let serialized = |options: &Self| {
            serde_json::to_value(options).map_err(|error| {
                BoxliteError::Internal(format!("box options are not serializable: {error}"))
            })
        };
        if serialized(self)? != serialized(&inherited)? {
            return Err(BoxliteError::InvalidArgument(
                "a box created from a checkpoint inherits its saved settings; \
                 leave every other option at its default"
                    .into(),
            ));
        }
        Ok(Some(checkpoint))
    }

    /// Validate options for a new box: [`Self::sanitize_common`] plus the
    /// outbound rules `update_outbound` accepts, so every saved allowlist can be
    /// re-sent or rolled back to. Start and import skip the rule check, keeping
    /// boxes and archives saved by older releases usable.
    pub(crate) fn sanitize_create(&self) -> BoxliteResult<()> {
        self.sanitize_common()?;
        OutboundNetworkConfig::from(&self.network).validate()
    }

    /// Sanitize and validate options.
    ///
    /// Validates option combinations:
    /// - effective remove-on-stop (`auto_delete>0`, or deprecated `auto_remove`)
    ///   with `detach=true` is invalid
    /// - `advanced.isolate_mounts=true` is only supported on Linux
    /// - `advanced.capabilities` contains well-formed Linux capability names
    /// - `advanced.security.network_enabled=false` is not mistaken for a
    ///   guest-networking switch (it gates host jailer grants only)
    /// - every mount in `mounts` fits its type
    pub(crate) fn sanitize_common(&self) -> BoxliteResult<()> {
        // CPU host requirements belong to local execution; REST clients may
        // run on a different platform from the server.
        self.cpu_count()?;
        if self.removes_on_stop() && self.detach {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "remove-on-stop is incompatible with detach=true. Detached boxes should use \
                 auto_delete=0 (or deprecated auto_remove=false) for manual lifecycle control."
                    .to_string(),
            ));
        }

        #[cfg(not(target_os = "linux"))]
        if self.advanced.isolate_mounts {
            return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                "isolate_mounts is only supported on Linux".to_string(),
            ));
        }

        self.advanced.validate_privileged_capability_conflict()?;
        if let Some(capabilities) = self.advanced.capabilities() {
            capabilities.validate()?;
        }

        if matches!(self.network, NetworkSpec::Disabled) && !self.ports.is_empty() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "ports require network.outbound.mode=\"enabled\"".to_string(),
            ));
        }

        let rate_limit = &self.advanced.network_rate_limit;
        rate_limit.validate()?;
        if matches!(self.network, NetworkSpec::Disabled) && !rate_limit.is_unlimited() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "advanced.network_rate_limit requires network.outbound.mode=\"enabled\" — \
                 there is no interface to shape when the network is disabled"
                    .to_string(),
            ));
        }

        // Wire conversions already reject this (the InboundNetworkConfig
        // TryFrom), but FFI callers (C/Go) set the spec directly — catch
        // them at create. See try_from for the rationale.
        if matches!(&self.inbound_network, NetworkSpec::Enabled { allow_net } if !allow_net.is_empty())
        {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "inbound.allow_net is not supported yet; remove it \
                 (inbound access is controlled by mode only)"
                    .to_string(),
            ));
        }

        // `advanced.security.network_enabled` reads like a guest-networking
        // switch but only gates the HOST jailer's own network grants (macOS
        // seatbelt, Linux Landlock). Left alone with the default
        // `network.mode="enabled"` it does not take the guest offline — it
        // starves the running network backend instead, so the box either
        // fails to start or, with the jailer off, keeps full internet access
        // while the config reads as network-free. Name the real option rather
        // than let either outcome through.
        if !self.advanced.security.network_enabled
            && matches!(self.network, NetworkSpec::Enabled { .. })
        {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "advanced.security.network_enabled=false does not disable guest networking — \
                 it only drops the host sandbox's network grants. Set network.mode=\"disabled\" \
                 to create a box with no network interface, or leave \
                 advanced.security.network_enabled at its default."
                    .to_string(),
            ));
        }

        for port in &self.ports {
            port.validate_publishable()?;
        }

        if !self.volumes.is_empty() && !self.mounts.is_empty() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "volumes and mounts cannot both be non-empty".into(),
            ));
        }

        for volume in &self.volumes {
            volume.validate()?;
        }

        for mount in &self.mounts {
            mount.validate()?;
        }

        Ok(())
    }
}

impl CreateBoxOptions {
    #[cfg(feature = "rest")]
    pub(crate) fn has_named_secrets(&self) -> bool {
        self.secrets
            .entries
            .iter()
            .any(|entry| matches!(entry, SecretBinding::Named(_)))
    }
}

impl From<BoxOptions> for CreateBoxOptions {
    fn from(options: BoxOptions) -> Self {
        options.into_entries()
    }
}

impl TryFrom<CreateBoxOptions> for BoxOptions {
    type Error = BoxliteError;

    fn try_from(request: CreateBoxOptions) -> BoxliteResult<Self> {
        let (mut options, entries) = request.split_secrets();
        options.secrets = entries
            .entries
            .into_iter()
            .map(|entry| match entry {
                SecretBinding::Inline(secret) => Ok(secret),
                SecretBinding::Named(_) => Err(BoxliteError::Unsupported(
                    "Named secrets require a hosted runtime".into(),
                )),
            })
            .collect::<BoxliteResult<Vec<_>>>()?;
        Ok(options)
    }
}

impl BoxOptions {
    /// `(host, header)` pairs that more than one secret writes. The proxy lets
    /// the last secret win for such a pair.
    fn secret_header_conflicts<'a>(
        secrets: impl Iterator<Item = &'a Secret>,
    ) -> Vec<(String, String)> {
        let mut seen = std::collections::HashSet::new();
        let mut conflicts = Vec::new();
        for secret in secrets {
            let Some(headers) = &secret.headers else {
                continue;
            };
            let mut own_hosts = std::collections::HashSet::new();
            for host in &secret.hosts {
                let host = host.to_ascii_lowercase();
                if !own_hosts.insert(host.clone()) {
                    continue;
                }
                for header in headers.keys() {
                    let pair = (host.clone(), header.to_ascii_lowercase());
                    if !seen.insert(pair.clone()) {
                        conflicts.push(pair);
                    }
                }
            }
        }
        conflicts
    }

    /// Validate stored injection rules without applying new host-conflict policy.
    pub(crate) fn validate_secret_headers(&self) -> BoxliteResult<()> {
        for secret in &self.secrets {
            secret.validate_headers()?;
        }
        Ok(())
    }

    /// Validate new secrets, including ingestion-only host and conflict rules.
    pub(crate) fn validate_secrets(&self) -> BoxliteResult<()> {
        Self::validate_secret_entries(self.secrets.iter())
    }

    pub(crate) fn validate_secret_entries<'a>(
        secrets: impl Iterator<Item = &'a Secret> + Clone,
    ) -> BoxliteResult<()> {
        for secret in secrets.clone() {
            let name = &secret.name;
            if secret.hosts.is_empty() || secret.hosts.iter().any(String::is_empty) {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} must list at least one host in hosts, with no empty \
                     entry; it is injected only into requests to those hosts"
                )));
            }
            if secret.placeholder.is_empty() {
                return Err(BoxliteError::InvalidArgument(format!(
                    "secret {name:?} has an empty placeholder; set a non-empty one such as \
                     <BOXLITE_SECRET:{name}>"
                )));
            }

            secret.validate_headers()?;
        }

        if let Some((host, header)) = Self::secret_header_conflicts(secrets).into_iter().next() {
            return Err(BoxliteError::InvalidArgument(format!(
                "conflicting secrets on host {host:?} for header {header:?}: \
                 multiple secrets configure the same header"
            )));
        }
        Ok(())
    }

    /// Check CPU quota support on the host that will execute the box.
    fn validate_local_cpu_support(&self) -> BoxliteResult<()> {
        if self.cpu_count()?.is_some_and(|cpu| cpu.is_fractional()) {
            if !cfg!(target_os = "linux") {
                return Err(BoxliteError::Unsupported(
                    "fractional cpus requires a Linux host".into(),
                ));
            }
            if !self.advanced.security.jailer_enabled {
                return Err(BoxliteError::Unsupported(
                    "fractional cpus requires the jailer and cgroup v2 CPU controller".into(),
                ));
            }
        }
        Ok(())
    }

    /// Validate a persisted box on this host without requiring ingestion sources to remain.
    pub(crate) fn sanitize_persisted(&self) -> BoxliteResult<()> {
        self.validate_local_cpu_support()?;
        self.sanitize_common()?;

        for (host, header) in Self::secret_header_conflicts(self.secrets.iter()) {
            tracing::warn!(
                host,
                header,
                "multiple secrets configure the same header; the last one is used"
            );
        }

        if let Some(kernel) = &self.advanced.kernel {
            kernel.sanitize_persisted()?;
        }
        Ok(())
    }

    /// Validate and normalize options for local execution.
    pub fn sanitize(&mut self) -> BoxliteResult<()> {
        self.validate_local_cpu_support()?;
        self.sanitize_common()?;

        if let Some(kernel) = &self.advanced.kernel {
            kernel.sanitize()?;
        }

        Ok(())
    }
}

impl<S> CreateBoxOptions<S> {
    /// Normalize the public resource quantity before deriving quotas or topology.
    pub(crate) fn cpu_count(&self) -> BoxliteResult<Option<super::cpu_count::CpuCount>> {
        self.cpus.map(super::cpu_count::CpuCount::new).transpose()
    }

    /// The requested vCPU count when the bundled guest kernel cannot bring
    /// all of them online. A custom kernel sets its own ceiling, so it never
    /// exceeds this one.
    pub(crate) fn cpus_beyond_guest_kernel(&self) -> Option<u8> {
        self.cpu_count()
            .ok()
            .flatten()
            .map(|cpu| cpu.vcpus())
            .filter(|&cpus| cpus > MAX_CPUS && self.advanced.kernel.is_none())
    }

    /// Reject a vCPU count the box cannot run with.
    ///
    /// Checked only when a new box is created, deliberately outside
    /// `sanitize_common`: that also validates persisted boxes on restart and
    /// reuse, and a box created before this limit must keep starting (boot
    /// warns via `cpus_beyond_guest_kernel`).
    pub(crate) fn validate_cpus(&self) -> BoxliteResult<()> {
        self.cpu_count()?;
        match self.cpus {
            Some(cpus) if self.cpus_beyond_guest_kernel().is_some() => Err(
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "cpus must be between 0.125 and {MAX_CPUS} (the guest kernel brings up at \
                     most {MAX_CPUS} vCPUs), got {cpus}"
                )),
            ),
            _ => Ok(()),
        }
    }
}

/// How to populate the box root filesystem.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum RootfsSpec {
    /// Pull/resolve this registry image reference.
    Image(String),
    /// Use an already prepared rootfs at the given host path.
    RootfsPath(String),
    /// Use a REST-managed checkpoint, by ID or name. The box inherits the
    /// checkpoint's saved execution settings, so every other option must stay
    /// at its default. Local runtimes return `Unsupported`.
    Checkpoint(String),
}

impl Default for RootfsSpec {
    fn default() -> Self {
        Self::Image("alpine:latest".into())
    }
}

/// Filesystem mount specification.
///
/// A mount has exactly one origin: `managed_volume` for a server-side managed
/// volume, or `host_path` for a bind mount from the machine running the box.
/// Build one with [`VolumeSpec::managed_volume`] or [`VolumeSpec::bind_mount`]
/// instead of filling the fields by hand.
///
/// The `host_path` field keeps its name because it is persisted box config:
/// boxes on disk carry a `host_path` key, so renaming the field — not the
/// constructor — would strand every box written before such a rename.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    /// Managed volume to mount, addressed by its server-assigned id **or** by
    /// its name — the server resolves either.
    ///
    /// LocalRuntime resolves references through `LocalVolumeStore`; a REST
    /// runtime resolves them on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_volume: Option<String>,

    /// Host directory or file to bind into the box. Empty when
    /// `managed_volume` names a managed volume. Cloud mounts set an empty
    /// compatibility marker instead; see [`VolumeSpec::cloud_bind_mount`].
    #[serde(default)]
    pub host_path: String,

    /// Mount point inside the box.
    pub guest_path: String,

    /// Mount without write access.
    pub read_only: bool,

    /// Relative directory selected from `host_path` for a cloud bind mount.
    ///
    /// This is persisted so stop/start keeps the exact mount target. `None`
    /// means the whole cloud volume root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,

    /// Marks a mount created through the cloud volume C ABI.
    ///
    /// Unlike a user-written host bind, the host path is always a managed
    /// volume root: it must be a real directory, and its relative subpath is
    /// safely created by the guest when the mount is writable. Persisting this
    /// marker keeps restart behavior identical to create behavior.
    #[serde(default)]
    pub cloud_volume: bool,
}

impl VolumeSpec {
    /// Bind a host directory or file into the box.
    pub fn bind_mount(host_path: impl Into<String>, guest_path: impl Into<String>) -> Self {
        Self {
            managed_volume: None,
            host_path: host_path.into(),
            guest_path: guest_path.into(),
            read_only: false,
            sub_path: None,
            cloud_volume: false,
        }
    }

    /// Mount a managed volume, addressed by server-assigned id or by name.
    pub fn managed_volume(volume: impl Into<String>, guest_path: impl Into<String>) -> Self {
        Self {
            managed_volume: Some(volume.into()),
            host_path: String::new(),
            guest_path: guest_path.into(),
            read_only: false,
            sub_path: None,
            cloud_volume: false,
        }
    }

    /// Bind one directory from a cloud-managed volume root.
    ///
    /// An empty `sub_path` selects the whole root. When writable, missing
    /// subpath components may be created inside that root; read-only mounts
    /// never create anything. The runner is responsible for preparing the
    /// backend volume root itself before calling this option.
    pub fn cloud_bind_mount(
        host_path: impl Into<String>,
        guest_path: impl Into<String>,
        sub_path: impl Into<String>,
        read_only: bool,
    ) -> Self {
        let sub_path = sub_path.into();
        Self {
            // The empty marker makes an old runtime reject the persisted config
            // as "both origins": it knows managed_volume and host_path but not
            // sub_path/cloud_volume. Without it, rollback would ignore the new
            // fields and mount the whole volume root.
            managed_volume: Some(String::new()),
            read_only,
            sub_path: (!sub_path.is_empty()).then_some(sub_path),
            cloud_volume: true,
            ..Self::bind_mount(host_path, guest_path)
        }
    }

    /// True only for the internal empty marker written by
    /// [`VolumeSpec::cloud_bind_mount`]. A caller-provided nonempty
    /// managed_volume is never a cloud mount.
    pub(crate) fn has_cloud_compat_marker(&self) -> bool {
        self.cloud_volume && matches!(&self.managed_volume, Some(value) if value.is_empty())
    }

    /// Reject a mount that names no origin, both origins, or an empty one.
    ///
    /// FFI callers (C/Go) and hand-built literals can reach either invalid
    /// shape, so this runs at create rather than only in the constructors.
    pub fn validate(&self) -> BoxliteResult<()> {
        let guest_path = &self.guest_path;
        // Only `cloud_bind_mount` may set the cloud flag: it writes the empty
        // managed_volume marker that keeps a rolled-back runtime from falling
        // back to a whole-root bind. A hand-built cloud volume without the
        // marker would silently mount the entire root after a rollback.
        if self.cloud_volume && self.managed_volume.is_none() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                format!("cloud volume mount {guest_path:?} lacks the cloud compatibility marker"),
            ));
        }
        if self.cloud_volume && !self.has_cloud_compat_marker() && self.managed_volume.is_some() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                format!("cloud volume mount {guest_path:?} cannot also set managed_volume"),
            ));
        }
        if !self.cloud_volume && self.sub_path.is_some() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                format!(
                    "volume mount {guest_path:?} cannot set sub_path without the cloud volume marker"
                ),
            ));
        }
        let cloud_marker = self.has_cloud_compat_marker();
        match &self.managed_volume {
            Some(volume) if !cloud_marker && !self.host_path.is_empty() => Err(
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "volume mount {guest_path:?} sets both managed_volume ({volume:?}) and \
                     host_path; use exactly one"
                )),
            ),
            Some(volume) if !cloud_marker && volume.trim().is_empty() => Err(
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "volume mount {guest_path:?} has an empty managed_volume; pass a volume id \
                     or name"
                )),
            ),
            Some(_) => Ok(()),
            None if self.host_path.is_empty() => Err(
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "volume mount {guest_path:?} needs a managed_volume (volume id or name) or \
                     a host_path"
                )),
            ),
            None => Ok(()),
        }
    }
}

/// What a [`MountSpec`]'s `source` names.
///
/// Spelled `"volume"` and `"bind"` on every surface that carries a mount: the
/// CLI(TODO), the SDK(TODO), the REST wire(TODO) and persisted box config. One spelling
/// everywhere is what lets a mount written for one surface be read unchanged on another.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountType {
    /// A managed volume, addressed by runtime-assigned id or by name.
    Volume,
    /// A host directory or file. Local runtime only: over REST the path would
    /// name the server's filesystem, not the caller's.
    Bind,
}

impl MountType {
    /// The spelling every surface uses for this type.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Volume => "volume",
            Self::Bind => "bind",
        }
    }

    /// What `source` has to name for this type, for error messages.
    fn source_kind(self) -> &'static str {
        match self {
            Self::Volume => "a volume id or name",
            Self::Bind => "a host path",
        }
    }
}

impl fmt::Display for MountType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MountType {
    type Err = boxlite_shared::errors::BoxliteError;

    /// Exact spellings only. The type decides whose storage `source` names, so
    /// reading a near miss such as `Volume` or `volumes` as some type would
    /// mount something the caller did not ask for.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "volume" => Ok(Self::Volume),
            "bind" => Ok(Self::Bind),
            _ => Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                format!("unknown mount type {value:?}; expected \"volume\" or \"bind\""),
            )),
        }
    }
}

/// A mount from [`BoxOptions::mounts`]: what to mount (`mount_type` and
/// `source`), where (`target`) and how (`read_only`, `sub_path`).
///
/// The typed sibling of [`VolumeSpec`]. A `VolumeSpec` infers its origin from
/// which field is set; a `MountSpec` states it. Build one with
/// [`MountSpec::volume_mount`] or [`MountSpec::bind_mount`].
///
/// `mount_type` is serialized under the key `type`, the spelling the CLI(TODO),
/// the SDK(TODO) and the wire(TODO) use. `type` is a Rust keyword, hence the field name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MountSpec {
    #[serde(rename = "type")]
    pub mount_type: MountType,

    /// A volume id or name for `volume`, a host path for `bind`. Both types
    /// require it; the design keeps it optional for mount types that have no
    /// source, such as tmpfs(TODO). A volume with no source can become an
    /// anonymous mount(TODO). For now, both `volume` and `bind` need a not
    /// `None` source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,

    /// Mount point inside the box; an absolute path.
    pub target: String,

    /// Mount without write access.
    #[serde(default)]
    pub read_only: bool,

    /// Prefix inside a managed volume to mount instead of the whole volume;
    /// `None` mounts all of it. Only a `volume` mount has one: a `bind` names
    /// its sub-directory in `source` directly.
    ///
    /// [`MountSpec::validate`] checks only that the prefix fits the type.
    /// Whether it is a legal key and whether it exists are the server's to
    /// answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_path: Option<String>,
}

impl MountSpec {
    /// Mount a managed volume, addressed by server-assigned id or by name.
    pub fn volume_mount(volume: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            mount_type: MountType::Volume,
            source: Some(volume.into()),
            target: target.into(),
            read_only: false,
            sub_path: None,
        }
    }

    /// Bind a host directory or file into the box.
    pub fn bind_mount(host_path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            mount_type: MountType::Bind,
            source: Some(host_path.into()),
            target: target.into(),
            read_only: false,
            sub_path: None,
        }
    }

    /// Reject a mount whose fields contradict its type.
    ///
    /// The constructors cannot build one, but the fields are public and the
    /// SDKs fill them from caller input(TODO), so create runs this for every mount on
    /// both runtimes, before the options reach a backend.
    pub fn validate(&self) -> BoxliteResult<()> {
        let mount_type = self.mount_type;
        let target = &self.target;
        let invalid = |message: String| {
            Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                message,
            ))
        };

        if !target.starts_with('/') {
            return invalid(format!(
                "{mount_type} mount target {target:?} must be an absolute path inside the box"
            ));
        }

        match self.source.as_deref() {
            Some(source) if !source.trim().is_empty() => {}
            _ => {
                return invalid(format!(
                    "{mount_type} mount to {target:?} needs a source ({})",
                    mount_type.source_kind()
                ));
            }
        }

        match (mount_type, self.sub_path.as_deref()) {
            (MountType::Bind, Some(_)) => invalid(format!(
                "bind mount to {target:?} sets sub_path; a bind names its sub-directory in \
                 source directly"
            )),
            (MountType::Volume, Some("")) => invalid(format!(
                "volume mount to {target:?} has an empty sub_path; omit it to mount the whole \
                 volume"
            )),
            _ => Ok(()),
        }
    }
}

/// Network mode for public box configuration surfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    Enabled,
    Disabled,
}

impl std::str::FromStr for NetworkMode {
    type Err = boxlite_shared::errors::BoxliteError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "enabled" => Ok(Self::Enabled),
            "disabled" => Ok(Self::Disabled),
            _ => Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                format!(
                    "invalid network mode {:?}. Expected \"enabled\" or \"disabled\".",
                    value
                ),
            )),
        }
    }
}

/// Public object-shaped network configuration used by SDK/REST/FFI boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default)]
    pub outbound: OutboundNetworkConfig,
    #[serde(default)]
    pub inbound: InboundNetworkConfig,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboundNetworkConfig {
    pub mode: NetworkMode,
    #[serde(default)]
    pub allow_net: Vec<String>,
}

impl OutboundNetworkConfig {
    /// Validate a complete replacement before contacting the network backend.
    pub fn validate(&self) -> boxlite_shared::errors::BoxliteResult<()> {
        NetworkSpec::try_from(self.clone())?;
        // Padding is trimmed, not rejected: gvproxy and the cloud API always
        // accepted it.
        for rule in &self.allow_net {
            validate_outbound_rule(rule.trim())?;
        }
        Ok(())
    }

    /// A write-valid policy with the same filter as an installed gvproxy
    /// snapshot. Keep the literal snapshot when comparing revisions.
    pub(crate) fn equivalent_gvproxy_policy(&self) -> BoxliteResult<Self> {
        let mut equivalent = self.clone();
        for rule in &mut equivalent.allow_net {
            let raw = rule.trim();
            if let Err(error) = validate_outbound_rule(raw) {
                *rule = installed_gvproxy_hostname(raw).ok_or(error)?;
            }
        }
        equivalent.validate()?;
        Ok(equivalent)
    }
}

fn validate_outbound_rule(rule: &str) -> BoxliteResult<()> {
    let valid = if rule.parse::<std::net::Ipv4Addr>().is_ok() {
        true
    } else if let Some((address, prefix)) = rule.split_once('/') {
        address.parse::<std::net::Ipv4Addr>().is_ok()
            && !prefix.is_empty()
            && prefix.bytes().all(|c| c.is_ascii_digit())
            && prefix.parse::<u8>().is_ok_and(|bits| bits <= 32)
    } else {
        valid_outbound_hostname(rule.strip_prefix("*.").unwrap_or(rule))
    };
    if !valid {
        return Err(BoxliteError::InvalidArgument(format!(
            "invalid allow_net rule: {rule:?}; expected a hostname, wildcard hostname, IPv4 or IPv4 CIDR"
        )));
    }
    Ok(())
}

fn valid_outbound_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !(host.split('.').count() == 4 && host.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn installed_gvproxy_hostname(rule: &str) -> Option<String> {
    let host = if let Some((host, service)) = rule.rsplit_once(':') {
        let host = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        if host.contains([':', '[', ']']) || service.contains(['[', ']']) {
            return None;
        }
        host
    } else {
        rule
    };
    // gvproxy identifies wildcard rules before trimming the extracted name.
    let (prefix, name) = host
        .strip_prefix("*.")
        .map_or(("", host), |name| ("*.", name));
    let name = name.trim();
    let name = name.strip_suffix('.').unwrap_or(name);
    valid_outbound_hostname(name).then(|| format!("{prefix}{}", name.to_ascii_lowercase()))
}

/// Wire shape for the inbound direction, aligned field-for-field with
/// [`OutboundNetworkConfig`]. `Enabled` means services the box exposes are
/// reachable under each tunnel's access policy (public: no sign-in;
/// private: tunnel token or membership); `Disabled` means they are unreachable from
/// outside the box. `allow_net` exists for shape symmetry with outbound but
/// is rejected when non-empty — no layer enforces an inbound allowlist yet.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundNetworkConfig {
    pub mode: NetworkMode,
    #[serde(default)]
    pub allow_net: Vec<String>,
}

impl TryFrom<OutboundNetworkConfig> for NetworkSpec {
    type Error = boxlite_shared::errors::BoxliteError;

    fn try_from(config: OutboundNetworkConfig) -> Result<Self, Self::Error> {
        match config.mode {
            NetworkMode::Enabled => Ok(Self::Enabled {
                allow_net: config.allow_net,
            }),
            NetworkMode::Disabled if !config.allow_net.is_empty() => {
                Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                    "network.outbound.mode=\"disabled\" is incompatible with allow_net. \
                     Remove allow_net or use mode=\"enabled\"."
                        .to_string(),
                ))
            }
            NetworkMode::Disabled => Ok(Self::Disabled),
        }
    }
}

impl TryFrom<InboundNetworkConfig> for NetworkSpec {
    type Error = boxlite_shared::errors::BoxliteError;

    fn try_from(config: InboundNetworkConfig) -> Result<Self, Self::Error> {
        // No runtime sink enforces an inbound allowlist yet — reachability is
        // gated purely on inbound mode — so accepting one would hand the
        // caller a box that is fully open while they believe it is
        // restricted. Reject under either mode; lift once enforcement lands.
        if !config.allow_net.is_empty() {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "inbound.allow_net is not supported yet; remove it \
                 (inbound access is controlled by mode only)"
                    .to_string(),
            ));
        }
        Ok(match config.mode {
            NetworkMode::Enabled => Self::Enabled {
                allow_net: Vec::new(),
            },
            NetworkMode::Disabled => Self::Disabled,
        })
    }
}

impl From<&NetworkSpec> for OutboundNetworkConfig {
    fn from(spec: &NetworkSpec) -> Self {
        let (mode, allow_net) = match spec {
            NetworkSpec::Enabled { allow_net } => (NetworkMode::Enabled, allow_net.clone()),
            NetworkSpec::Disabled => (NetworkMode::Disabled, Vec::new()),
        };
        Self { mode, allow_net }
    }
}

impl From<&NetworkSpec> for InboundNetworkConfig {
    fn from(spec: &NetworkSpec) -> Self {
        let (mode, allow_net) = match spec {
            NetworkSpec::Enabled { allow_net } => (NetworkMode::Enabled, allow_net.clone()),
            NetworkSpec::Disabled => (NetworkMode::Disabled, Vec::new()),
        };
        Self { mode, allow_net }
    }
}

impl NetworkConfig {
    /// Assemble the wire shape from the two independent directions.
    pub fn from_specs(outbound: &NetworkSpec, inbound: &NetworkSpec) -> Self {
        Self {
            outbound: outbound.into(),
            inbound: inbound.into(),
        }
    }
}

/// Internal Rust network configuration for a box.
///
/// Separates outbound guest egress from inbound service access policy so future
/// inbound restrictions (for example CIDR allowlists) can evolve without
/// overloading outbound network mode.
///
/// Outbound examples:
/// - `Enabled { allow_net: [] }` — full internet access (default)
/// - `Enabled { allow_net: ["api.openai.com"] }` — only listed hosts reachable
/// - `Disabled` — no network interface at all
///
/// Supported `allow_net` patterns:
/// - `"api.openai.com"` — exact hostname
/// - `"*.example.com"` — wildcard subdomain
/// - `"192.168.1.1"` — exact IP
/// - `"10.0.0.0/8"` — CIDR range
///
/// A non-empty `allow_net` restricts both TCP and UDP egress. The two
/// transports enforce it differently:
/// - IP and CIDR rules are matched against the destination address, so they
///   apply to TCP and UDP alike.
/// - Hostname rules are enforced by inspecting the TLS SNI or HTTP Host
///   header, which only TCP carries. UDP has no equivalent, so an
///   `allow_net` holding **only** hostnames denies all UDP egress —
///   otherwise a guest could sidestep the rule by addressing the resolved IP
///   directly. QUIC/HTTP3 to such a host falls back to TCP; add the IP or
///   CIDR to `allow_net` to keep UDP open.
/// - A host matched by a configured [`Secret`] is additionally reachable on
///   port 443 without a rule of its own, so `allow_net` is not the only
///   egress gate. That connection is dialed by name, and under a non-empty
///   `allow_net` an answer in a private, loopback or CGNAT range is refused
///   unless an IP or CIDR rule covers it.
///
/// The gateway's DNS resolver and DHCP are unaffected: they are internal
/// services, not egress.
/// Guest egress policy. Untouched by the outbound/inbound split — same
/// name, same variants, same wire form — so existing literals, match arms
/// and persisted box configs keep working. It is the outbound half of
/// `BoxOptions::network`; the inbound direction lives in the sibling
/// field `BoxOptions::inbound_network`, which reuses this same type.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum NetworkSpec {
    /// Network enabled. Empty `allow_net` = full access.
    /// Non-empty = only listed hosts/IPs allowed; others are refused when the
    /// guest connects. DNS is not filtered.
    Enabled {
        #[serde(default)]
        allow_net: Vec<String>,
    },
    /// No network — gvproxy is not started, guest has no eth0.
    Disabled,
}

/// The outbound default: full egress.
impl Default for NetworkSpec {
    fn default() -> Self {
        Self::Enabled {
            allow_net: Vec::new(),
        }
    }
}

impl NetworkSpec {
    /// A disabled network policy.
    pub fn disabled() -> Self {
        Self::Disabled
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PortProtocol {
    #[default]
    #[serde(rename = "tcp", alias = "Tcp")]
    Tcp,
    #[serde(rename = "udp", alias = "Udp")]
    Udp,
    // Sctp,
}

fn default_protocol() -> PortProtocol {
    PortProtocol::Tcp
}

/// Local host-to-guest port publication.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PortSpec {
    /// Host port to bind. `None` asks the OS to select an available port.
    pub host_port: Option<u16>,
    pub guest_port: u16,
    #[serde(default = "default_protocol")]
    pub protocol: PortProtocol,
    pub host_ip: Option<String>, // Optional bind IP, defaults to 0.0.0.0/:: if None
}

impl PortSpec {
    /// Check that this mapping can be published and return the host address to
    /// bind. A zero port asks the OS to select one; `None` host_ip binds every
    /// interface.
    ///
    /// This is the one place the publication rules live: option validation and
    /// publication planning both go through it, so they can never disagree.
    pub(crate) fn validate_publishable(&self) -> BoxliteResult<SocketAddr> {
        if self.guest_port == 0 {
            return Err(boxlite_shared::errors::BoxliteError::InvalidArgument(
                "guest port must be in range 1-65535".to_string(),
            ));
        }
        if matches!(self.protocol, PortProtocol::Udp) {
            return Err(boxlite_shared::errors::BoxliteError::Unsupported(
                "UDP port forwarding is not implemented; use TCP".to_string(),
            ));
        }
        let host_ip = match self.host_ip.as_deref() {
            None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            Some(host_ip) => host_ip.parse::<IpAddr>().map_err(|_| {
                boxlite_shared::errors::BoxliteError::InvalidArgument(format!(
                    "invalid port host_ip {host_ip:?}; expected an IPv4 or IPv6 address"
                ))
            })?,
        };
        Ok(SocketAddr::new(host_ip, self.host_port.unwrap_or(0)))
    }
}

/// Canonicalize mappings written before `host_port=None` meant automatic
/// allocation. The old backend ignored protocol and bind IP, and duplicate
/// host ports were resolved by the final entry inserted into its map.
///
/// Returns how many mappings the rewrite changed or dropped.
pub(crate) fn normalize_legacy_ports(ports: &mut Vec<PortSpec>) -> usize {
    let mut changed = 0;
    let mut by_host_port = std::collections::BTreeMap::new();

    for (index, mut port) in ports.drain(..).enumerate() {
        let original = port.clone();
        let host_port = port.host_port.unwrap_or(port.guest_port);
        port.host_port = Some(host_port);
        port.protocol = PortProtocol::Tcp;
        port.host_ip = None;
        if port != original {
            changed += 1;
        }

        // The old backend keyed forwards by host port, so the last entry with a
        // given host port is the one that was actually served.
        if by_host_port.insert(host_port, (index, port)).is_some() {
            changed += 1;
        }
    }

    let mut normalized: Vec<_> = by_host_port.into_values().collect();
    normalized.sort_by_key(|(index, _)| *index);
    *ports = normalized.into_iter().map(|(_, port)| port).collect();
    changed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveImportPolicy {
    Trusted,
    UntrustedRemote,
}

/// A portable box archive (`.boxlite` file).
///
/// Self-contained bundle: disk images + configuration manifest.
/// Produced by `LiteBox::export()`, consumed by `BoxliteRuntime::import_box()`.
#[derive(Debug, Clone)]
pub struct BoxArchive {
    path: PathBuf,
    import_policy: ArchiveImportPolicy,
}

impl BoxArchive {
    /// Create a trusted `BoxArchive` handle from an archive file path.
    ///
    /// This preserves all v3 archive configuration and is intended for local
    /// import/export workflows where the caller owns both the archive and the
    /// runtime.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            import_policy: ArchiveImportPolicy::Trusted,
        }
    }

    /// Create an archive handle for bytes received across an untrusted server
    /// boundary.
    ///
    /// Remote import rejects host-only features and host filesystem paths, then
    /// replaces archive-carried security settings with the runtime's secure
    /// defaults. HTTP servers must use this constructor rather than
    /// [`BoxArchive::new`].
    pub fn from_untrusted_upload(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            import_policy: ArchiveImportPolicy::UntrustedRemote,
        }
    }

    /// Path to the archive file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn import_policy(&self) -> ArchiveImportPolicy {
        self.import_policy
    }
}

/// Forward-compatible options for creating a snapshot.
#[derive(Debug, Clone, Default)]
pub struct SnapshotOptions {}

/// Options for exporting a box archive. The default exports disks only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// Request a full checkpoint including VM memory. Currently unsupported.
    pub include_memory: bool,
}

impl ExportOptions {
    /// Request a full checkpoint instead of a disk-only archive.
    pub fn full() -> Self {
        Self {
            include_memory: true,
        }
    }
}

/// Forward-compatible options for cloning a box.
#[derive(Debug, Clone, Default)]
pub struct CloneOptions {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experimental::custom_kernel::{KernelFormat, KernelOptions};
    use crate::runtime::advanced_options::{
        ContainerCapabilities, NetworkRateLimit, SecurityOptions, SecurityOptionsBuilder,
    };

    #[test]
    fn export_options_default_to_disk_only() {
        assert!(!ExportOptions::default().include_memory);
        assert!(ExportOptions::full().include_memory);
    }

    /// The type decides whose storage `source` names, so only the two exact
    /// spellings parse; a near miss is an error naming what is accepted.
    #[test]
    fn mount_type_parses_only_its_exact_spellings() {
        for mount_type in [MountType::Volume, MountType::Bind] {
            assert_eq!(
                mount_type.to_string().parse::<MountType>().unwrap(),
                mount_type
            );
        }

        for near_miss in ["Volume", "volumes", "tmpfs", ""] {
            let error = near_miss
                .parse::<MountType>()
                .expect_err("only volume and bind are mount types");
            let message = error.to_string();
            assert!(message.contains(&format!("{near_miss:?}")), "{message}");
            assert!(message.contains("\"volume\" or \"bind\""), "{message}");
        }
    }

    /// `MountSpec` is persisted as box config and is the shape the SDK(TODO) and
    /// the wire(TODO) share, so its JSON is a contract: `type` rather than the
    /// Rust field name, lowercase type names, and no key for an unset `sub_path`.
    #[test]
    fn mount_spec_json_uses_the_type_key_and_omits_an_unset_sub_path() {
        let prefixed = MountSpec {
            read_only: true,
            sub_path: Some("foo/bar".to_string()),
            ..MountSpec::volume_mount("run42", "/workspace")
        };
        let json = serde_json::to_value(&prefixed).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "volume",
                "source": "run42",
                "target": "/workspace",
                "read_only": true,
                "sub_path": "foo/bar",
            })
        );
        assert_eq!(serde_json::from_value::<MountSpec>(json).unwrap(), prefixed);

        let whole = serde_json::to_value(MountSpec::bind_mount("/srv/data", "/data")).unwrap();
        assert_eq!(whole["type"], "bind");
        assert!(whole.get("sub_path").is_none(), "{whole}");
        assert!(whole.get("mount_type").is_none(), "{whole}");

        let capitalized = r#"{"type":"Volume","source":"run42","target":"/workspace"}"#;
        serde_json::from_str::<MountSpec>(capitalized)
            .expect_err("the persisted spelling is lowercase only");
    }

    /// Cloud mount fields are the persisted safety boundary. An old runtime
    /// has neither field, so serde must refuse the unknown keys rather than
    /// silently turning a subdirectory mount into a whole-root bind.
    #[test]
    fn cloud_volume_spec_is_versioned_by_unknown_field_rejection() {
        let cloud = VolumeSpec::cloud_bind_mount("/mnt/cloud-root", "/data", "team/backend", true);
        let json = serde_json::to_value(&cloud).unwrap();
        assert_eq!(json["managed_volume"], "");
        assert_eq!(json["host_path"], "/mnt/cloud-root");
        assert_eq!(json["read_only"], true);
        assert_eq!(json["sub_path"], "team/backend");
        assert_eq!(json["cloud_volume"], true);
        cloud
            .validate()
            .expect("the new runtime accepts its marker");

        // Model the old runtime's schema: it never learned sub_path or
        // cloud_volume, so serde drops them and its existing "both origins"
        // validation must reject the remaining marker + host_path pair.
        #[derive(serde::Deserialize)]
        struct OldVolumeSpec {
            #[serde(default)]
            managed_volume: Option<String>,
            #[serde(default)]
            host_path: String,
        }
        let old: OldVolumeSpec = serde_json::from_value(json).unwrap();
        assert!(old.managed_volume.is_some());
        assert!(!old.host_path.is_empty());

        let old_shape = r#"{"host_path":"/mnt/cloud-root","guest_path":"/data","read_only":true}"#;
        let restored: VolumeSpec = serde_json::from_str(old_shape).unwrap();
        assert!(!restored.cloud_volume);
        assert!(restored.sub_path.is_none());

        serde_json::from_str::<VolumeSpec>(r#"{"host_path":"/mnt/cloud-root","guest_path":"/data","read_only":true,"sub_path":"team/backend","cloud_volume":true,"future_runtime_field":true}"#)
            .expect_err("a mount option this runtime does not understand must fail closed");
    }

    /// A whole-volume read-write mount behaves identically on both runtime
    /// generations, so it must persist in the pre-mount-options shape: no
    /// `managed_volume` key for the old runtime's "both origins" rule to trip
    /// over. This is what lets a rolled-back runner restart a box that was
    /// created without any of the new mount options.
    #[test]
    fn whole_volume_rw_binds_persist_in_the_rollback_compatible_shape() {
        let plain = VolumeSpec::bind_mount("/volume-root", "/data");
        let json = serde_json::to_value(&plain).unwrap();
        assert_eq!(json["host_path"], "/volume-root");
        assert_eq!(json["guest_path"], "/data");
        assert_eq!(json["read_only"], false);
        assert!(json.get("managed_volume").is_none(), "{json}");
        assert_eq!(json["cloud_volume"], false);
        assert!(json.get("sub_path").is_none(), "{json}");
        plain
            .validate()
            .expect("the new runtime accepts a plain host bind");

        // Model the old runtime's schema: it never learned sub_path or
        // cloud_volume, so serde drops them, and the surviving shape is a
        // plain host bind with no origin conflict.
        #[derive(serde::Deserialize, Debug)]
        struct OldVolumeSpec {
            #[serde(default)]
            managed_volume: Option<String>,
            #[serde(default)]
            host_path: String,
        }
        let old: OldVolumeSpec = serde_json::from_value(json).unwrap();
        assert!(
            old.managed_volume.is_none(),
            "no marker may reach the old runtime: {old:?}"
        );
        assert!(!old.host_path.is_empty());
    }

    /// Boxes written before `mounts` existed have no such key in their config;
    /// they must load with no mounts rather than fail to load.
    #[test]
    fn box_options_without_a_mounts_key_load_with_no_mounts() {
        let options: BoxOptions = serde_json::from_str(r#"{"cpus":2}"#).unwrap();
        assert!(options.mounts.is_empty());
    }

    /// Every field that contradicts the type is refused at create, with the
    /// target in the message so a caller with several mounts can find it.
    #[test]
    fn mount_spec_validate_refuses_fields_that_contradict_the_type() {
        let refused = [
            (
                MountSpec::volume_mount("run42", "workspace"),
                "must be an absolute path",
            ),
            (
                MountSpec {
                    source: None,
                    ..MountSpec::volume_mount("run42", "/workspace")
                },
                "needs a source (a volume id or name)",
            ),
            (
                MountSpec::bind_mount("  ", "/workspace"),
                "needs a source (a host path)",
            ),
            (
                MountSpec {
                    sub_path: Some("foo".to_string()),
                    ..MountSpec::bind_mount("/srv/data", "/workspace")
                },
                "bind mount to \"/workspace\" sets sub_path",
            ),
            (
                MountSpec {
                    sub_path: Some(String::new()),
                    ..MountSpec::volume_mount("run42", "/workspace")
                },
                "empty sub_path",
            ),
        ];
        for (mount, expected) in refused {
            let message = mount
                .validate()
                .expect_err("the mount contradicts its type")
                .to_string();
            assert!(message.contains(expected), "{mount:?}: {message}");
            assert!(message.contains("workspace"), "{mount:?}: {message}");
        }

        for accepted in [
            MountSpec {
                read_only: true,
                sub_path: Some("foo/bar".to_string()),
                ..MountSpec::volume_mount("run42", "/workspace")
            },
            MountSpec::bind_mount("/srv/data", "/workspace"),
        ] {
            accepted.validate().expect("the mount fits its type");
        }
    }

    /// `sanitize_common` is where create reaches `MountSpec::validate`, so an
    /// invalid mount anywhere in the list fails the whole box.
    #[test]
    fn box_options_sanitize_checks_every_mount() {
        let options = BoxOptions {
            mounts: vec![
                MountSpec::bind_mount("/srv/data", "/data"),
                MountSpec {
                    source: None,
                    ..MountSpec::volume_mount("run42", "/workspace")
                },
            ],
            ..Default::default()
        };

        let message = options
            .sanitize_common()
            .expect_err("the second mount has no source")
            .to_string();
        assert!(message.contains("/workspace"), "{message}");
    }

    #[test]
    fn legacy_ports_keep_old_same_port_and_last_write_wins_semantics() {
        let mut ports = vec![
            PortSpec {
                host_port: None,
                guest_port: 3000,
                protocol: PortProtocol::Tcp,
                host_ip: Some("127.0.0.1".to_string()),
            },
            PortSpec {
                host_port: Some(3000),
                guest_port: 4000,
                protocol: PortProtocol::Udp,
                host_ip: None,
            },
        ];

        let changed = normalize_legacy_ports(&mut ports);

        assert_eq!(
            ports,
            vec![PortSpec {
                host_port: Some(3000),
                guest_port: 4000,
                protocol: PortProtocol::Tcp,
                host_ip: None,
            }]
        );
        assert_eq!(
            changed, 3,
            "two rewritten mappings plus one dropped duplicate"
        );
    }

    #[test]
    fn already_canonical_ports_are_left_alone() {
        let mut ports = vec![PortSpec {
            host_port: Some(18080),
            guest_port: 80,
            protocol: PortProtocol::Tcp,
            host_ip: None,
        }];
        let canonical = ports.clone();

        assert_eq!(normalize_legacy_ports(&mut ports), 0);
        assert_eq!(ports, canonical);
    }

    #[test]
    fn port_protocol_serializes_lowercase_and_reads_legacy_names() {
        assert_eq!(
            serde_json::to_string(&PortProtocol::Tcp).unwrap(),
            r#""tcp""#
        );
        assert_eq!(
            serde_json::from_str::<PortProtocol>(r#""Tcp""#).unwrap(),
            PortProtocol::Tcp
        );
        assert_eq!(
            serde_json::from_str::<PortProtocol>(r#""Udp""#).unwrap(),
            PortProtocol::Udp
        );
    }

    #[test]
    #[allow(deprecated)]
    fn test_box_options_defaults() {
        let opts = BoxOptions::default();
        assert!(opts.removes_on_stop());
        assert!(
            opts.auto_remove,
            "auto_remove should keep its legacy default"
        );
        assert!(!opts.detach, "detach should default to false");
        assert!(
            opts.advanced.capabilities().is_none(),
            "advanced capabilities should default to unspecified"
        );
    }

    #[test]
    fn box_options_capabilities_serde_roundtrip() {
        let json = r#"{
            "advanced": {
                "capabilities": {
                    "add": ["SYS_ADMIN", "CAP_NET_ADMIN"],
                    "drop": ["NET_RAW"]
                }
            }
        }"#;

        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        let capabilities = opts.advanced.capabilities().expect("capabilities set");
        assert_eq!(capabilities.add, ["SYS_ADMIN", "CAP_NET_ADMIN"]);
        assert_eq!(capabilities.drop, ["NET_RAW"]);

        let serialized = serde_json::to_string(&opts).unwrap();
        let roundtripped: BoxOptions = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            roundtripped.advanced.capabilities(),
            opts.advanced.capabilities()
        );
    }

    /// An ordinary box (no explicit capability policy) must serialize with
    /// the `capabilities` key absent, not present-as-`null` — a pre-#1296
    /// build's plain, non-Option `capabilities` field parses an absent key
    /// via its own `#[serde(default)]`, but rejects an explicit `null` with
    /// "invalid type: null, expected struct ContainerCapabilities" (reproduced
    /// standalone against that exact field shape before this test was added).
    /// `archive_version_for_options` leaves this case at `ARCHIVE_VERSION`
    /// specifically because it assumes the wire shape matches what a v3
    /// importer already handles; this test is what keeps that true.
    #[test]
    fn box_options_omits_capabilities_key_when_unspecified() {
        let json = serde_json::to_string(&BoxOptions::default()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let advanced = parsed.get("advanced").unwrap();

        assert!(
            !advanced.as_object().unwrap().contains_key("capabilities"),
            "unspecified capabilities must omit the key, not serialize null: {advanced}"
        );
    }

    fn rate_limited(tx_kbps: Option<u64>, rx_kbps: Option<u64>) -> AdvancedBoxOptions {
        let mut advanced = AdvancedBoxOptions::default();
        advanced.network_rate_limit = NetworkRateLimit { tx_kbps, rx_kbps };
        advanced
    }

    /// Same premise as the capabilities test above: an uncapped box must not
    /// grow a `network_rate_limit` key inside `advanced`, while a capped one
    /// must round-trip through the persisted form.
    #[test]
    fn box_options_omits_network_rate_limit_key_when_unlimited() {
        let json = serde_json::to_string(&BoxOptions::default()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let advanced = parsed.get("advanced").unwrap();
        assert!(
            !advanced
                .as_object()
                .unwrap()
                .contains_key("network_rate_limit"),
            "an unlimited rate limit must omit the key: {advanced}"
        );

        let capped = BoxOptions {
            advanced: rate_limited(Some(10_000), None),
            ..Default::default()
        };
        let json = serde_json::to_string(&capped).unwrap();
        let back: BoxOptions = serde_json::from_str(&json).unwrap();
        assert_eq!(back.advanced.network_rate_limit.tx_kbps, Some(10_000));
        assert_eq!(back.advanced.network_rate_limit.rx_kbps, None);
    }

    /// There is no interface to shape when the network is off, so the pair must
    /// be rejected rather than silently ignored — the same rule `ports` follows.
    #[test]
    fn box_options_sanitize_rejects_rate_limit_without_a_network() {
        let mut opts = BoxOptions {
            network: NetworkSpec::Disabled,
            advanced: rate_limited(Some(10_000), None),
            ..Default::default()
        };

        let error = opts
            .sanitize()
            .expect_err("a rate limit with the network disabled must be rejected");
        assert!(
            error.to_string().contains("advanced.network_rate_limit"),
            "error should name the offending option, got: {error}"
        );
    }

    /// A zero is the documented spelling of "no cap", so it must not collide
    /// with `network: Disabled` the way a real cap does.
    #[test]
    fn box_options_sanitize_allows_zero_rate_limit_without_a_network() {
        let mut opts = BoxOptions {
            network: NetworkSpec::Disabled,
            advanced: rate_limited(Some(0), Some(0)),
            ..Default::default()
        };

        opts.sanitize()
            .expect("a zero cap is not a cap and must not conflict with a disabled network");
    }

    /// The common case still has to pass: a cap alongside an enabled network.
    #[test]
    fn box_options_sanitize_accepts_rate_limit_with_a_network() {
        let mut opts = BoxOptions {
            advanced: rate_limited(Some(10_000), Some(20_000)),
            ..Default::default()
        };

        opts.sanitize()
            .expect("a cap with the default enabled network must be accepted");
    }

    #[test]
    fn box_options_sanitize_accepts_rate_limit_up_to_bridge_maximum() {
        for kbps in [None, Some(0), Some(NetworkRateLimit::MAX_KBPS)] {
            let mut opts = BoxOptions {
                advanced: rate_limited(kbps, kbps),
                ..Default::default()
            };

            opts.sanitize_common().unwrap();
            opts.sanitize_persisted().unwrap();
            opts.sanitize().unwrap();
        }
    }

    #[test]
    fn box_options_sanitize_rejects_rate_limit_above_bridge_maximum() {
        for field in ["tx_kbps", "rx_kbps"] {
            for kbps in [NetworkRateLimit::MAX_KBPS + 1, u64::MAX] {
                let mut opts = BoxOptions {
                    advanced: rate_limited(
                        (field == "tx_kbps").then_some(kbps),
                        (field == "rx_kbps").then_some(kbps),
                    ),
                    ..Default::default()
                };

                for result in [
                    opts.sanitize_common(),
                    opts.sanitize_persisted(),
                    opts.sanitize(),
                ] {
                    let error = result.expect_err("oversized rate limit must fail before startup");
                    assert!(matches!(
                        error,
                        boxlite_shared::errors::BoxliteError::InvalidArgument(_)
                    ));
                    let message = error.to_string();
                    assert!(message.contains(&format!("advanced.network_rate_limit.{field}")));
                    assert!(message.contains(&kbps.to_string()));
                    assert!(message.contains(&NetworkRateLimit::MAX_KBPS.to_string()));
                }
            }
        }
    }

    #[test]
    fn box_options_sanitize_accepts_valid_capability_names() {
        let mut advanced = AdvancedBoxOptions::default();
        advanced
            .set_capabilities(Some(ContainerCapabilities {
                add: vec!["sys_admin".into(), "CAP_NET_ADMIN".into()],
                drop: vec!["NET_RAW".into()],
            }))
            .unwrap();
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        opts.sanitize()
            .expect("Docker-style capability names should be accepted");
    }

    #[test]
    fn box_options_sanitize_accepts_future_capability_names() {
        let mut advanced = AdvancedBoxOptions::default();
        advanced
            .set_capabilities(Some(ContainerCapabilities {
                add: vec!["FUTURE_KERNEL_FEATURE".into()],
                ..Default::default()
            }))
            .unwrap();
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        opts.sanitize()
            .expect("the guest runtime, not the host SDK, owns the supported capability list");
    }

    #[test]
    fn box_options_sanitize_rejects_malformed_capability_names() {
        let malformed = [
            ContainerCapabilities {
                add: vec!["".into()],
                ..Default::default()
            },
            ContainerCapabilities {
                drop: vec!["NET-ADMIN".into()],
                ..Default::default()
            },
            ContainerCapabilities {
                add: vec!["123".into()],
                ..Default::default()
            },
            ContainerCapabilities {
                add: vec!["ß".into()],
                ..Default::default()
            },
        ];

        for capabilities in malformed {
            let mut advanced = AdvancedBoxOptions::default();
            advanced.set_capabilities(Some(capabilities)).unwrap();
            let mut opts = BoxOptions {
                advanced,
                ..Default::default()
            };

            let err = opts
                .sanitize()
                .expect_err("malformed capability should be rejected");
            assert_eq!(err.http().0, 400);
            let err = err.to_string();
            assert!(
                err.contains("empty")
                    || err.contains("NET-ADMIN")
                    || err.contains("123")
                    || err.contains("ß"),
                "error should identify the malformed capability, got: {err}"
            );
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn custom_kernel_configuration_roundtrips() {
        let temp = tempfile::tempdir().unwrap();
        let kernel = temp.path().join("vmlinux");
        let initramfs = temp.path().join("initramfs.img");
        #[cfg(target_arch = "x86_64")]
        std::fs::write(&kernel, b"\x7fELFcustom kernel").unwrap();
        #[cfg(target_arch = "aarch64")]
        std::fs::write(&kernel, b"arm64-header\x1f\x8b\x08custom kernel").unwrap();
        std::fs::write(&initramfs, b"custom initramfs").unwrap();

        #[cfg(target_arch = "x86_64")]
        let format = KernelFormat::Elf;
        #[cfg(target_arch = "aarch64")]
        let format = KernelFormat::PeGz;

        let mut advanced = AdvancedBoxOptions::default();
        advanced.kernel = Some(
            KernelOptions::new(&kernel)
                .with_format(format)
                .with_initramfs(&initramfs)
                .with_command_line("console=ttyS0 panic=-1"),
        );
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        opts.sanitize().unwrap();
        let json = serde_json::to_string(&opts).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.get("kernel").is_none());
        assert!(value["advanced"]["kernel"].is_object());
        let restored: BoxOptions = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.advanced.kernel, opts.advanced.kernel);
    }

    /// #1072: `security.network_enabled=false` with the default
    /// `network.mode="enabled"` neither disables the guest network nor starts
    /// a usable box. Reject it and point at the option that does the job.
    #[test]
    fn host_network_grants_off_with_guest_network_on_is_rejected() {
        let mut advanced = AdvancedBoxOptions::default();
        advanced.security = SecurityOptions {
            network_enabled: false,
            ..SecurityOptions::default()
        };
        let opts = BoxOptions {
            advanced,
            ..Default::default()
        };
        assert!(
            matches!(opts.network, NetworkSpec::Enabled { .. }),
            "guard assumes the default network mode is enabled"
        );

        let error = opts.sanitize_common().unwrap_err().to_string();

        assert!(
            error.contains("network.mode=\"disabled\""),
            "error must name the option that disables guest networking: {error}"
        );
        assert!(
            error.contains("advanced.security.network_enabled"),
            "error must name the option the caller actually set: {error}"
        );
    }

    /// The pairing that genuinely means "no network" stays valid, and so does
    /// leaving the host grants at their default.
    #[test]
    fn network_disabled_pairs_with_either_host_grant_setting() {
        for network_enabled in [true, false] {
            let mut advanced = AdvancedBoxOptions::default();
            advanced.security = SecurityOptions {
                network_enabled,
                ..SecurityOptions::default()
            };
            let opts = BoxOptions {
                network: NetworkSpec::Disabled,
                advanced,
                ..Default::default()
            };

            opts.sanitize_common().unwrap_or_else(|e| {
                panic!("network.mode=disabled + network_enabled={network_enabled} rejected: {e}")
            });
        }
    }

    #[test]
    fn custom_kernel_must_be_a_file() {
        let mut advanced = AdvancedBoxOptions::default();
        advanced.kernel = Some(KernelOptions::new("/definitely/missing/vmlinux"));
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error = opts.sanitize().unwrap_err().to_string();
        assert!(error.contains("custom kernel"), "unexpected error: {error}");
        assert!(error.contains("regular file"), "unexpected error: {error}");
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn persisted_custom_kernel_boot_assets_do_not_require_original_source() {
        #[cfg(target_arch = "x86_64")]
        let format = KernelFormat::Elf;
        #[cfg(target_arch = "aarch64")]
        let format = KernelFormat::PeGz;
        let mut advanced = AdvancedBoxOptions::default();
        advanced.kernel = Some(
            KernelOptions::new("/source/removed/after-create")
                .with_format(format)
                .with_command_line("console=ttyS0"),
        );
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        opts.sanitize_persisted().unwrap();
        assert!(opts.sanitize().is_err());
    }

    #[test]
    fn fractional_cpus_common_validation_ignores_execution_host() {
        for cpus in [0.125, 0.126, 1.5] {
            for jailer_enabled in [false, true] {
                let mut options = BoxOptions {
                    cpus: Some(cpus),
                    ..Default::default()
                };
                options.advanced.security.jailer_enabled = jailer_enabled;
                options.sanitize_common().unwrap();
                options.sanitize_create().unwrap();
            }
        }
    }

    #[test]
    fn fractional_cpus_local_validation_requires_host_support() {
        for cpus in [None, Some(2.0), Some(0.125), Some(1.5)] {
            for jailer_enabled in [false, true] {
                let mut options = BoxOptions {
                    cpus,
                    ..Default::default()
                };
                options.advanced.security.jailer_enabled = jailer_enabled;
                let fractional = cpus.is_some_and(|cpus| cpus.fract() != 0.0);
                for result in [options.sanitize(), options.sanitize_persisted()] {
                    if fractional && (!cfg!(target_os = "linux") || !jailer_enabled) {
                        let error = result.expect_err("fractional CPUs need local host support");
                        assert!(matches!(error, BoxliteError::Unsupported(_)), "{error}");
                        let requirement = if cfg!(target_os = "linux") {
                            "jailer"
                        } else {
                            "Linux host"
                        };
                        assert!(error.to_string().contains(requirement), "{error}");
                    } else {
                        result.unwrap();
                    }
                }
            }
        }
    }

    /// The vCPU ceiling is a create-time check. A box persisted (or exported)
    /// with more vCPUs than the guest kernel supports must still restart and
    /// import, so neither shared validation path may enforce it.
    #[test]
    fn persisted_and_imported_boxes_keep_cpus_beyond_guest_kernel() {
        let mut opts = BoxOptions {
            cpus: Some(24.0),
            ..Default::default()
        };

        opts.sanitize_persisted().unwrap();
        opts.sanitize().unwrap();
        assert_eq!(opts.cpus_beyond_guest_kernel(), Some(24));
    }

    #[test]
    fn custom_initramfs_must_be_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let kernel = temp.path().join("vmlinux");
        std::fs::write(&kernel, b"\x7fELFcustom kernel").unwrap();
        let mut advanced = AdvancedBoxOptions::default();
        advanced.kernel = Some(
            KernelOptions::new(&kernel)
                .with_format(KernelFormat::Elf)
                .with_initramfs(temp.path().join("missing-initramfs")),
        );
        let mut opts = BoxOptions {
            advanced,
            ..Default::default()
        };

        let error = opts.sanitize().unwrap_err().to_string();
        assert!(error.contains("initramfs"), "unexpected error: {error}");
        assert!(error.contains("regular file"), "unexpected error: {error}");
    }

    #[test]
    #[allow(deprecated)]
    fn explicit_auto_delete_takes_precedence_over_auto_remove() {
        let keep = BoxOptions {
            auto_remove: true,
            auto_delete: Some(0),
            ..Default::default()
        };
        assert!(!keep.removes_on_stop());

        let remove = BoxOptions {
            auto_remove: false,
            auto_delete: Some(60),
            ..Default::default()
        };
        assert!(remove.removes_on_stop());

        let legacy_keep = BoxOptions {
            auto_remove: false,
            auto_delete: None,
            ..Default::default()
        };
        assert!(!legacy_keep.removes_on_stop());
    }

    #[test]
    fn test_box_options_serde_defaults() {
        // Test that serde uses correct defaults for missing fields
        // Must include all required fields that don't have serde defaults
        let json = r#"{
            "rootfs": {"Image": "alpine:latest"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": []
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.auto_delete, None);
        assert!(opts.removes_on_stop());
        assert!(!opts.detach, "detach should default to false via serde");
    }

    #[test]
    fn test_box_options_serde_explicit_values() {
        let json = r#"{
            "rootfs": {"Image": "alpine"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": [],
            "auto_delete": 0,
            "detach": true
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.auto_delete, Some(0));
        assert!(opts.detach, "explicit detach=true should be respected");
    }

    /// The opt-in is persisted with the box and rechecked on every start, so it
    /// has to survive a manifest round-trip — and default to off when absent.
    #[test]
    fn nested_virtualization_option_roundtrips() {
        let stored: BoxOptions =
            serde_json::from_str(r#"{"advanced":{"nested_virtualization":true}}"#).unwrap();
        assert!(stored.advanced.nested_virtualization);
        assert_eq!(
            serde_json::to_value(stored).unwrap()["advanced"]["nested_virtualization"],
            serde_json::Value::Bool(true)
        );

        let legacy: BoxOptions = serde_json::from_str("{}").unwrap();
        assert!(!legacy.advanced.nested_virtualization);
    }

    #[test]
    fn engine_option_roundtrips_and_is_omitted_when_unset() {
        let stored: BoxOptions =
            serde_json::from_str(r#"{"advanced":{"engine":"Native"}}"#).unwrap();
        assert_eq!(stored.advanced.engine, Some(crate::vmm::VmmKind::Native));
        assert_eq!(
            serde_json::to_value(stored).unwrap()["advanced"]["engine"],
            serde_json::json!("Native")
        );

        let legacy: BoxOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.advanced.engine, None);
        assert!(
            serde_json::to_value(legacy).unwrap()["advanced"]
                .get("engine")
                .is_none()
        );
    }

    #[test]
    fn privileged_option_roundtrips() {
        let stored: BoxOptions =
            serde_json::from_str(r#"{"advanced":{"privileged":true}}"#).unwrap();
        assert!(stored.advanced.privileged);
        assert_eq!(
            serde_json::to_value(stored).unwrap()["advanced"]["privileged"],
            serde_json::Value::Bool(true)
        );

        let legacy: BoxOptions = serde_json::from_str("{}").unwrap();
        assert!(!legacy.advanced.privileged);
    }

    #[test]
    fn privileged_rejects_explicit_capability_overrides() {
        let options: BoxOptions = serde_json::from_str(
            r#"{"advanced":{"privileged":true,"capabilities":{"add":["SYS_ADMIN"],"drop":["NET_RAW"]}}}"#,
        )
        .unwrap();

        let error = options
            .advanced
            .validate_privileged_capability_conflict()
            .expect_err("privileged capability overrides must be rejected");

        assert!(error.to_string().contains("cannot be combined"));
    }

    /// The canonical shape is accepted, not rewritten: unlike an earlier
    /// version of this option, `capabilities` is never mutated by
    /// `privileged` — this exists for a box persisted by that earlier
    /// version, whose stored `capabilities` already looks like this.
    #[test]
    fn privileged_canonical_capability_shape_remains_accepted() {
        let options: BoxOptions = serde_json::from_str(
            r#"{"advanced":{"privileged":true,"capabilities":{"add":["ALL"],"drop":[]}}}"#,
        )
        .unwrap();

        options
            .advanced
            .validate_privileged_capability_conflict()
            .expect("canonical privileged shape should be accepted");

        let capabilities = options.advanced.capabilities().expect("capabilities set");
        assert_eq!(capabilities.add, ["ALL"]);
        assert!(capabilities.drop.is_empty());
    }

    #[test]
    fn privileged_security_is_resolved_before_guest_init() {
        let mut advanced = crate::AdvancedBoxOptions::default();
        advanced.privileged = true;
        let options = BoxOptions {
            advanced,
            ..Default::default()
        };

        let resolved = options
            .advanced
            .resolve_container_security()
            .expect("privileged security should resolve");

        assert!(resolved.linux.readonly_paths.is_empty());
        assert!(!resolved.mount.options.contains(&"rro".to_string()));
        assert_eq!(resolved.capabilities.add, ["ALL"]);
        assert!(resolved.capabilities.drop.is_empty());
    }

    #[test]
    fn test_box_options_roundtrip() {
        let opts = BoxOptions {
            auto_delete: Some(0),
            detach: true,
            ..Default::default()
        };

        let json = serde_json::to_string(&opts).unwrap();
        let opts2: BoxOptions = serde_json::from_str(&json).unwrap();

        assert_eq!(opts.auto_delete, opts2.auto_delete);
        assert_eq!(opts.detach, opts2.detach);
    }

    #[test]
    fn test_network_mode_from_str() {
        assert_eq!(
            "enabled".parse::<NetworkMode>().unwrap(),
            NetworkMode::Enabled
        );
        assert_eq!(
            "disabled".parse::<NetworkMode>().unwrap(),
            NetworkMode::Disabled
        );
    }

    #[test]
    fn test_network_mode_from_str_rejects_invalid_values() {
        let err = "broken".parse::<NetworkMode>().unwrap_err().to_string();
        assert!(err.contains("invalid network mode"));
    }

    #[test]
    fn test_network_config_enabled_converts_to_internal_network_spec() {
        let spec = NetworkSpec::try_from(OutboundNetworkConfig {
            mode: NetworkMode::Enabled,
            allow_net: vec!["example.com".to_string()],
        })
        .unwrap();

        match spec {
            NetworkSpec::Enabled { allow_net } => {
                assert_eq!(allow_net, vec!["example.com".to_string()]);
            }
            NetworkSpec::Disabled => panic!("expected enabled network spec"),
        }
    }

    #[test]
    fn test_inbound_config_converts_to_internal_spec() {
        let spec = NetworkSpec::try_from(InboundNetworkConfig {
            mode: NetworkMode::Disabled,
            allow_net: Vec::new(),
        })
        .unwrap();
        assert!(matches!(spec, NetworkSpec::Disabled));
    }

    #[test]
    fn test_network_config_rejects_unsupported_inbound_allow_net() {
        // No layer enforces an inbound allowlist yet; a non-empty one is
        // rejected outright rather than accepted as a silent no-op.
        let err = NetworkSpec::try_from(InboundNetworkConfig {
            mode: NetworkMode::Enabled,
            allow_net: vec!["10.0.0.0/8".to_string()],
        })
        .unwrap_err();
        assert!(err.to_string().contains("not supported yet"));
        // POL-356: this is the caller's mistake, not the server's — over
        // boxlite serve it must reach the client as a 400, not a 500. The
        // variant is what BoxliteError::http() dispatches on, so pin it here
        // rather than only the message.
        assert!(
            matches!(
                err,
                boxlite_shared::errors::BoxliteError::InvalidArgument(_)
            ),
            "expected InvalidArgument (→ HTTP 400), got {err:?}"
        );
    }

    #[test]
    fn test_sanitize_rejects_unsupported_inbound_allow_net() {
        // FFI callers (C/Go) set the spec directly, bypassing try_from —
        // sanitize() is the create-time backstop for those paths.
        let mut opts = BoxOptions {
            inbound_network: NetworkSpec::Enabled {
                allow_net: vec!["10.0.0.0/8".to_string()],
            },
            ..Default::default()
        };
        let err = opts.sanitize().unwrap_err();
        assert!(err.to_string().contains("not supported yet"));
        // POL-356: same HTTP-mapping requirement as the try_from path above —
        // this backstop must not silently regress to a 500.
        assert!(
            matches!(
                err,
                boxlite_shared::errors::BoxliteError::InvalidArgument(_)
            ),
            "expected InvalidArgument (→ HTTP 400), got {err:?}"
        );
    }

    /// Create must refuse rules that `update_outbound` refuses; otherwise a
    /// box keeps an allowlist that can never be re-sent or rolled back to.
    /// Start and import keep accepting them, so older saved boxes still run.
    #[test]
    fn test_sanitize_create_rejects_invalid_outbound_allow_net() {
        // Padding was always accepted (gvproxy and the cloud API trim it), so
        // create and update keep accepting it.
        for rule in [" example.com ", "10.0.0.0/8 ", " *.example.com"] {
            let opts = BoxOptions {
                network: NetworkSpec::Enabled {
                    allow_net: vec![rule.to_string()],
                },
                ..Default::default()
            };
            opts.sanitize_create()
                .unwrap_or_else(|err| panic!("{rule:?}: padding must stay accepted: {err}"));
        }
        for rule in ["example.com:443", "a.com,b.com", "", "  ", "10.0.0.0/33"] {
            let opts = BoxOptions {
                network: NetworkSpec::Enabled {
                    allow_net: vec![rule.to_string()],
                },
                ..Default::default()
            };
            opts.sanitize_persisted()
                .unwrap_or_else(|err| panic!("{rule:?}: a saved box must still start: {err}"));
            let err = opts.sanitize_create().unwrap_err();
            assert!(
                matches!(
                    err,
                    boxlite_shared::errors::BoxliteError::InvalidArgument(_)
                ),
                "{rule:?}: expected InvalidArgument, got {err:?}"
            );
        }
    }

    /// `VolumeSpec::managed_volume` and `VolumeSpec::bind_mount` cannot produce a mount
    /// with two origins or none, but a struct literal and the C/Go FFI both
    /// can, so sanitize() is the create-time backstop for those paths.
    #[test]
    fn test_sanitize_rejects_ambiguous_volume_origin() {
        let mut both = BoxOptions {
            volumes: vec![VolumeSpec {
                managed_volume: Some("my-data".into()),
                host_path: "/tmp/data".into(),
                guest_path: "/data".into(),
                read_only: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = both.sanitize().unwrap_err().to_string();
        assert!(err.contains("exactly one"), "{err}");

        let mut neither = BoxOptions {
            volumes: vec![VolumeSpec {
                guest_path: "/data".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = neither.sanitize().unwrap_err().to_string();
        assert!(err.contains("volume id or name"), "{err}");

        let mut empty_reference = BoxOptions {
            volumes: vec![VolumeSpec::managed_volume("   ", "/data")],
            ..Default::default()
        };
        let err = empty_reference.sanitize().unwrap_err().to_string();
        assert!(err.contains("empty managed_volume"), "{err}");
    }

    /// A box persisted before `managed_volume` existed carries only
    /// `host_path`; it must still load, as a host bind, without a migration.
    #[test]
    fn legacy_volume_json_without_managed_volume_still_loads() {
        let mut opts: BoxOptions = serde_json::from_str(
            r#"{"volumes":[{"host_path":"/tmp/data","guest_path":"/data","read_only":true}]}"#,
        )
        .expect("pre-managed_volume box config must still deserialize");

        let volume = &opts.volumes[0];
        assert_eq!(volume.managed_volume, None);
        assert_eq!(volume.host_path, "/tmp/data");
        assert!(volume.read_only);
        opts.sanitize().expect("a legacy host bind is still valid");
    }

    /// An ordinary host bind must not start writing a `managed_volume` key
    /// into persisted configs and archives — an older reader has no field for
    /// it. Same reasoning as `box_options_omits_capabilities_key_when_unspecified`.
    #[test]
    fn host_volume_omits_managed_volume_key() {
        let opts = BoxOptions {
            volumes: vec![VolumeSpec::bind_mount("/tmp/data", "/data")],
            ..Default::default()
        };

        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&opts).unwrap()).unwrap();
        let volume = &json["volumes"][0];

        assert!(
            !volume.as_object().unwrap().contains_key("managed_volume"),
            "a host bind must omit the key, not serialize null: {volume}"
        );
    }

    #[test]
    fn test_network_config_disabled_rejects_allow_net() {
        let err = NetworkSpec::try_from(OutboundNetworkConfig {
            mode: NetworkMode::Disabled,
            allow_net: vec!["example.com".to_string()],
        })
        .unwrap_err()
        .to_string();

        assert!(err.contains("network.outbound.mode=\"disabled\""));
    }

    #[test]
    fn test_network_spec_converts_to_public_network_config() {
        let config = NetworkConfig::from_specs(
            &NetworkSpec::Disabled,
            &NetworkSpec::Enabled {
                allow_net: Vec::new(),
            },
        );
        assert_eq!(config.outbound.mode, NetworkMode::Disabled);
        assert!(config.outbound.allow_net.is_empty());
        assert_eq!(config.inbound.mode, NetworkMode::Enabled);
    }

    #[test]
    fn test_sanitize_remove_on_stop_detach_incompatible() {
        let mut opts = BoxOptions {
            auto_delete: Some(1),
            detach: true,
            ..Default::default()
        };
        let err_msg = opts.sanitize().unwrap_err().to_string();
        assert!(err_msg.contains("incompatible"));
    }

    #[test]
    fn test_sanitize_valid_combinations() {
        let mut remove = BoxOptions {
            auto_delete: Some(1),
            ..Default::default()
        };
        assert!(remove.sanitize().is_ok());

        let mut keep_detached = BoxOptions {
            auto_delete: Some(0),
            detach: true,
            ..Default::default()
        };
        assert!(keep_detached.sanitize().is_ok());

        let mut keep_attached = BoxOptions {
            auto_delete: Some(0),
            ..Default::default()
        };
        assert!(keep_attached.sanitize().is_ok());
    }

    #[test]
    fn test_sanitize_allows_duplicate_automatic_ports() {
        let duplicate = PortSpec {
            host_port: None,
            guest_port: 3000,
            protocol: PortProtocol::Tcp,
            host_ip: None,
        };
        let mut opts = BoxOptions {
            ports: vec![
                duplicate.clone(),
                PortSpec {
                    host_port: Some(0),
                    host_ip: Some("0.0.0.0".to_string()),
                    ..duplicate
                },
            ],
            ..Default::default()
        };

        assert!(opts.sanitize().is_ok());
    }

    // ========================================================================
    // SecurityOptionsBuilder tests
    // ========================================================================

    #[test]
    fn test_security_builder_new() {
        let opts = SecurityOptionsBuilder::new().build();
        // Default is now the standard preset on both Linux and macOS
        // (flipped in this PR — previously Linux defaulted off, which
        // meant REST / CLI / JSON-config paths silently ran unsandboxed).
        //   - jailer enabled on Linux + macOS
        //   - seccomp enabled on Linux (no-op on macOS)
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(opts.jailer_enabled);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert!(!opts.jailer_enabled);
        #[cfg(target_os = "linux")]
        assert!(opts.seccomp_enabled);
        #[cfg(not(target_os = "linux"))]
        assert!(!opts.seccomp_enabled);
    }

    #[test]
    fn test_security_builder_presets() {
        // Two settings only: enabled (full) and disabled (master switch off,
        // every sub-protection off).
        let off = SecurityOptionsBuilder::disabled().build();
        assert!(!off.jailer_enabled);
        assert!(!off.close_fds);
        assert!(!off.sanitize_env);
        assert!(off.uid.is_none());

        let on = SecurityOptionsBuilder::enabled().build();
        assert!(on.jailer_enabled);
        assert!(on.close_fds);
        assert!(on.sanitize_env);
        assert_eq!(on, SecurityOptions::default(), "enabled is the default");
    }

    // Single source of truth for the default profile: deserializing an empty
    // object must yield exactly `SecurityOptions::default()`. This guards the
    // struct-level `#[serde(default)]`. Previously each field carried its own
    // `#[serde(default = "...")]` that diverged from `Default` — a partial JSON
    // body (e.g. a `{}` security block) silently produced a *weaker* sandbox
    // (uid unset, no resource limits, no new PID ns on Linux). Reintroducing
    // per-field serde defaults that disagree with `Default` flips this red.
    #[test]
    fn deserializing_empty_equals_default() {
        let from_json: SecurityOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(from_json, SecurityOptions::default());
    }

    // ===========================================================
    // SecurityOptions::from_preset — operator-surface contract
    //
    // CLI / REST / Go / C all funnel the setting *string* through this
    // helper. Reverting (deleting the match) flips all four red. There
    // are two settings — enable (default) and disable — each with
    // documented synonyms (on/off).
    // ===========================================================

    #[test]
    fn security_from_preset_canonical_names() {
        use crate::runtime::advanced_options::SecurityOptions;
        assert_eq!(
            SecurityOptions::from_preset("enable").unwrap(),
            SecurityOptions::enabled()
        );
        assert_eq!(
            SecurityOptions::from_preset("disable").unwrap(),
            SecurityOptions::disabled()
        );
    }

    #[test]
    fn security_from_preset_case_insensitive_and_synonyms() {
        use crate::runtime::advanced_options::SecurityOptions;
        // Casing + whitespace.
        assert_eq!(
            SecurityOptions::from_preset("  ENABLE ").unwrap(),
            SecurityOptions::enabled()
        );
        // Documented synonyms.
        assert_eq!(
            SecurityOptions::from_preset("enabled").unwrap(),
            SecurityOptions::enabled()
        );
        assert_eq!(
            SecurityOptions::from_preset("on").unwrap(),
            SecurityOptions::enabled()
        );
        assert_eq!(
            SecurityOptions::from_preset("disabled").unwrap(),
            SecurityOptions::disabled()
        );
        assert_eq!(
            SecurityOptions::from_preset("off").unwrap(),
            SecurityOptions::disabled()
        );
    }

    #[test]
    fn security_from_preset_unknown_surfaces_invalid_argument() {
        use crate::runtime::advanced_options::SecurityOptions;
        // A previously-valid 3-tier name must now be rejected too.
        let err = SecurityOptions::from_preset("maximum").expect_err("old preset must reject");
        let msg = err.to_string();
        assert!(
            msg.contains("maximum"),
            "rejection must echo the offending value; got {msg}"
        );
        assert!(
            msg.contains("enable") && msg.contains("disable"),
            "rejection must list the supported settings; got {msg}"
        );
    }

    /// Default contract: `SecurityOptions::default()` and
    /// `BoxOptions::default().advanced.security` are the fully-**enabled**
    /// profile. Reverting `Default` to the old moderate/jailer-off value flips
    /// this red.
    #[test]
    fn security_default_is_enabled() {
        use crate::runtime::advanced_options::SecurityOptions;
        let direct = SecurityOptions::default();
        let via_box = BoxOptions::default().advanced.security;
        assert_eq!(direct, SecurityOptions::enabled());
        assert_eq!(via_box, SecurityOptions::enabled());
        // Full profile: jailer master switch + fd/env hardening always on.
        assert!(direct.jailer_enabled);
        assert!(direct.close_fds);
        assert!(direct.sanitize_env);
        assert_eq!(direct.uid, Some(65534));
        assert_eq!(direct.resource_limits.max_open_files, Some(65536));
        #[cfg(target_os = "linux")]
        {
            assert!(direct.seccomp_enabled);
            assert!(direct.new_pid_ns);
            assert!(direct.chroot_enabled);
        }
    }

    #[test]
    fn test_security_builder_chaining() {
        let opts = SecurityOptionsBuilder::enabled()
            .jailer_enabled(true)
            .seccomp_enabled(false)
            .max_open_files(2048)
            .max_processes(50)
            .build();

        assert!(opts.jailer_enabled);
        assert!(!opts.seccomp_enabled);
        assert_eq!(opts.resource_limits.max_open_files, Some(2048));
        assert_eq!(opts.resource_limits.max_processes, Some(50));
    }

    #[test]
    fn test_security_builder_resource_limits() {
        let opts = SecurityOptionsBuilder::new()
            .max_open_files(1024)
            .max_file_size_bytes(1024 * 1024)
            .max_processes(100)
            .max_memory_bytes(512 * 1024 * 1024)
            .max_cpu_time_seconds(300)
            .build();

        assert_eq!(opts.resource_limits.max_open_files, Some(1024));
        assert_eq!(opts.resource_limits.max_file_size, Some(1024 * 1024));
        assert_eq!(opts.resource_limits.max_processes, Some(100));
        assert_eq!(opts.resource_limits.max_memory, Some(512 * 1024 * 1024));
        assert_eq!(opts.resource_limits.max_cpu_time, Some(300));
    }

    #[test]
    fn sanitize_preserves_configured_file_size_limit() {
        let mut options = BoxOptions {
            disk_size_gb: Some(20),
            ..BoxOptions::default()
        };
        options.sanitize().unwrap();
        assert_eq!(
            options.advanced.security.resource_limits.max_file_size,
            None
        );

        let configured_limit = 32 << 30;
        options.advanced.security.resource_limits.max_file_size = Some(configured_limit);
        options.sanitize().unwrap();
        assert_eq!(
            options.advanced.security.resource_limits.max_file_size,
            Some(configured_limit)
        );
    }

    #[test]
    fn test_security_builder_env_allowlist() {
        let opts = SecurityOptionsBuilder::new()
            .env_allowlist(vec!["FOO".to_string()])
            .allow_env("BAR")
            .allow_env("BAZ")
            .build();

        assert_eq!(opts.env_allowlist.len(), 3);
        assert!(opts.env_allowlist.contains(&"FOO".to_string()));
        assert!(opts.env_allowlist.contains(&"BAR".to_string()));
        assert!(opts.env_allowlist.contains(&"BAZ".to_string()));
    }

    #[test]
    fn test_security_builder_via_security_options() {
        // Test the convenience method on SecurityOptions
        let opts = SecurityOptions::builder().jailer_enabled(true).build();

        assert!(opts.jailer_enabled);
    }

    // ========================================================================
    // cmd/user option tests
    // ========================================================================

    #[test]
    fn test_box_options_cmd_default_is_none() {
        let opts = BoxOptions::default();
        assert!(opts.cmd.is_none());
    }

    #[test]
    fn test_box_options_user_default_is_none() {
        let opts = BoxOptions::default();
        assert!(opts.user.is_none());
    }

    #[test]
    fn test_box_options_cmd_serde_roundtrip() {
        let opts = BoxOptions {
            cmd: Some(vec!["--flag".to_string(), "value".to_string()]),
            user: Some("1000:1000".to_string()),
            ..Default::default()
        };

        let json = serde_json::to_string(&opts).unwrap();
        let opts2: BoxOptions = serde_json::from_str(&json).unwrap();

        assert_eq!(
            opts2.cmd,
            Some(vec!["--flag".to_string(), "value".to_string()])
        );
        assert_eq!(opts2.user, Some("1000:1000".to_string()));
    }

    #[test]
    fn test_box_options_cmd_serde_missing_defaults_to_none() {
        let json = r#"{
            "rootfs": {"Image": "alpine:latest"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": []
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert!(
            opts.cmd.is_none(),
            "cmd should default to None when missing from JSON"
        );
        assert!(
            opts.user.is_none(),
            "user should default to None when missing from JSON"
        );
    }

    #[test]
    fn test_box_options_cmd_explicit_in_json() {
        let json = r#"{
            "rootfs": {"Image": "docker:dind"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": [],
            "cmd": ["--iptables=false"],
            "user": "1000:1000"
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.cmd, Some(vec!["--iptables=false".to_string()]));
        assert_eq!(opts.user, Some("1000:1000".to_string()));
    }

    #[test]
    fn test_box_options_entrypoint_default_is_none() {
        let opts = BoxOptions::default();
        assert!(opts.entrypoint.is_none());
    }

    #[test]
    fn test_box_options_entrypoint_serde_roundtrip() {
        let opts = BoxOptions {
            entrypoint: Some(vec!["dockerd".to_string()]),
            cmd: Some(vec!["--iptables=false".to_string()]),
            ..Default::default()
        };

        let json = serde_json::to_string(&opts).unwrap();
        let opts2: BoxOptions = serde_json::from_str(&json).unwrap();

        assert_eq!(opts2.entrypoint, Some(vec!["dockerd".to_string()]));
        assert_eq!(opts2.cmd, Some(vec!["--iptables=false".to_string()]));
    }

    #[test]
    fn test_box_options_entrypoint_missing_defaults_to_none() {
        let json = r#"{
            "rootfs": {"Image": "alpine:latest"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": []
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert!(
            opts.entrypoint.is_none(),
            "entrypoint should default to None when missing from JSON"
        );
    }

    #[test]
    fn test_box_options_entrypoint_explicit_in_json() {
        let json = r#"{
            "rootfs": {"Image": "docker:dind"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": [],
            "entrypoint": ["dockerd"],
            "cmd": ["--iptables=false"]
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert_eq!(opts.entrypoint, Some(vec!["dockerd".to_string()]));
        assert_eq!(opts.cmd, Some(vec!["--iptables=false".to_string()]));
    }

    // ========================================================================
    // Secret tests
    // ========================================================================

    fn test_secret() -> Secret {
        Secret {
            name: "openai".to_string(),
            hosts: vec!["api.openai.com".to_string()],
            placeholder: "<BOXLITE_SECRET:openai>".to_string(),
            value: "sk-test-super-secret-key-12345".to_string(),
            headers: Some(std::collections::BTreeMap::from([(
                "Authorization".into(),
                "Bearer {value}".into(),
            )])),
        }
    }

    #[test]
    fn test_secret_serde_roundtrip() {
        let secret = test_secret();
        let json = serde_json::to_string(&secret).unwrap();
        let deserialized: Secret = serde_json::from_str(&json).unwrap();
        assert_eq!(secret, deserialized);
        // Value IS serialized (needed for DB persistence)
        assert!(json.contains("sk-test-super-secret-key-12345"));
    }

    #[test]
    fn test_secret_env_key_valid_names() {
        let cases = [
            ("openai", "BOXLITE_SECRET_OPENAI"),
            ("my_key", "BOXLITE_SECRET_MY_KEY"),
            ("KEY123", "BOXLITE_SECRET_KEY123"),
            ("a-b-c", "BOXLITE_SECRET_A_B_C"), // hyphen → underscore
        ];
        for (name, expected) in cases {
            let secret = Secret {
                name: name.into(),
                hosts: vec![],
                placeholder: String::new(),
                value: String::new(),
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".into(),
                    "Bearer {value}".into(),
                )])),
            };
            assert_eq!(secret.env_key(), expected, "name={name:?}");
        }
    }

    #[test]
    fn test_secret_env_key_sanitizes_invalid_names() {
        let cases = [
            ("my key", "BOXLITE_SECRET_MY_KEY"), // space → _
            ("a/b/c", "BOXLITE_SECRET_A_B_C"),   // slash → _
            ("", "BOXLITE_SECRET__UNNAMED"),     // empty
            ("café", "BOXLITE_SECRET_CAF_"),     // non-ascii → _
        ];
        for (name, expected) in cases {
            let secret = Secret {
                name: name.into(),
                hosts: vec![],
                placeholder: String::new(),
                value: String::new(),
                headers: Some(std::collections::BTreeMap::from([(
                    "Authorization".into(),
                    "Bearer {value}".into(),
                )])),
            };
            assert_eq!(secret.env_key(), expected, "name={name:?}");
        }
    }

    #[test]
    fn test_secret_debug_redacts_value() {
        let secret = test_secret();
        let debug_output = format!("{:?}", secret);
        assert!(
            !debug_output.contains("sk-test-super-secret-key-12345"),
            "Debug output must not contain the secret value"
        );
        assert!(
            debug_output.contains("[REDACTED]"),
            "Debug output must contain [REDACTED]"
        );
        assert!(
            debug_output.contains("openai"),
            "Debug output should contain the secret name"
        );
    }

    #[test]
    fn test_secret_display_redacts_value() {
        let secret = test_secret();
        let display_output = format!("{}", secret);
        assert!(
            !display_output.contains("sk-test-super-secret-key-12345"),
            "Display output must not contain the secret value"
        );
        assert!(
            display_output.contains("[REDACTED]"),
            "Display output must contain [REDACTED]"
        );
    }

    #[test]
    fn test_secret_serde_json_fields() {
        let secret = test_secret();
        let value = serde_json::to_value(&secret).unwrap();
        assert!(value.get("name").unwrap().is_string());
        assert!(value.get("hosts").unwrap().is_array());
        assert!(value.get("placeholder").unwrap().is_string());
        assert!(value.get("value").unwrap().is_string());
        assert_eq!(value.get("hosts").unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_box_options_with_secrets_default() {
        let opts = BoxOptions::default();
        assert!(opts.secrets.is_empty(), "secrets should default to empty");
    }

    #[test]
    fn test_box_options_with_secrets_serde() {
        let opts = BoxOptions {
            secrets: vec![test_secret()],
            ..Default::default()
        }
        .with_secret_reference("shared");
        let json = serde_json::to_value(&opts).unwrap();
        assert_eq!(
            json["secrets"],
            serde_json::json!([test_secret(), {"secret": "shared"}])
        );
        let deserialized: CreateBoxOptions = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.secrets, opts.secrets);
    }

    #[test]
    fn local_secret_validation_rejects_a_stored_organization_reference() {
        let opts = BoxOptions::default().with_secret_reference("shared");
        let stored = serde_json::to_value(&opts).unwrap();
        assert!(serde_json::from_value::<BoxOptions>(stored).is_err());
        assert!(matches!(
            BoxOptions::try_from(opts),
            Err(BoxliteError::Unsupported(_))
        ));
    }

    #[test]
    fn test_box_options_secrets_in_json() {
        let opts = BoxOptions {
            secrets: vec![
                test_secret(),
                Secret {
                    name: "anthropic".to_string(),
                    hosts: vec!["api.anthropic.com".to_string()],
                    placeholder: "<BOXLITE_SECRET:anthropic>".to_string(),
                    value: "sk-ant-secret".to_string(),
                    headers: Some(std::collections::BTreeMap::from([(
                        "Authorization".into(),
                        "Bearer {value}".into(),
                    )])),
                },
            ],
            ..Default::default()
        };
        let json = serde_json::to_string(&opts).unwrap();
        assert!(
            json.contains("\"secrets\""),
            "JSON must contain secrets key"
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let secrets_arr = value.get("secrets").unwrap().as_array().unwrap();
        assert_eq!(secrets_arr.len(), 2);
    }

    #[test]
    fn test_box_options_secrets_missing_from_json_defaults_empty() {
        let json = r#"{
            "rootfs": {"Image": "alpine:latest"},
            "env": [],
            "volumes": [],
            "network": {"Enabled": {"allow_net": []}},
            "ports": []
        }"#;
        let opts: BoxOptions = serde_json::from_str(json).unwrap();
        assert!(
            opts.secrets.is_empty(),
            "secrets should default to empty when missing from JSON"
        );
    }

    #[test]
    fn test_security_builder_non_consuming() {
        // Verify builder can be reused (non-consuming pattern). Start from the
        // disabled profile so resource limits begin unset and the assertions
        // below isolate exactly what each `build()` added.
        let mut builder = SecurityOptionsBuilder::disabled();
        builder.max_open_files(1024);

        let opts1 = builder.build();
        let opts2 = builder.max_processes(50).build();

        // Both should have max_open_files
        assert_eq!(opts1.resource_limits.max_open_files, Some(1024));
        assert_eq!(opts2.resource_limits.max_open_files, Some(1024));

        // Only opts2 should have max_processes
        assert!(opts1.resource_limits.max_processes.is_none());
        assert_eq!(opts2.resource_limits.max_processes, Some(50));
    }

    #[test]
    fn required_headers_create_rejects_absent_null_empty() {
        for suffix in ["", ",\"headers\":null", ",\"headers\":{}"] {
            let secret = serde_json::from_str(&format!(
                r#"{{"name":"x","hosts":["api.test.com"],"placeholder":"dummy","value":"private-token"{suffix}}}"#
            )).unwrap();
            let options = BoxOptions {
                secrets: vec![secret],
                ..Default::default()
            };
            let error = options
                .validate_secrets()
                .expect_err("missing headers accepted");
            assert_eq!(
                error.to_string(),
                "invalid argument: secret \"x\" has no headers; recreate the box with headers"
            );
        }
    }

    #[test]
    fn validate_secrets_accepts_valid_secrets() {
        let opts = BoxOptions {
            secrets: vec![
                Secret {
                    name: "openai".to_string(),
                    hosts: vec!["api.openai.com".to_string()],
                    placeholder: "<BOXLITE_SECRET:openai>".to_string(),
                    value: "sk-test".to_string(),
                    headers: Some(std::collections::BTreeMap::from([(
                        "Authorization".into(),
                        "Bearer {value}".into(),
                    )])),
                },
                Secret {
                    name: "gemini".to_string(),
                    hosts: vec!["generativelanguage.googleapis.com".to_string()],
                    placeholder: "<BOXLITE_SECRET:gemini>".to_string(),
                    value: "AIza-test".to_string(),
                    headers: Some(std::collections::BTreeMap::from([(
                        "x-goog-api-key".to_string(),
                        "{value}".into(),
                    )])),
                },
            ],
            ..Default::default()
        };
        assert!(opts.validate_secrets().is_ok());
    }

    #[test]
    fn validate_secrets_rejects_empty_hosts_or_empty_host_entry() {
        let no_hosts = BoxOptions {
            secrets: vec![Secret {
                hosts: vec![],
                ..test_secret()
            }],
            ..Default::default()
        };
        assert!(no_hosts.validate_secrets().is_err());

        let empty_host = BoxOptions {
            secrets: vec![Secret {
                hosts: vec!["".to_string()],
                ..test_secret()
            }],
            ..Default::default()
        };
        assert!(empty_host.validate_secrets().is_err());
    }

    #[test]
    fn validate_secrets_rejects_empty_placeholder() {
        let empty_ph = BoxOptions {
            secrets: vec![Secret {
                placeholder: "".to_string(),
                ..test_secret()
            }],
            ..Default::default()
        };
        assert!(empty_ph.validate_secrets().is_err());
    }

    #[test]
    fn validate_secrets_rejects_invalid_or_forbidden_headers() {
        for forbidden in [
            "Host",
            "Connection",
            "Proxy-Authorization",
            "keep-alive",
            "TE",
            "Trailer",
            "upgrade",
            "content-length",
            "Transfer-Encoding",
            "",
        ] {
            let opts = BoxOptions {
                secrets: vec![Secret {
                    headers: Some(std::collections::BTreeMap::from([(
                        forbidden.to_string(),
                        "{value}".into(),
                    )])),
                    ..test_secret()
                }],
                ..Default::default()
            };
            let err = opts.validate_secrets().unwrap_err();
            assert!(
                err.to_string().contains("header"),
                "expected header error for {forbidden:?}, got: {err}"
            );
        }

        // Invalid characters for HTTP header name
        let invalid_char = BoxOptions {
            secrets: vec![Secret {
                headers: Some(std::collections::BTreeMap::from([(
                    "Bad Header: Name".to_string(),
                    "{value}".into(),
                )])),
                ..test_secret()
            }],
            ..Default::default()
        };
        assert!(invalid_char.validate_secrets().is_err());
    }

    #[test]
    fn validate_secrets_rejects_proxy_connection_headers() {
        let mut accepted_headers = Vec::new();
        for header in ["Proxy-Connection", "proxy-authenticate"] {
            let opts = BoxOptions {
                secrets: vec![Secret {
                    headers: Some(std::collections::BTreeMap::from([(
                        header.to_string(),
                        "{value}".into(),
                    )])),
                    ..test_secret()
                }],
                ..Default::default()
            };
            if opts.validate_secrets().is_ok() {
                accepted_headers.push(header);
            }
        }
        assert!(
            accepted_headers.is_empty(),
            "unexpectedly accepted: {accepted_headers:?}"
        );
    }

    #[test]
    fn secret_headers_rejects_invalid_configuration() {
        use serde_json::json;
        let cases = [
            json!({}),
            json!({"Bad Header": "{value}"}),
            json!({"Proxy-Connection": "{value}"}),
            json!({"proxy-authenticate": "{value}"}),
            json!({"X-Key": "literal"}),
            json!({"X-Key": "{value}{value}"}),
            json!({"X-Key": "{other}{value}"}),
            json!({"X-Key": "{value}\r\n"}),
            json!({"X-Key": "{value}", "x-key": "{value}"}),
        ];
        let mut accepted = Vec::new();
        for (index, headers) in cases.into_iter().enumerate() {
            let mut input = serde_json::to_value(test_secret()).unwrap();
            input["headers"] = headers;
            let secret: Secret = serde_json::from_value(input).unwrap();
            let opts = BoxOptions {
                secrets: vec![secret],
                ..Default::default()
            };
            if opts.validate_secrets().is_ok() {
                accepted.push(index);
            }
        }
        assert!(
            accepted.is_empty(),
            "accepted invalid headers cases: {accepted:?}"
        );
    }

    #[test]
    fn secret_headers_rejects_controls_in_rendered_value() {
        for control in (0u8..=31).filter(|c| *c != b'\t').chain([127]) {
            let mut secret = test_secret();
            secret.value.push(char::from(control));
            let opts = BoxOptions {
                secrets: vec![secret],
                ..Default::default()
            };
            let error = opts.validate_secrets().expect_err("control byte accepted");
            assert!(!error.to_string().contains(&opts.secrets[0].value));
        }
    }

    #[test]
    fn secret_headers_roundtrips_custom_templates() {
        let mut input = serde_json::to_value(test_secret()).unwrap();
        input["headers"] = serde_json::json!({"Authorization": "Bot {value}", "X-Key": "{value}"});
        let secret: Secret = serde_json::from_value(input.clone()).unwrap();
        let opts = BoxOptions {
            secrets: vec![secret.clone()],
            ..Default::default()
        };
        opts.validate_secrets().unwrap();
        assert_eq!(
            serde_json::to_value(secret).unwrap()["headers"],
            input["headers"]
        );
    }

    #[test]
    fn validate_secrets_rejects_conflicting_headers_on_same_host() {
        let opts = BoxOptions {
            secrets: vec![
                Secret {
                    name: "key1".to_string(),
                    hosts: vec!["api.openai.com".to_string()],
                    placeholder: "<BOXLITE_SECRET:key1>".to_string(),
                    value: "v1".to_string(),
                    headers: Some(std::collections::BTreeMap::from([(
                        "Authorization".into(),
                        "Bearer {value}".into(),
                    )])),
                },
                Secret {
                    name: "key2".to_string(),
                    hosts: vec!["api.openai.com".to_string()],
                    placeholder: "<BOXLITE_SECRET:key2>".to_string(),
                    value: "v2".to_string(),
                    headers: Some(std::collections::BTreeMap::from([(
                        "authorization".to_string(),
                        "{value}".into(),
                    )])), // same header (case-insensitive)
                },
            ],
            ..Default::default()
        };
        let err = opts.validate_secrets().unwrap_err();
        assert!(
            err.to_string().contains("conflicting secrets"),
            "got: {err}"
        );
        assert!(!err.to_string().contains("v1") && !err.to_string().contains("v2"));

        // A stored box from before the rule stays bootable.
        opts.sanitize_persisted().unwrap();
        assert_eq!(
            BoxOptions::secret_header_conflicts(opts.secrets.iter()).len(),
            1
        );
    }

    #[test]
    fn validate_secrets_rejects_empty_hosts_but_persisted_boxes_still_load() {
        let opts = BoxOptions {
            secrets: vec![Secret {
                hosts: vec![],
                ..test_secret()
            }],
            ..Default::default()
        };
        let err = opts.validate_secrets().unwrap_err();
        assert!(err.to_string().contains("hosts"), "got: {err}");
        // sanitize_create also guards adoption, which must accept a stored secret.
        opts.sanitize_create().unwrap();
        assert!(
            !err.to_string().contains(&test_secret().value),
            "got: {err}"
        );
        opts.sanitize_persisted().unwrap();
    }

    #[test]
    fn secret_serde_keeps_legacy_metadata_readable() {
        let json = r#"{"name":"test","hosts":["api.test.com"],"placeholder":"<PH>","value":"val"}"#;
        let secret: Secret = serde_json::from_str(json).unwrap();
        assert_eq!(secret.headers, None);
        assert!(secret.require_headers().is_err());
    }

    #[test]
    fn validate_secrets_allows_a_host_repeated_within_one_secret() {
        let opts = BoxOptions {
            secrets: vec![Secret {
                hosts: vec!["api.example.com".to_string(), "API.example.com".to_string()],
                ..test_secret()
            }],
            ..Default::default()
        };
        assert!(opts.validate_secrets().is_ok());
    }
}
