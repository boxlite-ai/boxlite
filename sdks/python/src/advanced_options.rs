use boxlite::VmmKind;
use boxlite::runtime::advanced_options::{
    ContainerCapabilities, HealthCheckOptions, NetworkRateLimit, ResourceLimits, SecurityOptions,
};
use pyo3::prelude::*;

use crate::util::map_err;

// ============================================================================
// Health Check Options
// ============================================================================

/// Health check options for boxes.
///
/// Defines how to periodically check if a box's guest agent is responsive.
/// Similar to Docker's HEALTHCHECK directive.
///
/// This is an advanced option - most users should rely on the defaults.
#[pyclass(name = "HealthCheckOptions")]
#[derive(Clone, Debug)]
pub struct PyHealthCheckOptions {
    /// Time between health checks (seconds).
    #[pyo3(get, set)]
    pub interval: u64,

    /// Time to wait before considering the check failed (seconds).
    #[pyo3(get, set)]
    pub timeout: u64,

    /// Number of consecutive failures before marking as unhealthy.
    #[pyo3(get, set)]
    pub retries: u32,

    /// Startup period before health checks count toward failures (seconds).
    #[pyo3(get, set)]
    pub start_period: u64,
}

#[pymethods]
impl PyHealthCheckOptions {
    #[new]
    #[pyo3(signature = (interval=30, timeout=10, retries=3, start_period=60))]
    fn new(interval: u64, timeout: u64, retries: u32, start_period: u64) -> Self {
        Self {
            interval,
            timeout,
            retries,
            start_period,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "HealthCheckOptions(interval={}s, timeout={}s, retries={}, start_period={}s)",
            self.interval, self.timeout, self.retries, self.start_period
        )
    }
}

impl From<PyHealthCheckOptions> for HealthCheckOptions {
    fn from(py_opts: PyHealthCheckOptions) -> Self {
        Self {
            interval: std::time::Duration::from_secs(py_opts.interval),
            timeout: std::time::Duration::from_secs(py_opts.timeout),
            retries: py_opts.retries,
            start_period: std::time::Duration::from_secs(py_opts.start_period),
        }
    }
}

// ============================================================================
// Security Options
// ============================================================================

/// Security isolation options for a box.
///
/// Controls how the boxlite-shim process is isolated from the host.
/// Different presets are available: `development()`, `standard()`, `maximum()`.
///
/// Example:
///     ```python
///     from boxlite import SecurityOptions
///
///     # Use preset with customizations
///     security = SecurityOptions.standard()
///     security.max_open_files = 2048
///     security.max_memory = 1024 * 1024 * 1024  # 1 GiB
///
///     # Or create from scratch
///     security = SecurityOptions(
///         jailer_enabled=True,
///         seccomp_enabled=True,
///         max_open_files=1024,
///     )
///     ```
#[pyclass(name = "SecurityOptions")]
#[derive(Clone, Debug)]
pub struct PySecurityOptions {
    /// Enable jailer isolation (Linux/macOS).
    #[pyo3(get, set)]
    pub jailer_enabled: bool,

    /// Enable seccomp syscall filtering (Linux only).
    #[pyo3(get, set)]
    pub seccomp_enabled: bool,

    /// Maximum number of open file descriptors.
    #[pyo3(get, set)]
    pub max_open_files: Option<u64>,

    /// Maximum file size in bytes.
    #[pyo3(get, set)]
    pub max_file_size: Option<u64>,

    /// Maximum number of processes.
    #[pyo3(get, set)]
    pub max_processes: Option<u64>,

    /// Maximum virtual memory in bytes.
    #[pyo3(get, set)]
    pub max_memory: Option<u64>,

    /// Maximum CPU time in seconds.
    #[pyo3(get, set)]
    pub max_cpu_time: Option<u64>,

    /// Enable network access in sandbox (macOS only).
    #[pyo3(get, set)]
    pub network_enabled: bool,

