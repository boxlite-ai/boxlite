//! Reserve journal growth in chunks. Directory scans happen on publication
//! and chunk boundaries, never on an ordinary mmap increment.
use super::state::State;
use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

const CHUNK: u64 = 256 * 1024;
const TRACE_LIMIT: u64 = 64 * 1024 * 1024;
const TOTAL_LIMIT: u64 = TRACE_LIMIT + 16 * 1024 * 1024;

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

    pub fn exhausted(&self) -> io::Result<()> {
        // A local, content-free indicator survives restart until opt-out.
        let _ = super::state::open_private(&self.root.join("dropped"));
        Err(io::Error::other("telemetry storage budget exhausted"))
    }

    pub fn reserve_series(&self) -> io::Result<()> {
        self.reserve(64 * 1024, TOTAL_LIMIT)
    }

    pub fn reserve_append(&self, current: u64, length: u64) -> io::Result<()> {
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
