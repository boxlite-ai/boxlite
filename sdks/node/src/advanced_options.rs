use boxlite::runtime::advanced_options::{
    ContainerCapabilities, NetworkRateLimit, ResourceLimits, SecurityOptions,
};
use napi_derive::napi;

// ============================================================================
// Security Options
// ============================================================================

/// Security isolation options for a box.
///
/// Controls how the boxlite-shim process is isolated from the host.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsSecurityOptions {
    /// Enable jailer isolation (Linux/macOS).
    pub jailer_enabled: Option<bool>,

    /// Enable seccomp syscall filtering (Linux only).
    pub seccomp_enabled: Option<bool>,

    /// Maximum number of open file descriptors.
    pub max_open_files: Option<f64>,

    /// Maximum file size in bytes.
    pub max_file_size: Option<f64>,

    /// Maximum number of processes.
    pub max_processes: Option<f64>,

    /// Maximum virtual memory in bytes.
    pub max_memory: Option<f64>,

    /// Maximum CPU time in seconds.
    pub max_cpu_time: Option<f64>,

    /// Enable network access in sandbox (macOS only).
    pub network_enabled: Option<bool>,

    /// Close inherited file descriptors.
    pub close_fds: Option<bool>,
}

const JS_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub(crate) fn coerce_u64_limit(number: f64) -> Option<u64> {
    if !number.is_finite() || number < 0.0 || number.fract() != 0.0 {
        return None;
    }

    if number > JS_MAX_SAFE_INTEGER as f64 {
        return None;
    }

    Some(number as u64)
}

fn coerce_optional_u64_limit(value: Option<f64>) -> Option<u64> {
    value.and_then(coerce_u64_limit)
}

impl From<JsSecurityOptions> for SecurityOptions {
    fn from(js_opts: JsSecurityOptions) -> Self {
        let mut opts = SecurityOptions::default();

        if let Some(jailer_enabled) = js_opts.jailer_enabled {
            opts.jailer_enabled = jailer_enabled;
        }

        if let Some(seccomp_enabled) = js_opts.seccomp_enabled {
            opts.seccomp_enabled = seccomp_enabled;
        }

        if let Some(network_enabled) = js_opts.network_enabled {
            opts.network_enabled = network_enabled;
        }

        if let Some(close_fds) = js_opts.close_fds {
            opts.close_fds = close_fds;
        }

        opts.resource_limits = ResourceLimits {
            max_open_files: coerce_optional_u64_limit(js_opts.max_open_files),
            max_file_size: coerce_optional_u64_limit(js_opts.max_file_size),
            max_processes: coerce_optional_u64_limit(js_opts.max_processes),
            max_memory: coerce_optional_u64_limit(js_opts.max_memory),
            max_cpu_time: coerce_optional_u64_limit(js_opts.max_cpu_time),
        };

        opts
    }
}

/// Linux capability policy for the container process.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsContainerCapabilities {
    /// Capabilities added to BoxLite's Docker-compatible baseline.
    pub add: Option<Vec<String>>,

    /// Capabilities removed from the resulting capability set.
    pub drop: Option<Vec<String>>,
}

impl From<JsContainerCapabilities> for ContainerCapabilities {
    fn from(capabilities: JsContainerCapabilities) -> Self {
        Self {
            add: capabilities.add.unwrap_or_default(),
            drop: capabilities.drop.unwrap_or_default(),
        }
    }
}

/// Bandwidth caps for a box's network interface, in kilobits per second, from
/// the box's point of view: `txKbps` is what the box sends (guest to
/// internet), `rxKbps` is what reaches it (internet to guest).
///
/// Omitted or `0` leaves a direction unset: uncapped on a local runtime, the
/// organisation's limit on a hosted server, which rejects a higher cap. Burst
/// allowances, packet-rate and connection limits are platform policy and have
/// no field here.
#[napi(object)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct JsNetworkRateLimit {
    /// Guest to internet cap in kilobits per second.
    pub tx_kbps: Option<f64>,
    /// Internet to guest cap in kilobits per second.
    pub rx_kbps: Option<f64>,
}

impl TryFrom<JsNetworkRateLimit> for NetworkRateLimit {
    type Error = boxlite::BoxliteError;