    /// Close inherited file descriptors.
    #[pyo3(get, set)]
    pub close_fds: bool,
}

#[pymethods]
impl PySecurityOptions {
    /// Create a new SecurityOptions with custom settings.
    #[new]
    #[pyo3(signature = (
        jailer_enabled=false,
        seccomp_enabled=false,
        max_open_files=None,
        max_file_size=None,
        max_processes=None,
        max_memory=None,
        max_cpu_time=None,
        network_enabled=true,
        close_fds=true,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        jailer_enabled: bool,
        seccomp_enabled: bool,
        max_open_files: Option<u64>,
        max_file_size: Option<u64>,
        max_processes: Option<u64>,
        max_memory: Option<u64>,
        max_cpu_time: Option<u64>,
        network_enabled: bool,
        close_fds: bool,
    ) -> Self {
        Self {
            jailer_enabled,
            seccomp_enabled,
            max_open_files,
            max_file_size,
            max_processes,
            max_memory,
            max_cpu_time,
            network_enabled,
            close_fds,
        }
    }

    /// Development mode: minimal isolation for debugging.
    ///
    /// Use this when debugging issues where isolation interferes.
    #[staticmethod]
    fn development() -> Self {
        Self {
            jailer_enabled: false,
            seccomp_enabled: false,
            max_open_files: None,
            max_file_size: None,
            max_processes: None,
            max_memory: None,
            max_cpu_time: None,
            network_enabled: true,
            close_fds: false,
        }
    }

    /// Standard mode: recommended for most use cases.
    ///
    /// Enables jailer on Linux/macOS and seccomp on Linux.
    #[staticmethod]
    fn standard() -> Self {
        Self {
            jailer_enabled: cfg!(any(target_os = "linux", target_os = "macos")),
            seccomp_enabled: cfg!(target_os = "linux"),
            max_open_files: None,
            max_file_size: None,
            max_processes: None,
            max_memory: None,
            max_cpu_time: None,
            network_enabled: true,
            close_fds: true,
        }
    }

    /// Maximum mode: all isolation features enabled.
    ///
    /// Use this for untrusted workloads (AI sandbox, multi-tenant).
    #[staticmethod]
    fn maximum() -> Self {
        Self {
            jailer_enabled: true,
            seccomp_enabled: cfg!(target_os = "linux"),
            max_open_files: Some(1024),
            max_file_size: None,
            max_processes: Some(100),
            max_memory: None,   // Let VM config handle this
            max_cpu_time: None, // Let VM config handle this
            network_enabled: true,
            close_fds: true,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "SecurityOptions(jailer_enabled={}, seccomp_enabled={}, max_open_files={:?})",
            self.jailer_enabled, self.seccomp_enabled, self.max_open_files
        )
    }
}

impl From<PySecurityOptions> for SecurityOptions {
    fn from(py_opts: PySecurityOptions) -> Self {
        SecurityOptions {
            jailer_enabled: py_opts.jailer_enabled,
            seccomp_enabled: py_opts.seccomp_enabled,
            network_enabled: py_opts.network_enabled,
            close_fds: py_opts.close_fds,
            resource_limits: ResourceLimits {
                max_open_files: py_opts.max_open_files,
                max_file_size: py_opts.max_file_size,
                max_processes: py_opts.max_processes,
                max_memory: py_opts.max_memory,
                max_cpu_time: py_opts.max_cpu_time,
            },
            ..Default::default()
        }
    }
}

// ============================================================================
// Advanced Options
// ============================================================================

/// Linux capability policy for the container process.
#[pyclass(name = "ContainerCapabilities")]
#[derive(Clone, Debug, Default)]
pub struct PyContainerCapabilities {
    /// Capabilities added to BoxLite's Docker-compatible baseline.
    #[pyo3(get, set)]
    pub add: Vec<String>,

