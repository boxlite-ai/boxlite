//! One fixed 4 KiB file per receiver, UTC day and backend. The first 24 bytes hold a format tag
//! and random series UUID, followed by little-endian u64 counters in registry
//! order. Never resize a live file. All slots use atomic access.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    os::fd::AsRawFd,
    path::Path,
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};
use uuid::Uuid;

use super::state::{self, State};
use crate::telemetry::Sdk;

const PAGE: usize = 4096;
const HEADER: usize = 24;
const TAG: &[u8; 8] = b"BLCOUNT2";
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

impl Backend {
    pub(super) const ALL: [Self; 4] = [Self::Local, Self::SelfHosted, Self::Cloud, Self::Unknown];

    pub(super) fn filename(self) -> &'static str {
        match self {
            Self::Local => "local.mmap",
            Self::SelfHosted => "self_hosted.mmap",
            Self::Cloud => "cloud.mmap",
            Self::Unknown => "unknown.mmap",
        }
    }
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
    // Recheck persisted data in the uploader, including a frozen retry.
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

    // The uploader sees a merged backend row. Only the producer knows the caller.
    pub(super) fn accepts(&self, key: &str) -> bool {
        (!key.starts_with("cli.") || self.source == "cli")
            && (!key.starts_with("sdk.") || self.source == "sdk")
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub day: NaiveDate,
    pub series_id: Uuid,
    pub backend: Backend,
    pub counts: BTreeMap<String, u64>,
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

pub(super) fn active(key: &str) -> bool {
    FEATURES
        .iter()
        .any(|(name, class)| *name == key && activates_day(class))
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
    ) -> io::Result<Page> {
        let slots = Page::slots(keys)?;
        let dir = self.day_dir(endpoint, day);
        let path = dir.join(context.backend.filename());
        if !path.try_exists()? {
            self.initialize(&path, || {
                self.identity()?;
                self.reserve_series()?;
                fs::create_dir_all(&dir)?;
                let mut initial = [0u8; PAGE];
                initial[..8].copy_from_slice(TAG);
                initial[8..HEADER].copy_from_slice(Uuid::new_v4().as_bytes());
                state::publish(&path, &initial)?;
                Ok(())
            })?;
        }
        let page = Page::open(&path)?;
        page.add(slots);
        Ok(page)
    }

    pub fn snapshot(&self, day: NaiveDate, dir: &Path, backend: Backend) -> io::Result<Snapshot> {
        let page = Page::open(&dir.join(backend.filename()))?;
        let series_id = Uuid::from_slice(&page.header()[8..]).map_err(io::Error::other)?;
        let counts = FEATURES
            .iter()
            .enumerate()
            .filter_map(|(i, (key, _))| {
                let n = u64::from_le(page.slot(i).load(Ordering::Relaxed));
                (n > 0).then(|| (key.to_string(), n))
            })
            .collect();
        Ok(Snapshot {
            day,
            series_id,
            backend,
            counts,
        })
    }
}

pub(super) struct Page(*mut libc::c_void, fs::File);

// SAFETY: Page owns the mapping. Only atomic slots are mutable and the
// mapping is never shared by reference outside the owner.
unsafe impl Send for Page {}

impl Page {
    fn slots(keys: &[&str]) -> io::Result<Vec<usize>> {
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
        Ok(slots)
    }

    pub fn cached_increment(&self, keys: &[&str]) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        if self.1.metadata()?.nlink() == 0 {
            return Ok(false);
        }
        self.add(Self::slots(keys)?);
        Ok(true)
    }

    fn add(&self, slots: Vec<usize>) {
        for i in slots {
            let slot = self.slot(i);
            let mut old = slot.load(Ordering::Relaxed);
            loop {
                let next = u64::from_le(old).saturating_add(1).to_le();
                match slot.compare_exchange_weak(old, next, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(current) => old = current,
                }
            }
        }
    }

    fn open(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if file.metadata()?.len() != PAGE as u64 || HEADER + FEATURES.len() * 8 > PAGE {
            return Err(io::Error::other("incompatible usage file size"));
        }
        // SAFETY: only fully initialized, fixed-size pages are published.
        // Unlinking does not truncate or invalidate an existing mapping.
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
        let page = Self(ptr, file);
        if &page.header()[..8] != TAG {
            return Err(io::Error::other("incompatible usage format"));
        }
        Ok(page)
    }

    fn header(&self) -> &[u8] {
        // SAFETY: the immutable header precedes all concurrently updated slots.
        unsafe { std::slice::from_raw_parts(self.0.cast(), HEADER) }
    }

    fn slot(&self, i: usize) -> &AtomicU64 {
        assert!(i < FEATURES.len());
        // SAFETY: mmap is page aligned, HEADER is 8-byte aligned, and open
        // checks that the whole registry fits. All accesses are atomic.
        unsafe { &*self.0.cast::<u8>().add(HEADER + i * 8).cast::<AtomicU64>() }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: this is the original mapping and no slot references remain.
        unsafe {
            libc::munmap(self.0, PAGE);
        }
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
        assert!(active("box.list"));
        assert!(active("cli.list"));
        assert!(!active("opt.exec.async"));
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
        let file = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().unwrap() == "mmap")
            .unwrap();
        assert_eq!(file, dir.join("cloud.mmap"));
        let first = state.snapshot(day, &dir, ctx.backend).unwrap();
        state
            .increment("url", day, &ctx, &["execution.start"])
            .unwrap();
        let next = state.snapshot(day, &dir, ctx.backend).unwrap();
        assert_eq!(next.series_id, first.series_id);
        assert_eq!(next.counts["execution.start"], 2);
        assert_eq!(next.counts["opt.exec.async"], 1);
        assert_eq!(next.backend, Backend::Cloud);
        assert!(!state.day_dir("other", day).exists());
    }
}