    fn try_from(js: JsNetworkRateLimit) -> Result<Self, Self::Error> {
        let limit = Self {
            tx_kbps: parse_kbps(js.tx_kbps, "tx_kbps")?,
            rx_kbps: parse_kbps(js.rx_kbps, "rx_kbps")?,
        };
        limit.validate()?;
        Ok(limit)
    }
}

/// A JS number is an integer cap only when it is a non-negative safe integer.
/// `0` is the JS spelling of "unset".
fn parse_kbps(value: Option<f64>, field: &str) -> boxlite::BoxliteResult<Option<u64>> {
    value
        .filter(|kbps| *kbps != 0.0)
        .map(|kbps| {
            coerce_u64_limit(kbps).ok_or_else(|| {
                boxlite::BoxliteError::InvalidArgument(format!(
                    "advanced.network_rate_limit.{field} must be a non-negative safe integer \
                     (got {kbps})"
                ))
            })
        })
        .transpose()
}

impl From<NetworkRateLimit> for JsNetworkRateLimit {
    fn from(limit: NetworkRateLimit) -> Self {
        Self {
            tx_kbps: limit.tx_kbps.map(|kbps| kbps as f64),
            rx_kbps: limit.rx_kbps.map(|kbps| kbps as f64),
        }
    }
}

/// Expert-only box options. Released top-level security and health-check
/// fields remain on `JsBoxOptions`; new capability policy is nested here.
#[napi(object)]
#[derive(Clone, Debug)]
pub struct JsAdvancedBoxOptions {
    /// Guest-only privilege; leaves host sandbox policy unchanged.
    pub privileged: Option<bool>,
    pub capabilities: Option<JsContainerCapabilities>,
    /// VMM backend (`"libkrun"` or `"native"`). Omit for runtime default.
    #[napi(ts_type = "\"libkrun\" | \"native\"")]
    pub vmm: Option<String>,
    /// Bandwidth caps for the box's network interface.
    pub network_rate_limit: Option<JsNetworkRateLimit>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_rate_limit_converts_safe_integer_caps_and_reads_zero_as_unset() {
        use boxlite::runtime::advanced_options::NetworkRateLimit;

        let converted = NetworkRateLimit::try_from(JsNetworkRateLimit {
            tx_kbps: Some(20_000.0),
            rx_kbps: Some(0.0),
        })
        .unwrap();
        assert_eq!(converted.tx_kbps, Some(20_000));
        assert_eq!(converted.rx_kbps, None);

        let read_back = JsNetworkRateLimit::from(NetworkRateLimit {
            tx_kbps: Some(20_000),
            rx_kbps: None,
        });
        assert_eq!(read_back.tx_kbps, Some(20_000.0));
        assert_eq!(read_back.rx_kbps, None);
    }

    #[test]
    fn network_rate_limit_rejects_numbers_that_are_not_non_negative_safe_integers() {
        for invalid in [-1.0, 12.5, f64::NAN, f64::INFINITY] {
            let err = NetworkRateLimit::try_from(JsNetworkRateLimit {
                tx_kbps: Some(invalid),
                rx_kbps: None,
            })
            .expect_err("an invalid cap must be refused, not rounded");
            assert!(
                matches!(err, boxlite::BoxliteError::InvalidArgument(_)),
                "{invalid}: {err:?}"
            );
        }
    }

    #[test]
    fn coerces_safe_integer_number_limit() {
        let parsed = coerce_u64_limit(1024.0);
        assert_eq!(parsed, Some(1024));
    }

    #[test]
    fn drops_fractional_number_limit() {
        let parsed = coerce_u64_limit(12.5);
        assert_eq!(parsed, None);
    }

    #[test]
    fn drops_negative_number_limit() {
        let parsed = coerce_u64_limit(-1.0);
        assert_eq!(parsed, None);
    }

    #[test]
    fn drops_unsafe_integer_number_limit() {
        let too_large_for_number = JS_MAX_SAFE_INTEGER as f64 + 1.0;
        let parsed = coerce_u64_limit(too_large_for_number);
        assert_eq!(parsed, None);
    }

    #[test]
    fn drops_non_finite_number_limit() {
        let parsed = coerce_u64_limit(f64::INFINITY);
        assert_eq!(parsed, None);
    }
}
