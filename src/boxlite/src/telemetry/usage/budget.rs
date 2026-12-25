//! Reserve journal growth in chunks. Directory scans happen on publication
//! and chunk boundaries, never on an ordinary mmap increment.
use super::{
    events,
    state::{self, State},
};
use std::{
    fs, io,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

const CHUNK: u64 = 256 * 1024;
const TRACE_LIMIT: u64 = 64 * 1024 * 1024;
const TOTAL_LIMIT: u64 = TRACE_LIMIT + 16 * 1024 * 1024;
// Newlines become commas and the closing bracket. Reserve the opening bracket.
const JOURNAL_LIMIT: u64 = events::LIMIT as u64 - 1;

fn reserved(dir: &Path, depth: u8) -> io::Result<u64> {
    let mut size = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // A temporary file may have been renamed since read_dir.
        let meta = match entry.metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        let path = entry.path();
        let mut bytes = (meta.blocks() * 512).max(meta.len());
        if meta.is_dir() && depth > 0 {
            bytes += reserved(&path, depth - 1)?;
        } else if entry.file_name() == "active.jsonl" {
            bytes = bytes.next_multiple_of(CHUNK);
        } else if path.extension().is_some_and(|ext| ext == "mmap") {
            // Reserve room for the acknowledgement, pending delta and metadata.
            bytes += 48 * 1024;
        }
        size = size.saturating_add(bytes);
    }
    Ok(size)
}

impl State {
    fn reserve(&self, bytes: u64, limit: u64) -> io::Result<()> {
        if reserved(&self.root, 3)?.saturating_add(bytes) > limit {
            return self.exhausted();
        }
        Ok(())
    }

    fn exhausted<T>(&self) -> io::Result<T> {
        // A local, content-free indicator survives restart until opt-out.
        let _ = state::open_private(&self.root.join("dropped"));
        Err(io::Error::other("telemetry storage budget exhausted"))
    }

    pub fn reserve_series(&self) -> io::Result<()> {
        self.reserve(64 * 1024, TOTAL_LIMIT)
    }

    // One counter per receiver survives midnight, sealing and acknowledgement.
    // A periodic claim holds the same lock while advancing the deadline.
    pub(super) fn existing_trace_budget(&self, endpoint: &str) -> Option<fs::File> {
        let path = self.destination(endpoint).join("trace.bytes");
        if !path.exists() {
            return None;
        }
        self.lock_trace_budget(&path)
            .map_err(|_| tracing::debug!("trace budget unavailable"))
            .ok()
    }

    fn lock_trace_budget(&self, path: &Path) -> io::Result<fs::File> {
        let file = state::open_private(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("invalid trace budget"));
        }
        self.lock(&file, state::Wait::Call)?;
        Ok(file)
    }

    pub(super) fn reserve_trace(
        &self,
        endpoint: &str,
        current: u64,
        length: u64,
    ) -> io::Result<fs::File> {
        if current.saturating_add(length) > JOURNAL_LIMIT {
            return self.exhausted();
        }
        let budget = self.lock_trace_budget(&self.destination(endpoint).join("trace.bytes"))?;
        let mut bytes = [0; 8];
        match budget.read_at(&mut bytes, 0)? {
            0 | 8 => (),
            _ => return Err(io::Error::other("incomplete trace budget")),
        }
        let used = u64::from_le_bytes(bytes).saturating_add(length);
        if used > JOURNAL_LIMIT {
            return self.exhausted();
        }
        self.reserve_append(current, length)?;
        // Charge before append. A failed write can waste quota but cannot grant extra.
        budget.write_all_at(&used.to_le_bytes(), 0)?;
        Ok(budget)
    }

    fn reserve_append(&self, current: u64, length: u64) -> io::Result<()> {
        if current.saturating_add(length) > current.next_multiple_of(CHUNK) {
            self.reserve(length.next_multiple_of(CHUNK), TRACE_LIMIT)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_clients_share_the_last_trace_reservation_across_days() {
        use crate::telemetry::{
            Kind, Sdk,
            event::Event,
            usage::counts::{Backend, Context},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let state = State::acquire(&root).unwrap();
        fs::create_dir_all(state.destination("url")).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let event = Event::new(Kind::Start, uuid::Uuid::new_v4(), chrono::Utc::now());
        let sdk = Context::new(Sdk::Python, Backend::Cloud).unwrap();
        let cli = Context::new(Sdk::Cli, Backend::Local).unwrap();
        let mut yesterday = event.clone();
        yesterday.timestamp -= chrono::Duration::days(1);
        let line = |context| {
            serde_json::to_vec(&events::Trace {
                context,
                event: event.clone(),
            })
            .unwrap()
            .len() as u64
                + 1
        };
        let room = line(cli.clone()).max(line(sdk.clone()));
        drop(state.reserve_trace("url", 0, JOURNAL_LIMIT - room).unwrap());
        let append = |context, event| {
            let writer = State::producer(&root, state::unhurried(), state::unhurried()).unwrap();
            barrier.wait();
            writer.append("url", context, event).is_ok()
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| append(&cli, yesterday));
            let b = scope.spawn(|| append(&sdk, event));
            assert_ne!(a.join().unwrap(), b.join().unwrap());
        });
        assert!(root.join("dropped").exists());
    }

    #[test]
    fn journal_exhaustion_reserves_space_for_activity() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::acquire(&dir.path().join("state")).unwrap();
        let file = fs::File::create(state.root.join("sealed.jsonl")).unwrap();
        file.set_len(TRACE_LIMIT).unwrap();
        assert!(state.reserve_append(0, 200).is_err());
        assert!(state.root.join("dropped").exists());
        state.reserve_series().unwrap();
        file.set_len(TOTAL_LIMIT).unwrap();
        assert!(state.reserve_series().is_err());
    }
}
