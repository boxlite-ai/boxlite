//! Regional Compute Engine adapter. A durable decision precedes each mutation.
//! Read APIs can be retried. POST/DELETE results must instead be reconciled.
mod capacity;
mod instances;
mod operations;
mod release;
mod transport;

use crate::Result;
pub use capacity::{Budget, Candidate};
pub use instances::{Disk, Vm};
pub use operations::{Failure, Receipt, Report};
pub use release::{Batch, Image, Release};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use transport::{Service, Transport};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Config {
    pub environment: String,
    pub project: String,
    pub region: String,
    pub pool_id: String,
    pub config_version: u64,
    pub network: String,
    pub subnet: String,
    pub bucket: String,
    pub template: String,
    pub template_version: String,
    pub endpoints: Endpoints,
    pub storage: Storage,
    /// Only include combinations qualified against this template and both disks.
    pub machines: Vec<Machine>,
    #[serde(default)]
    pub safety: BTreeMap<String, u64>,
    pub hourly_budget_micros: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Machine {
    pub machine: String,
    pub zone: String,
    /// Fully loaded VM and disk price, in micro USD per hour.
    pub cost: u64,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Storage {
    pub boot_gib: u64,
    pub data_gib: u64,
    pub iops: u64,
    pub throughput_mibps: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Endpoints {
    pub api: String,
    pub envoy: String,
    pub otlp: String,
}

fn name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn number(value: &Value) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    Ok(value.as_str().ok_or("missing GCE numeric field")?.parse()?)
}

fn array(value: &Value) -> Result<&Vec<Value>> {
    value.as_array().ok_or_else(|| "missing GCE array".into())
}

fn last(value: &Value) -> Result<&str> {
    value
        .as_str()
        .and_then(|s| s.rsplit('/').next())
        .filter(|s| name(s))
        .ok_or_else(|| "invalid GCE path".into())
}

fn identity(id: &str) -> bool {
    id.parse::<u64>()
        .is_ok_and(|n| n > 0 && n.to_string() == id)
}

fn vm_prefix(environment: &str, plan: &str) -> String {
    if environment == "ultra" {
        format!("ultra-next-{plan}-")
    } else {
        format!("next-{plan}-")
    }
}

impl Config {
    pub(crate) fn native_delivery_shape(&self) -> bool {
        self.environment == "ultra"
            && !self.is_mock_pool()
            && self.region == "us-east5"
            && self.storage.boot_gib == 100
            && self.storage.data_gib == 640
            && !self.machines.is_empty()
            && self
                .machines
                .iter()
                .all(|m| m.machine == "n4-standard-32" && m.cost <= 3_750_000)
    }

    pub(crate) fn is_mock_pool(&self) -> bool {
        self.bucket.starts_with("ultra-mock-")
    }

    pub(crate) fn channel(&self) -> &'static str {
        if self.is_mock_pool() {
            "mock"
        } else {
            "release"
        }
    }

    fn zone(&self, z: &str) -> bool {
        z.strip_prefix(&self.region).is_some_and(|suffix| {
            suffix.len() == 2 && suffix.starts_with('-') && name(&suffix[1..])
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.environment == "ultra" {
            if std::env::var("CP_ULTRA_PROJECT").as_deref() != Ok(self.project.as_str())
                || self.network != "ultra"
                || self.subnet != "ultra"
                || self.template != format!("ultra-runner-{}", self.template_version)
                || !name(&self.bucket)
                || !self.bucket.starts_with("ultra-")
            {
                return Err("ultra requires its own network, template and release bucket in the configured project".into());
            }
        } else if self.bucket.starts_with("ultra-") || self.template.starts_with("ultra-runner-") {
            return Err("ultra resources outside ultra".into());
        }
        let mut seen = HashSet::new();
        if ![
            &self.environment,
            &self.project,
            &self.region,
            &self.network,
            &self.subnet,
            &self.template,
            &self.template_version,
        ]
        .into_iter()
        .all(|s| name(s))
            || !self.bucket.split('.').all(name)
            || self.pool_id != format!("{}-{}-next", self.environment, self.region)
            || self.config_version == 0
            || self.machines.is_empty()
            || self.machines.iter().any(|m| {
                !name(&m.machine)
                    || !self.zone(&m.zone)
                    || !seen.insert((&m.machine, &m.zone))
                    || m.cost == 0
                    || !m.capabilities.iter().any(|c| c == "kvm")
            })
        {
            return Err("invalid new-pool GCE scope or machine qualification".into());
        }
        let s = &self.storage;
        if !(10..=65536).contains(&s.boot_gib)
            || !(10..=65536).contains(&s.data_gib)
            || !(3000..=160000).contains(&s.iops)
            || !(140..=2400).contains(&s.throughput_mibps)
        {
            return Err("invalid Hyperdisk Balanced configuration".into());
        }
        for (raw, prefix) in [
            (&self.endpoints.api, "https://api"),
            (&self.endpoints.envoy, "redis://envoy"),
            (&self.endpoints.otlp, "http://otel"),
        ] {
            let expected = format!("{prefix}.{}.internal:", self.environment);
            if !raw
                .strip_prefix(&expected)
                .is_some_and(|s| s.parse::<u16>().is_ok_and(|p| p > 0 && p.to_string() == s))
            {
                return Err("invalid Runner DNS, port, environment or credentials".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Cloud {
    config: Config,
    transport: Transport,
}

impl Cloud {
    /// Workstation probes make many reads across a WAN before one fenced submission.
    pub fn with_read_retries(mut self) -> Self {
        self.transport.retry_reads = true;
        self
    }

    pub fn new(config: Config, auth: cp_http::Credentials) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            transport: Transport::authenticated(auth)?,
        })
    }

    pub fn workload(config: Config) -> Result<Self> {
        config.validate()?;
        let mut transport = Transport::workload()?;
        if let Some(mode) = std::env::var_os("CP_ULTRA_NATIVE_DELIVERY") {
            if mode != "mac" || !config.native_delivery_shape() {
                return Err("invalid native Mac delivery scope".into());
            }
            transport.mac_delivery = true;
        }
        if let Some(mode) = std::env::var_os("CP_ULTRA_MAC_DELIVERY") {
            if mode != "1" || config.environment != "ultra" || !config.is_mock_pool() {
                return Err("Mac delivery requires an ultra mock pool".into());
            }
            transport.mac_delivery = true;
        }
        Ok(Self { config, transport })
    }

    pub(crate) fn mac_delivery(&self) -> bool {
        self.transport.mac_delivery
    }

    pub fn local(config: Config, origin: &str) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            transport: Transport::local(origin)?,
        })
    }

    async fn compute(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let target = format!("compute/v1/projects/{}{}", self.config.project, path);
        self.transport
            .json(Service::Compute, method, &target, params, body)
            .await
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.compute(Method::GET, path, &[], None).await
    }
}

#[cfg(test)]
mod tests;
