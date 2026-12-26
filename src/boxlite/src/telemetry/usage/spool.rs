//! Flushed data waiting for an upload, shared by every process of one user.
//! `pending/counts.json` is one JSON object of summed counts and daily activity.
//! `pending/trace.jsonl` holds one Box event per line. Writers hold `spool.lock`
//! for one flush. An upload claims the directory with a rename.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::{
    counts::{Backend, Context, digest},
    events::{LIMIT, Trace},
    state,
};

// A different process may upload this activity later.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Target {
    pub os: String,
    pub arch: String,
}

impl Target {
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            os @ ("linux" | "macos" | "windows") => os,
            _ => "unknown",
        };
        let arch = match std::env::consts::ARCH {
            arch @ ("aarch64" | "x86_64") => arch,
            _ => "unknown",
        };
        Self {
            os: os.into(),
            arch: arch.into(),
        }
    }
}

/// One client and backend that made an activating call on one UTC day.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Active {
    pub day: NaiveDate,
    #[serde(flatten)]
    pub context: Context,
    #[serde(flatten)]
    pub target: Option<Target>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DayCounts {
    pub day: NaiveDate,
    pub backend: Backend,
    pub counts: BTreeMap<String, u64>,
}

/// The content of `counts.json`, and one flush's addition to it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Counts {
    pub counts: Vec<DayCounts>,
    pub active: Vec<Active>,
}

impl Counts {
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty() && self.active.is_empty()
    }

    pub fn add(&mut self, day: NaiveDate, backend: Backend, key: &str, n: u64) {
        let position = self
            .counts
            .iter()
            .position(|item| item.day == day && item.backend == backend);
        let item = match position {
            Some(position) => &mut self.counts[position],
            None => {
                self.counts.push(DayCounts {
                    day,
                    backend,
                    counts: BTreeMap::new(),
                });
                self.counts.last_mut().unwrap()
            }
        };
        let total = item.counts.entry(key.into()).or_default();
        *total = total.saturating_add(n);
    }

    pub fn activate(&mut self, active: &Active) {
        if !self.active.contains(active) {
            self.active.push(active.clone());
        }
    }

    fn merge(&mut self, delta: &Counts) {
        for item in &delta.counts {
            for (key, n) in &item.counts {
                self.add(item.day, item.backend, key, *n);
            }
        }
        for active in &delta.active {
            self.activate(active);
        }
    }
}

/// Everything flushed before one upload attempt.
#[derive(Default)]
pub(super) struct Claim {
    pub counts: Counts,
    pub traces: Vec<Trace>,
}

pub(super) struct Spool {
    dir: PathBuf,
    lock: PathBuf,
}

impl Spool {
    /// Receivers never share a directory, so a changed endpoint inherits nothing.
    pub fn new(root: &Path, endpoint: &str) -> Self {
        Self {
            dir: root.join("spool").join(&digest(endpoint.as_bytes())[..16]),
            lock: root.join("spool.lock"),
        }
    }

    fn pending(&self) -> PathBuf {
        self.dir.join("pending")
    }

    fn sending(&self) -> PathBuf {
        self.dir.join("sending")
    }

    fn locked(&self) -> io::Result<fs::File> {
        let file = state::open_private(&self.lock)?;
        file.lock()?;
        Ok(file)
    }

    /// Add one flush.
    pub fn write(&self, delta: &Counts, traces: &[Trace]) -> io::Result<()> {
        let _guard = self.locked()?;
        let dir = self.pending();
        fs::create_dir_all(&dir)?;
        let trace = append(&dir.join("trace.jsonl"), traces, LIMIT);
        if !delta.is_empty() {
            let path = dir.join("counts.json");
            // A damaged file is replaced by this flush.
            let mut counts: Counts = state::read(&path).unwrap_or_default().unwrap_or_default();
            counts.merge(delta);
            state::replace(&path, &counts)?;
        }
        trace
    }

    /// Take everything flushed so far. Data of an earlier attempt is deleted unsent.
    pub fn claim(&self) -> io::Result<Claim> {
        let _guard = self.locked()?;
        self.discard()?;
        match fs::rename(self.pending(), self.sending()) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Claim::default()),
            Err(e) => return Err(e),
        }
        let dir = self.sending();
        Ok(Claim {
            counts: state::read(&dir.join("counts.json"))
                .unwrap_or_default()
                .unwrap_or_default(),
            traces: read_lines(&dir.join("trace.jsonl"))?,
        })
    }

    /// Delete the claimed data, delivered or not.
    pub fn discard(&self) -> io::Result<()> {
        remove(&self.sending())
    }

    #[cfg(test)]
    pub fn flushed(&self) -> Claim {
        let dir = self.pending();
        Claim {
            counts: state::read(&dir.join("counts.json"))
                .unwrap()
                .unwrap_or_default(),
            traces: read_lines(&dir.join("trace.jsonl")).unwrap(),
        }
    }
}

fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// Lines past the size limit are dropped. The file stays one byte below the
// limit: the uploaded array is the file plus one bracket.
fn append(path: &Path, traces: &[Trace], limit: usize) -> io::Result<()> {
    if traces.is_empty() {
        return Ok(());
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let size = file.metadata()?.len();
    let mut block = Vec::new();
    // A writer killed mid-append leaves a partial line. Start on a new one.
    let mut last = *b"\n";
    if size > 0 {
        file.read_exact_at(&mut last, size - 1)?;
    }
    if last[0] != b'\n' {
        block.push(b'\n');
    }
    let mut dropped = 0usize;
    for trace in traces {
        let mut line = serde_json::to_vec(trace)?;
        line.push(b'\n');
        if size as usize + block.len() + line.len() >= limit {
            dropped += 1;
        } else {
            block.extend(line);
        }
    }
    if dropped > 0 {
        tracing::debug!(dropped, "telemetry trace file is full");
    }
    (&file).write_all(&block)
}

fn read_lines(path: &Path) -> io::Result<Vec<Trace>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut traces = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|s| !s.is_empty()) {
        match serde_json::from_slice(line) {
            Ok(trace) => traces.push(trace),
            Err(_) => tracing::debug!("ignored incomplete telemetry line"),
        }
    }
    Ok(traces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Kind, Sdk, event::Event};

    fn trace() -> Trace {
        Trace {
            context: Context::new(Sdk::Python, Backend::Local).unwrap(),
            event: Event::new(Kind::Create, uuid::Uuid::new_v4(), chrono::Utc::now()),
        }
    }

    fn counts(n: u64) -> Counts {
        let mut counts = Counts::default();
        counts.add(
            chrono::Utc::now().date_naive(),
            Backend::Local,
            "box.create",
            n,
        );
        counts
    }

    fn total(spool: &Spool) -> u64 {
        spool.flushed().counts.counts[0].counts["box.create"]
    }

    #[test]
    fn counts_stay_one_object_summed_across_flushes_and_writers() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::new(tmp.path(), "url");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let spool = Spool::new(tmp.path(), "url");
                    for _ in 0..10 {
                        spool.write(&counts(1), &[trace()]).unwrap();
                    }
                });
            }
        });
        let flushed = spool.flushed();
        assert_eq!(flushed.counts.counts.len(), 1);
        assert_eq!(total(&spool), 80);
        assert_eq!(flushed.traces.len(), 80);
        let text = fs::read_to_string(spool.pending().join("counts.json")).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["counts"].is_array());
    }

    #[test]
    fn a_damaged_counts_file_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::new(tmp.path(), "url");
        spool.write(&counts(5), &[]).unwrap();
        fs::write(spool.pending().join("counts.json"), b"{\"counts\":[{").unwrap();
        spool.write(&counts(2), &[]).unwrap();
        assert_eq!(total(&spool), 2);
    }

    #[test]
    fn trace_lines_past_the_limit_are_dropped_and_counts_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::new(tmp.path(), "url");
        let size = serde_json::to_vec(&trace()).unwrap().len() + 1;
        let fits = (LIMIT - 1) / size;
        let block: Vec<_> = (0..fits + 50).map(|_| trace()).collect();
        spool.write(&counts(1), &block).unwrap();
        spool.write(&counts(7), &[trace()]).unwrap();
        assert_eq!(spool.flushed().traces.len(), fits);
        assert_eq!(total(&spool), 8);
        let stored = fs::metadata(spool.pending().join("trace.jsonl"))
            .unwrap()
            .len() as usize;
        assert!(stored < LIMIT);
        // The events array an upload sends is the file plus one byte.
        let array = serde_json::to_vec(&spool.flushed().traces).unwrap().len();
        assert_eq!(array, stored + 1);
    }

    #[test]
    fn a_file_that_would_end_exactly_at_the_limit_drops_its_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("trace.jsonl");
        let one = trace();
        let traces = [one.clone(), one.clone(), one];
        let size = serde_json::to_vec(&traces[0]).unwrap().len() + 1;
        // Three lines are exactly the limit, and their array is one byte more.
        let limit = 3 * size;
        assert_eq!(serde_json::to_vec(&traces).unwrap().len(), limit + 1);
        append(&path, &traces, limit).unwrap();
        let stored = read_lines(&path).unwrap();
        assert_eq!(stored.len(), 2);
        assert!(serde_json::to_vec(&stored).unwrap().len() <= limit);
    }

    #[test]
    fn a_partial_line_does_not_damage_the_next_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::new(tmp.path(), "url");
        spool.write(&Counts::default(), &[trace()]).unwrap();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(spool.pending().join("trace.jsonl"))
            .unwrap();
        file.write_all(b"{\"source\":\"sdk\"").unwrap();
        spool.write(&Counts::default(), &[trace()]).unwrap();
        assert_eq!(spool.flushed().traces.len(), 2);
    }

    #[test]
    fn a_claim_takes_flushed_data_and_deletes_an_earlier_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let spool = Spool::new(tmp.path(), "url");
        spool.write(&counts(1), &[trace()]).unwrap();
        let first = spool.claim().unwrap();
        assert_eq!(first.traces.len(), 1);
        assert!(spool.sending().exists());
        // The earlier attempt never finished. Its data is not sent again.
        spool.write(&counts(2), &[]).unwrap();
        let next = spool.claim().unwrap();
        assert_eq!(next.counts.counts[0].counts["box.create"], 2);
        assert!(next.traces.is_empty());
        spool.discard().unwrap();
        assert!(!spool.sending().exists());
        assert!(spool.claim().unwrap().counts.is_empty());
    }

    #[test]
    fn receivers_do_not_share_data() {
        let tmp = tempfile::tempdir().unwrap();
        Spool::new(tmp.path(), "one")
            .write(&counts(1), &[])
            .unwrap();
        assert!(
            Spool::new(tmp.path(), "two")
                .claim()
                .unwrap()
                .counts
                .is_empty()
        );
        assert!(
            !Spool::new(tmp.path(), "one")
                .claim()
                .unwrap()
                .counts
                .is_empty()
        );
    }
}
