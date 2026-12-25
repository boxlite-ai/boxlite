//! One append-only stream per destination and UTC day. Snapshot selection
//! operates on complete Box groups, never on individual lifecycle events.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::Path,
};
use uuid::Uuid;

use super::{
    counts::Context,
    state::{self, State},
};
use crate::telemetry::event::Event;

pub(super) const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Trace {
    #[serde(flatten)]
    pub context: Context,
    #[serde(flatten)]
    pub event: Event,
}

impl State {
    // A private random seed gives each user a different pseudonym, even for
    // the same public Box ID. Never put the seed or raw ID on the wire.
    pub fn reference(&self, namespace: &str, id: &str) -> io::Result<Uuid> {
        let path = self.root.join("salt.json");
        let seed = match state::read::<Uuid>(&path)? {
            Some(seed) => seed,
            None => {
                self.initialize(&path, || {
                    state::publish(&path, &serde_json::to_vec(&Uuid::new_v4())?)?;
                    Ok(())
                })?;
                state::read(&path)?.ok_or_else(|| io::Error::other("missing seed"))?
            }
        };
        let hash = Sha256::new()
            .chain_update(seed.as_bytes())
            .chain_update(namespace.as_bytes())
            .chain_update([0])
            .chain_update(id.as_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
    }

    pub fn append(&self, endpoint: &str, context: &Context, event: Event) -> io::Result<()> {
        if event.box_ref.is_none() {
            return Ok(());
        }
        let dir = self.day_dir(endpoint, event.timestamp.date_naive());
        let mut line = serde_json::to_vec(&Trace {
            context: context.clone(),
            event,
        })?;
        line.push(b'\n');
        let path = dir.join("active.jsonl");
        if !dir.try_exists()? {
            fs::create_dir_all(&dir)?;
        }
        use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
        for _ in 0..2 {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            self.lock(&file, state::Wait::Call)?;
            // A sender may have sealed this inode while we opened it.
            let meta = file.metadata()?;
            if !path.symlink_metadata().is_ok_and(|m| m.ino() == meta.ino()) {
                continue;
            }
            let current = meta.len();
            let mut last = *b"\n";
            if current > 0 {
                file.read_exact_at(&mut last, current - 1)?;
            }
            if last[0] != b'\n' {
                line.insert(0, b'\n');
            }
            let _budget = self.reserve_trace(endpoint, current, line.len() as u64)?;
            return file.write_all(&line);
        }
        Err(io::Error::other("journal rotated during append"))
    }
}

pub(super) fn sample(paths: &[std::path::PathBuf], limit: usize) -> io::Result<Vec<Trace>> {
    let mut groups = BTreeMap::<Uuid, (usize, Vec<Trace>)>::new();
    for path in paths {
        for trace in read_lines(path)? {
            if !trace.context.valid() {
                continue;
            }
            let Some(id) = trace.event.box_ref else {
                continue;
            };
            let group = groups.entry(id).or_default();
            group.0 += serde_json::to_vec(&trace)?.len() + 1;
            group.1.push(trace);
        }
    }
    // Count a comma after each event. The last comma becomes the closing
    // bracket. Order by the pseudorandom reference for stable replay.
    let mut bytes = 1;
    let mut selected = Vec::new();
    for (size, mut traces) in groups.into_values() {
        if bytes + size <= limit {
            traces.sort_by_key(|t| t.event.timestamp);
            bytes += size;
            selected.extend(traces);
        } else {
            tracing::debug!(skipped = traces.len(), "trace group exceeded upload budget");
        }
    }
    Ok(selected)
}

fn read_lines(path: &Path) -> io::Result<Vec<Trace>> {
    let bytes = fs::read(path)?;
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
    use crate::telemetry::{Kind, Sdk, usage::counts::Backend};

    #[test]
    fn trace_budget_is_shared_until_the_periodic_claim() {
        use crate::telemetry::usage::schedule::Target;
        use chrono::{Duration, Utc};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let state = State::acquire(&root).unwrap();
        let sdk = Context::new(Sdk::Python, Backend::Cloud).unwrap();
        let cli = Context::new(Sdk::Cli, Backend::Local).unwrap();
        let today = Utc::now().date_naive();
        let midnight = today.and_hms_opt(0, 0, 0).unwrap().and_utc();
        let start = midnight - Duration::minutes(30);
        let mut schedule = state.schedule(start, 1).unwrap();
        schedule
            .register(&state, "one", &sdk, &Target::current(), start, true)
            .unwrap();
        let mut event = Event::new(Kind::Start, Uuid::new_v4(), chrono::Utc::now());
        event.timestamp = start;
        let path = state
            .day_dir("one", start.date_naive())
            .join("active.jsonl");
        state.append("one", &sdk, event.clone()).unwrap();
        let length = fs::metadata(&path).unwrap().len() as usize;
        for _ in 1..(LIMIT - 1) / length {
            state.append("one", &sdk, event.clone()).unwrap();
        }
        assert!(state.append("one", &sdk, event.clone()).is_err());
        assert!(fs::metadata(&path).unwrap().len() <= LIMIT as u64);
        let old = state.pending("one", start.date_naive()).unwrap();
        state.settle("one", &old, today).unwrap();
        let writer = State::producer(&root, state::unhurried(), state::unhurried()).unwrap();
        let mut schedule = state.schedule(midnight, 1).unwrap();
        schedule
            .register(&state, "one", &cli, &Target::current(), midnight, true)
            .unwrap();
        schedule.claim(&state, midnight, "one").unwrap().unwrap();
        event.timestamp = midnight;
        assert!(writer.append("one", &sdk, event.clone()).is_err());
        writer.append("two", &sdk, event.clone()).unwrap();
        let due = start + Duration::hours(1);
        schedule.claim(&state, due, "one").unwrap().unwrap();
        event.timestamp = due;
        writer.append("one", &cli, event).unwrap();
    }

    #[test]
    fn sampling_omits_execution_lines_without_losing_the_box() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("state")).unwrap();
        let ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let mut event = Event::new(Kind::Create, Uuid::new_v4(), chrono::Utc::now());
        let path = state
            .day_dir("url", event.timestamp.date_naive())
            .join("active.jsonl");
        state.append("url", &ctx, event.clone()).unwrap();
        let mut line: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        for name in ["box.exec", "box.exec.completed"] {
            line["event"] = name.into();
            line["event_id"] = Uuid::new_v4().to_string().into();
            writeln!(file, "{line}").unwrap();
        }
        event.event = Kind::Stop;
        event.event_id = Uuid::new_v4();
        state.append("url", &ctx, event).unwrap();
        let traces = sample(&[path], LIMIT).unwrap();
        let kinds: Vec<_> = traces.iter().map(|t| t.event.event).collect();
        assert_eq!(kinds, [Kind::Create, Kind::Stop]);
    }

    #[test]
    fn sampling_is_grouped_inclusive_and_stable() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("state")).unwrap();
        let ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let id = state.reference("local", "original-box-id").unwrap();
        assert_eq!(id, state.reference("local", "original-box-id").unwrap());
        assert_ne!(id, state.reference("cloud", "original-box-id").unwrap());
        let event = Event::new(Kind::Start, id, chrono::Utc::now());
        let path = state
            .day_dir("url", event.timestamp.date_naive())
            .join("active.jsonl");
        state.append("url", &ctx, event.clone()).unwrap();
        state
            .append("url", &ctx, Event::new(Kind::Stop, id, chrono::Utc::now()))
            .unwrap();
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("original-box-id")
        );
        let paths = [path];
        let selected = sample(&paths, LIMIT).unwrap();
        assert_eq!(selected.len(), 2);
        let size = serde_json::to_vec(&selected).unwrap().len();
        assert_eq!(sample(&paths, size).unwrap().len(), 2);
        assert!(sample(&paths, size - 1).unwrap().is_empty());
    }

    #[test]
    fn concurrent_writers_keep_one_reference_and_complete_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        let ctx = Context::new(Sdk::Go, Backend::Cloud).unwrap();
        let write = || {
            let state = State::producer(&root, state::unhurried(), state::unhurried()).unwrap();
            state.identity().unwrap();
            let id = state.reference("cloud", "box").unwrap();
            for _ in 0..32 {
                let event = Event::new(Kind::Start, id, chrono::Utc::now());
                state.append("url", &ctx, event).unwrap();
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(write);
            }
        });
        let state = State::acquire(&root).unwrap();
        let batch = state
            .pending("url", chrono::Utc::now().date_naive())
            .unwrap();
        let events = sample(&batch.journals, LIMIT).unwrap();
        assert_eq!(events.len(), 16 * 32);
        let reference = events[0].event.box_ref;
        assert!(events.iter().all(|item| item.event.box_ref == reference));
    }
}
