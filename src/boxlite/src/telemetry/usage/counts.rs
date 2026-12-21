//! One fixed 4 KiB file per series. The first 24 bytes hold a format tag
//! and random series UUID, followed by little-endian u64 counters in registry
//! order. Never resize a live file. All readers and writers hold State.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::fd::AsRawFd,
    path::Path,
    sync::LazyLock,
};
use uuid::Uuid;

use super::state::{self, State};
use crate::telemetry::Sdk;

const PAGE: usize = 4096;
const HEADER: usize = 24;
const TAG: &[u8; 8] = b"BLCOUNT1";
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub day: NaiveDate,
    pub series_id: Uuid,
    #[serde(flatten)]
    pub context: Context,
    pub counts: BTreeMap<String, u64>,
}

pub(super) fn active(key: &str) -> bool {
    FEATURES.contains(&(key, "A"))
}

pub(super) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

impl State {
    pub fn day_dir(&self, endpoint: &str, day: NaiveDate) -> std::path::PathBuf {
        self.root
            .join("pending")
            .join(digest(endpoint.as_bytes()))
            .join(day.to_string())
    }

    pub fn increment(
        &self,
        endpoint: &str,
        day: NaiveDate,
        context: &Context,
        keys: &[&str],
    ) -> io::Result<()> {
        let mut slots = Vec::new();
        for key in keys {
            let index = FEATURES
                .iter()
                .position(|(name, _)| name == key)
                .ok_or_else(|| io::Error::other("unregistered telemetry feature"))?;
            if !slots.contains(&index) {
                slots.push(index);
            }
        }
        let dir = self.day_dir(endpoint, day);
        let id = digest(&serde_json::to_vec(context)?);
        let path = dir.join(id).with_extension("mmap");
        if !path.try_exists()? {
            self.reserve_series()?;
            fs::create_dir_all(&dir)?;
            let mut initial = [0u8; PAGE];
            initial[..8].copy_from_slice(TAG);
            initial[8..HEADER].copy_from_slice(Uuid::new_v4().as_bytes());
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            tmp.write_all(&initial)?;
            tmp.as_file().sync_data()?;
            state::save(&path.with_extension("json"), context)?;
            tmp.persist_noclobber(&path)?;
        }
        let file = state::open_private(&path)?;
        if file.metadata()?.len() != PAGE as u64 || HEADER + FEATURES.len() * 8 > PAGE {
            return Err(io::Error::other("incompatible usage file size"));
        }
        // SAFETY: map exactly the verified file length while holding the process
        // lock. Publication only uses fully written files. No writer truncates
        // them. The mutable slice never escapes the critical section.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful mapping covers PAGE bytes until munmap below.
        let page = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), PAGE) };
        let valid = &page[..8] == TAG;
        if valid {
            for i in slots {
                let offset = HEADER + i * 8;
                let slot = &mut page[offset..offset + 8];
                let mut bytes = [0; 8];
                bytes.copy_from_slice(slot);
                slot.copy_from_slice(&u64::from_le_bytes(bytes).saturating_add(1).to_le_bytes());
            }
        }
        // SAFETY: release exactly our mapping after the last slice access.
        if unsafe { libc::munmap(ptr, PAGE) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if !valid {
            return Err(io::Error::other("incompatible usage format"));
        }
        Ok(())
    }

    pub fn snapshot(&self, day: NaiveDate, path: &Path) -> io::Result<Snapshot> {
        let bytes = fs::read(path)?;
        if bytes.len() != PAGE || &bytes[..8] != TAG {
            return Err(io::Error::other("invalid counter file"));
        }
        let context = state::read(&path.with_extension("json"))?
            .ok_or_else(|| io::Error::other("missing series metadata"))?;
        let series_id = Uuid::from_slice(&bytes[8..HEADER]).map_err(io::Error::other)?;
        let counts = FEATURES
            .iter()
            .zip(bytes[HEADER..].chunks_exact(8))
            .filter_map(|((key, _), b)| {
                let n = u64::from_le_bytes(b.try_into().ok()?);
                (n > 0).then(|| (key.to_string(), n))
            })
            .collect();
        Ok(Snapshot {
            day,
            series_id,
            context,
            counts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_and_daily_mapping() {
        assert_eq!(FEATURES.len(), 267);
        assert_eq!(
            FEATURES.iter().filter(|(_, class)| *class == "A").count(),
            127
        );
        assert!(active("execution.start"));
        assert!(!active("box.list"));
        let root = tempfile::tempdir().unwrap();
        let day = chrono::Utc::now().date_naive();
        let ctx = Context::new(Sdk::Go, Backend::Cloud).unwrap();
        let state = State::acquire(&root.path().join("usage")).unwrap();
        assert!(
            state
                .increment("url", day, &ctx, &["unregistered"])
                .is_err()
        );
        state
            .increment(
                "url",
                day,
                &ctx,
                &["execution.start", "execution.start", "opt.exec.async"],
            )
            .unwrap();
        let dir = state.day_dir("url", day);
        let file = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().unwrap() == "mmap")
            .unwrap();
        let first = state.snapshot(day, &file).unwrap();
        state
            .increment("url", day, &ctx, &["execution.start"])
            .unwrap();
        let next = state.snapshot(day, &file).unwrap();
        assert_eq!(next.series_id, first.series_id);
        assert_eq!(next.counts["execution.start"], 2);
        assert_eq!(next.counts["opt.exec.async"], 1);
        assert_eq!(next.context.sdk, Some(Sdk::Go));
        assert!(!state.day_dir("other", day).exists());
    }
}