    /// Capabilities removed from the resulting capability set.
    #[pyo3(get, set)]
    pub drop: Vec<String>,
}

#[pymethods]
impl PyContainerCapabilities {
    #[new]
    #[pyo3(signature = (add=vec![], drop=vec![]))]
    fn new(add: Vec<String>, drop: Vec<String>) -> Self {
        Self { add, drop }
    }

    fn __repr__(&self) -> String {
        format!(
            "ContainerCapabilities(add={:?}, drop={:?})",
            self.add, self.drop
        )
    }
}

impl From<PyContainerCapabilities> for ContainerCapabilities {
    fn from(capabilities: PyContainerCapabilities) -> Self {
        Self {
            add: capabilities.add,
            drop: capabilities.drop,
        }
    }
}

/// Bandwidth caps for a box's network interface, in kilobits per second, from
/// the box's point of view: `tx_kbps` is what the box sends (guest to
/// internet), `rx_kbps` is what reaches it (internet to guest).
///
/// `None` or `0` leaves a direction unset: uncapped on a local runtime, the
/// organisation's limit on a hosted server, which rejects a higher cap. Burst
/// allowances, packet-rate and connection limits are platform policy and have
/// no attribute here.
#[pyclass(name = "NetworkRateLimit")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PyNetworkRateLimit {
    #[pyo3(get, set)]
    pub tx_kbps: Option<u64>,
    #[pyo3(get, set)]
    pub rx_kbps: Option<u64>,
}

#[pymethods]
impl PyNetworkRateLimit {
    #[new]
    #[pyo3(signature = (tx_kbps=None, rx_kbps=None))]
    fn new(tx_kbps: Option<u64>, rx_kbps: Option<u64>) -> PyResult<Self> {
        NetworkRateLimit::from(Self { tx_kbps, rx_kbps })
            .validate()
            .map_err(map_err)?;
        Ok(Self { tx_kbps, rx_kbps })
    }

    fn __repr__(&self) -> String {
        format!(
            "NetworkRateLimit(tx_kbps={:?}, rx_kbps={:?})",
            self.tx_kbps, self.rx_kbps
        )
    }
}

impl From<PyNetworkRateLimit> for NetworkRateLimit {
    fn from(limit: PyNetworkRateLimit) -> Self {
        Self {
            tx_kbps: limit.tx_kbps,
            rx_kbps: limit.rx_kbps,
        }
    }
}

impl From<NetworkRateLimit> for PyNetworkRateLimit {
    fn from(limit: NetworkRateLimit) -> Self {
        Self {
            tx_kbps: limit.tx_kbps,
            rx_kbps: limit.rx_kbps,
        }
    }
}

/// Advanced options for expert users.
///
/// Entry-level users can ignore this — defaults are compatibility-focused.
#[pyclass(name = "AdvancedBoxOptions")]
#[derive(Clone, Debug)]
pub struct PyAdvancedBoxOptions {
    /// Full privilege inside the guest; host sandbox policy is unchanged.
    #[pyo3(get, set)]
    pub privileged: bool,
    /// Security isolation options.
    #[pyo3(get, set)]
    pub security: Option<PySecurityOptions>,

    /// Health check options.
    #[pyo3(get, set)]
    pub health_check: Option<PyHealthCheckOptions>,

    /// Linux capability policy for the container process.
    ///
    /// `None` when the caller never passes `capabilities=` — distinct from
    /// an explicit, empty policy, the same distinction the core
    /// `AdvancedBoxOptions.capabilities` makes. Collapsing this to a
    /// concrete default here would make every security/health-check-only
    /// `AdvancedBoxOptions` look like it explicitly asked for an empty
    /// capability override.
    #[pyo3(get, set)]
    pub capabilities: Option<PyContainerCapabilities>,

    /// VMM backend (`"libkrun"` or `"native"`). `None` uses the runtime default.
    pub vmm: Option<String>,

