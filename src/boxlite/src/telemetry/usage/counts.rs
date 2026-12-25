//! The registered counter names and the client description sent with them.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, sync::LazyLock};

use crate::telemetry::Sdk;

static FEATURES: LazyLock<Vec<(&str, &str)>> = LazyLock::new(|| {
    include_str!("features.tsv")
        .lines()
        .filter_map(|s| s.split_once('\t'))
        .collect()
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Local,
    SelfHosted,
    Cloud,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Context {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk: Option<Sdk>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    pub runtime_version: String,
    pub backend: Backend,
    pub ci: String,
}

impl Context {
    // Recheck flushed data in the uploader. Another version may have written it.
    pub(super) fn valid(&self) -> bool {
        let version = |s: &str| {
            let digits =
                |n: &str| (1..=5).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit());
            s == "unknown"
                || s.split_once('.')
                    .is_some_and(|(a, b)| digits(a) && digits(b))
        };
        matches!(self.ci.as_str(), "yes" | "no" | "unknown")
            && version(&self.runtime_version)
            && match (
                self.source.as_str(),
                self.sdk,
                &self.sdk_version,
                &self.cli_version,
            ) {
                ("cli", None, None, Some(v)) => version(v),
                (
                    "sdk",
                    Some(Sdk::Python | Sdk::Go | Sdk::Node | Sdk::Rust | Sdk::C),
                    Some(v),
                    None,
                ) => version(v),
                _ => false,
            }
    }

    pub fn new(client: Sdk, backend: Backend) -> Option<Self> {
        if matches!(client, Sdk::Serve | Sdk::Unknown) {
            return None;
        }
        let cli = client == Sdk::Cli;
        let version = env!("CARGO_PKG_VERSION");
        let version = version.rsplit_once('.').map_or(version, |(v, _)| v);
        Some(Self {
            source: if cli { "cli" } else { "sdk" }.into(),
            sdk: (!cli).then_some(client),
            sdk_version: (!cli).then(|| version.into()),
            cli_version: cli.then(|| version.into()),
            runtime_version: version.into(),
            backend,
            ci: if std::env::var_os("CI").is_some() {
                "yes"
            } else {
                "no"
            }
            .into(),
        })
    }
}

pub(super) fn classify(counts: &BTreeMap<String, u64>) -> io::Result<bool> {
    if counts.is_empty() {
        return Err(io::Error::other("empty telemetry batch"));
    }
    let mut has_activity = false;
    for (key, n) in counts {
        let Some((_, class)) = FEATURES.iter().find(|(name, _)| *name == key) else {
            return Err(io::Error::other("unregistered telemetry feature"));
        };
        if !(1..=i64::MAX as u64).contains(n) {
            return Err(io::Error::other("invalid telemetry counter"));
        }
        has_activity |= activates_day(class);
    }
    Ok(has_activity)
}

// First-use markers and backfilled deltas must agree on what counts as usage.
fn activates_day(class: &str) -> bool {
    matches!(class, "A" | "Q")
}

/// Resolve the complete call before recording any of it.
/// Multiple occurrences of one option increment its counter once.
pub(super) struct Slots(Vec<usize>);

impl Slots {
    pub(super) fn resolve(keys: &[&str]) -> io::Result<Self> {
        let mut slots = Vec::with_capacity(keys.len().min(FEATURES.len()));
        for key in keys {
            let index = FEATURES
                .iter()
                .position(|(name, _)| name == key)
                .ok_or_else(|| io::Error::other("unregistered telemetry feature"))?;
            if !slots.contains(&index) {
                slots.push(index);
            }
        }
        Ok(Self(slots))
    }

    pub(super) fn active(&self) -> bool {
        self.0.iter().any(|&i| activates_day(FEATURES[i].1))
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.0.iter().map(|&i| FEATURES[i].0)
    }
}

pub(super) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_and_daily_mapping() {
        assert_eq!(FEATURES.len(), 150);
        for (class, expected) in [("A", 49), ("Q", 36), ("O", 65)] {
            assert_eq!(
                FEATURES.iter().filter(|(_, c)| *c == class).count(),
                expected
            );
        }
        let names: std::collections::HashSet<_> = FEATURES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), FEATURES.len());
        assert!(Slots::resolve(&["execution.start"]).unwrap().active());
        assert!(Slots::resolve(&["box.list"]).unwrap().active());
        assert!(!Slots::resolve(&["opt.exec.async"]).unwrap().active());
        assert!(Slots::resolve(&["cli.list"]).is_err());
        assert!(Slots::resolve(&["box.create", "unregistered"]).is_err());
        let repeated =
            Slots::resolve(&["execution.start", "execution.start", "opt.exec.async"]).unwrap();
        assert_eq!(
            repeated.keys().collect::<Vec<_>>(),
            ["execution.start", "opt.exec.async"]
        );
    }
}
