//! Config parsing and validation (schema `blbench-config/4`).
//!
//! Validation rules (any failure → exit code 2, the run never starts):
//! 1. every `depends_on` reference must be a defined suite;
//! 2. every enabled suite must have all its transitive ancestors enabled;
//! 3. the dependency graph must be acyclic;
//! 4. the enabled subset must have a valid execution order after topological
//!    sorting (stable within a layer by declaration order);
//! 5. `introduction` is required and must be non-empty.

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashMap};

pub const CONFIG_SCHEMA: &str = "blbench-config/4";

fn default_true() -> bool {
    true
}
fn default_cpus() -> f64 {
    1.0
}
fn default_memory_mib() -> u32 {
    512
}
fn default_disk_gb() -> u32 {
    4
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema: String,
    pub run: RunConfig,
    /// The preflight section from design 3.8 (snapshot / warmup / sampler).
    /// v1 parses it but does not implement it; execution prints a notice.
    #[serde(default)]
    pub preflight: Option<Json>,
    #[serde(default)]
    pub suites: Vec<SuiteEntry>,
    #[serde(default)]
    pub report: ReportConfig,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    pub name: String,
    pub platform: PlatformConfig,
    #[serde(rename = "box")]
    pub box_spec: BoxSpec,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformConfig {
    pub url: String,
    pub api_key_env: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoxSpec {
    pub image: String,
    #[serde(default = "default_cpus")]
    pub cpus: f64,
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u32,
    #[serde(default = "default_disk_gb")]
    pub disk_gb: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteEntry {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub introduction: String,
    #[serde(default)]
    pub params: BTreeMap<String, Json>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReportConfig {
    #[serde(default)]
    pub slack: SlackConfig,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SlackConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub webhook_url_env: String,
}

pub fn load(path: &std::path::Path) -> Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config: {}", path.display()))?;
    serde_yaml::from_str(&raw)
        .with_context(|| format!("failed to parse config: {}", path.display()))
}

/// Validate the whole config; returns the indices of enabled suites in
/// topological order (stable within a layer by declaration order).
pub fn validate_and_order(cfg: &Config) -> Result<Vec<usize>> {
    if cfg.schema != CONFIG_SCHEMA {
        bail!(
            "config schema `{}` is not supported (expected `{CONFIG_SCHEMA}`)",
            cfg.schema
        );
    }
    if cfg.run.name.trim().is_empty() {
        bail!("run.name must not be empty");
    }
    if cfg.run.platform.url.trim().is_empty() {
        bail!("run.platform.url must not be empty");
    }
    if cfg.run.platform.api_key_env.trim().is_empty() {
        bail!("run.platform.api_key_env must not be empty");
    }
    if cfg.suites.is_empty() {
        bail!("suites list is empty");
    }

    let n = cfg.suites.len();
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (i, s) in cfg.suites.iter().enumerate() {
        if s.name.trim().is_empty() {
            bail!("suite at index {i} has an empty name");
        }
        if index.insert(s.name.as_str(), i).is_some() {
            bail!("duplicate suite name: {}", s.name);
        }
        if s.introduction.trim().is_empty() {
            bail!(
                "suite {} requires a non-empty introduction (1-2 English sentences describing what it measures)",
                s.name
            );
        }
    }
    for s in &cfg.suites {
        for d in &s.depends_on {
            if !index.contains_key(d.as_str()) {
                bail!(
                    "suite {} depends_on references an undefined suite: {}",
                    s.name,
                    d
                );
            }
            if d == &s.name {
                bail!("suite {} depends on itself", s.name);
            }
        }
    }
    // Every enabled suite must have all transitive ancestors enabled.
    for s in &cfg.suites {
        if !s.enabled {
            continue;
        }
        let mut stack: Vec<&str> = s.depends_on.iter().map(String::as_str).collect();
        let mut seen: Vec<&str> = Vec::new();
        while let Some(dep_name) = stack.pop() {
            if seen.contains(&dep_name) {
                continue;
            }
            seen.push(dep_name);
            let dep = &cfg.suites[index[dep_name]];
            if !dep.enabled {
                bail!(
                    "suite {} is enabled but its ancestor {} is not — disabling an ancestor while enabling a successor is not allowed; disable the whole chain together",
                    s.name,
                    dep_name
                );
            }
            stack.extend(dep.depends_on.iter().map(String::as_str));
        }
    }
    // Kahn topological sort over the full graph; stable within a layer by
    // declaration order.
    let mut indeg = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, s) in cfg.suites.iter().enumerate() {
        for d in &s.depends_on {
            let j = index[d.as_str()];
            indeg[i] += 1;
            dependents[j].push(i);
        }
    }
    let mut ready: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    ready.sort_unstable();
    let mut order = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    while let Some(&i) = ready.first() {
        ready.remove(0);
        placed[i] = true;
        order.push(i);
        for &j in &dependents[i] {
            indeg[j] -= 1;
            if indeg[j] == 0 {
                ready.push(j);
            }
        }
        ready.sort_unstable();
    }
    if order.len() != n {
        let stuck: Vec<&str> = (0..n)
            .filter(|i| !placed[*i])
            .map(|i| cfg.suites[i].name.as_str())
            .collect();
        bail!(
            "dependency graph has a cycle, involving suites: {}",
            stuck.join(", ")
        );
    }
    Ok(order
        .into_iter()
        .filter(|&i| cfg.suites[i].enabled)
        .collect())
}

/// Execution order for single-suite mode: the target plus all transitive
/// ancestors when `with_deps` is set, otherwise only the target itself.
pub fn order_with_deps(cfg: &Config, target: &str, with_deps: bool) -> Result<Vec<usize>> {
    let all = validate_and_order(cfg)?;
    let idx = cfg
        .suites
        .iter()
        .position(|s| s.name == target)
        .with_context(|| format!("suite does not exist: {target}"))?;
    if !with_deps {
        return Ok(vec![idx]);
    }
    let index: HashMap<&str, usize> = cfg
        .suites
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();
    let mut want = std::collections::BTreeSet::new();
    let mut stack = vec![idx];
    while let Some(i) = stack.pop() {
        if !want.insert(i) {
            continue;
        }
        for d in &cfg.suites[i].depends_on {
            stack.push(index[d.as_str()]);
        }
    }
    Ok(all.into_iter().filter(|i| want.contains(i)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn suite(name: &str, enabled: bool, deps: &[&str]) -> SuiteEntry {
        SuiteEntry {
            name: name.to_string(),
            enabled,
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            introduction: "test intro.".to_string(),
            params: BTreeMap::new(),
        }
    }

    fn config(suites: Vec<SuiteEntry>) -> Config {
        Config {
            schema: CONFIG_SCHEMA.to_string(),
            run: RunConfig {
                name: "t".to_string(),
                platform: PlatformConfig {
                    url: "https://api.dev.boxlite.ai".to_string(),
                    api_key_env: "BOXLITE_API_KEY".to_string(),
                },
                box_spec: BoxSpec {
                    image: "alpine:latest".to_string(),
                    cpus: 1.0,
                    memory_mib: 512,
                    disk_gb: 4,
                },
            },
            preflight: None,
            suites,
            report: ReportConfig::default(),
        }
    }

    #[test]
    fn topo_order_respects_deps_and_declaration_order() {
        let cfg = config(vec![
            suite("link-create-ramp", true, &[]),
            suite("link-start-loop", true, &["link-create-ramp"]),
            suite("b500-suite1-resident-egress", true, &[]),
            suite("b500-suite2-churn", true, &["b500-suite1-resident-egress"]),
        ]);
        let order = validate_and_order(&cfg).unwrap();
        let names: Vec<&str> = order.iter().map(|&i| cfg.suites[i].name.as_str()).collect();
        let pos = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(pos("link-create-ramp") < pos("link-start-loop"));
        assert!(pos("b500-suite1-resident-egress") < pos("b500-suite2-churn"));
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn disabled_ancestor_with_enabled_successor_is_rejected() {
        let cfg = config(vec![suite("s1", false, &[]), suite("s2", true, &["s1"])]);
        let err = validate_and_order(&cfg).unwrap_err().to_string();
        assert!(err.contains("ancestor s1 is not"), "actual error: {err}");
    }

    #[test]
    fn cycle_is_rejected() {
        let cfg = config(vec![suite("a", true, &["b"]), suite("b", true, &["a"])]);
        let err = validate_and_order(&cfg).unwrap_err().to_string();
        assert!(err.contains("cycle"), "actual error: {err}");
    }

    #[test]
    fn dangling_dependency_is_rejected() {
        let cfg = config(vec![suite("a", true, &["ghost"])]);
        let err = validate_and_order(&cfg).unwrap_err().to_string();
        assert!(err.contains("undefined"), "actual error: {err}");
    }

    #[test]
    fn empty_introduction_is_rejected() {
        let mut s = suite("a", true, &[]);
        s.introduction = "  ".to_string();
        let cfg = config(vec![s]);
        let err = validate_and_order(&cfg).unwrap_err().to_string();
        assert!(err.contains("introduction"), "actual error: {err}");
    }

    #[test]
    fn wrong_schema_is_rejected() {
        let mut cfg = config(vec![suite("a", true, &[])]);
        cfg.schema = "blbench-config/3".to_string();
        assert!(validate_and_order(&cfg).is_err());
    }

    #[test]
    fn params_roundtrip() {
        let mut s = suite("a", true, &[]);
        s.params.insert("ramp".to_string(), json!([10, 20]));
        let cfg = config(vec![s]);
        assert!(validate_and_order(&cfg).is_ok());
    }

    #[test]
    fn order_with_deps_includes_transitive_ancestors() {
        let cfg = config(vec![
            suite("s1", true, &[]),
            suite("s2", true, &["s1"]),
            suite("s3", true, &["s2"]),
        ]);
        let order = order_with_deps(&cfg, "s3", true).unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[2], 2);
        let only = order_with_deps(&cfg, "s3", false).unwrap();
        assert_eq!(only.len(), 1);
    }
}