    /// Bandwidth caps for the box's network interface. `None` leaves both
    /// directions to the runtime.
    #[pyo3(get, set)]
    pub network_rate_limit: Option<PyNetworkRateLimit>,
}

fn validate_vmm(vmm: Option<String>) -> boxlite::BoxliteResult<Option<String>> {
    match vmm {
        Some(value) => {
            let kind = VmmKind::parse_selectable(&value)?;
            Ok(Some(kind.as_str().to_string()))
        }
        None => Ok(None),
    }
}

#[pymethods]
impl PyAdvancedBoxOptions {
    #[new]
    #[pyo3(signature = (security=None, health_check=None, capabilities=None, privileged=false, vmm=None, network_rate_limit=None))]
    fn new(
        security: Option<PySecurityOptions>,
        health_check: Option<PyHealthCheckOptions>,
        capabilities: Option<PyContainerCapabilities>,
        privileged: bool,
        vmm: Option<String>,
        network_rate_limit: Option<PyNetworkRateLimit>,
    ) -> PyResult<Self> {
        let vmm = validate_vmm(vmm).map_err(map_err)?;
        Ok(Self {
            security,
            health_check,
            capabilities,
            privileged,
            vmm,
            network_rate_limit,
        })
    }

    #[getter]
    fn vmm(&self) -> Option<String> {
        self.vmm.clone()
    }

    #[setter]
    fn set_vmm(&mut self, vmm: Option<String>) -> PyResult<()> {
        self.vmm = validate_vmm(vmm).map_err(map_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_package_on_import_path(py: Python<'_>) {
        let path = py.import("sys").unwrap().getattr("path").unwrap();
        let package_root = env!("CARGO_MANIFEST_DIR");
        if !path.contains(package_root).unwrap() {
            path.call_method1("insert", (0, package_root)).unwrap();
        }
    }

    #[test]
    fn vmm_defaults_to_none_and_accepts_selectable_values() {
        let default_opts = PyAdvancedBoxOptions::new(None, None, None, false, None, None).unwrap();
        assert_eq!(default_opts.vmm(), None);

        for vmm in ["libkrun", "native"] {
            let opts =
                PyAdvancedBoxOptions::new(None, None, None, false, Some(vmm.into()), None).unwrap();
            assert_eq!(opts.vmm().as_deref(), Some(vmm));
        }
    }

    #[test]
    fn vmm_setter_updates_and_resets_to_none() {
        let mut opts =
            PyAdvancedBoxOptions::new(None, None, None, false, Some("libkrun".into()), None)
                .unwrap();
        assert_eq!(opts.vmm().as_deref(), Some("libkrun"));

        opts.set_vmm(Some("native".into())).unwrap();
        assert_eq!(opts.vmm().as_deref(), Some("native"));

        opts.set_vmm(None).unwrap();
        assert_eq!(opts.vmm(), None);
    }

    #[test]
    fn vmm_rejects_invalid_values_with_invalid_argument_error() {
        Python::attach(|py| {
            put_package_on_import_path(py);
            for invalid in ["", "firecracker", "NATIVE", "Libkrun", "bogus"] {
                let err =
                    PyAdvancedBoxOptions::new(None, None, None, false, Some(invalid.into()), None)
                        .expect_err("invalid vmm must fail constructor");
                assert_eq!(err.get_type(py).name().unwrap(), "InvalidArgumentError");

                let mut opts = PyAdvancedBoxOptions::new(
                    None,
                    None,
                    None,
                    false,
                    Some("libkrun".into()),
                    None,
                )
                .unwrap();
                let err = opts
                    .set_vmm(Some(invalid.into()))
                    .expect_err("invalid vmm must fail setter");
                assert_eq!(err.get_type(py).name().unwrap(), "InvalidArgumentError");
                assert_eq!(opts.vmm().as_deref(), Some("libkrun"));
            }
        });
    }
}
