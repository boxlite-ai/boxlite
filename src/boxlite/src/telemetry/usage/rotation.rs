//! The sender swaps active journals under the journal lock, so later
//! appends survive a slow POST. Counters remain writable during snapshots.
use super::{
    counts::{Snapshot, digest, is_delta},
    state::{self, State},
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) struct Pending {
    pub series: Vec<Batch>,
    pub journals: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Batch {
    pub end: Snapshot,
    pub batch_id: Option<Uuid>,
    pub counts: BTreeMap<String, u64>,
}

impl Batch {
    fn prepare(path: &Path, end: Snapshot) -> io::Result<Option<Self>> {
        let ack = state::read::<Snapshot>(&path.with_extension("ack"))?
            .filter(|a| a.series_id == end.series_id);
        let pending = path.with_extension("pending");
        let delta = is_delta(path);
        if delta && let Some(saved) = state::read::<Self>(&pending)? {
            // A crash after saving the acknowledgement can leave both files.
            if saved.end.series_id == end.series_id
                && ack.as_ref().is_none_or(|a| a.counts != saved.end.counts)
            {
                if saved.batch_id.is_none()
                    || saved.end.context != end.context
                    || saved.end.day != end.day
                {
                    return Err(io::Error::other("invalid pending count batch"));
                }
                return Ok(Some(saved));
            }
            fs::remove_file(&pending)?;
        }
        if ack.as_ref().is_some_and(|a| a.counts == end.counts) {
            if end.day < chrono::Utc::now().date_naive() {
                remove_series(path)?;
            }
            return Ok(None);
        }
        let mut counts = end.counts.clone();
        if delta && let Some(previous) = ack {
            for (key, old) in previous.counts {
                let value = counts.entry(key).or_default();
                *value = value
                    .checked_sub(old)
                    .ok_or_else(|| io::Error::other("daily counter moved backwards"))?;
            }
            counts.retain(|_, n| *n != 0);
        }
        if counts.is_empty() {
            return Ok(None);
        }
        let batch = Self {
            end,
            batch_id: delta.then(Uuid::new_v4),
            counts,
        };
        if delta {
            // A lost HTTP response must replay the same ID and payload even if writers advance.
            state::save(&pending, &batch)?;
        }
        Ok(Some(batch))
    }

    fn path(&self, dir: &Path) -> io::Result<PathBuf> {
        Ok(dir.join(self.end.context.filename(self.batch_id.is_some())?))
    }
}

impl State {
    pub fn destination(&self, endpoint: &str) -> PathBuf {
        self.root.join("pending").join(digest(endpoint.as_bytes()))
    }

    pub fn pending(&self, endpoint: &str, through: NaiveDate) -> io::Result<Pending> {
        let base = self.destination(endpoint);
        let mut batch = Pending {
            series: Vec::new(),
            journals: Vec::new(),
        };
        if !base.try_exists()? {
            return Ok(batch);
        }
        let mut dates = Vec::new();
        for entry in fs::read_dir(&base)? {
            let entry = entry?;
            if let Ok(day) = entry.file_name().to_string_lossy().parse::<NaiveDate>()
                && day <= through
                && entry.file_type()?.is_dir()
            {
                dates.push(day);
            }
        }
        dates.sort_unstable();
        for day in dates {
            let dir = self.day_dir(endpoint, day);
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.extension().is_none_or(|s| s != "mmap") {
                    continue;
                }
                let series = match self.snapshot(day, &path) {
                    Ok(series) => series,
                    Err(_) => {
                        tracing::debug!("skipping damaged telemetry series");
                        continue;
                    }
                };
                if batch.series.len() < 128 {
                    match Batch::prepare(&path, series) {
                        Ok(Some(row)) => batch.series.push(row),
                        Ok(None) => (),
                        Err(_) => tracing::debug!("could not prepare telemetry counts"),
                    }
                }
            }
            // Freeze one day per upload. A failed upload reopens the exact
            // same segment, even if another process has since added records.
            if batch.journals.is_empty() {
                let active = dir.join("active.jsonl");
                let frozen = dir.join("sealed.jsonl");
                if !frozen.try_exists()? && active.try_exists()? {
                    let journal = state::open_private(&active)?;
                    journal.lock()?;
                    fs::rename(active, &frozen)?;
                }
                if frozen.try_exists()? {
                    batch.journals.push(frozen);
                }
            }
            if fs::read_dir(&dir)?.next().is_none() {
                fs::remove_dir(dir)?;
            }
        }
        Ok(batch)
    }

    pub fn confirm(
        &self,
        endpoint: &str,
        pending: &Pending,
        today: NaiveDate,
    ) -> io::Result<Vec<Batch>> {
        let mut remaining = Vec::new();
        for batch in &pending.series {
            let series = &batch.end;
            let path = batch.path(&self.day_dir(endpoint, series.day))?;
            if !path.try_exists()? {
                continue;
            }
            let current = self.snapshot(series.day, &path)?;
            if current.series_id != series.series_id {
                continue;
            }
            // Save the submitted high-water marks, never values read after POST.
            state::save(&path.with_extension("ack"), series)?;
            if batch.batch_id.is_some() {
                fs::remove_file(path.with_extension("pending"))?;
            }
            if series.day < today {
                if current.counts == series.counts {
                    remove_series(&path)?;
                } else if let Some(next) = Batch::prepare(&path, current)? {
                    // A historical retry may predate the last writes of that UTC day.
                    remaining.push(next);
                }
            }
        }
        let mut dirs = std::collections::BTreeSet::new();
        for series in &pending.series {
            dirs.insert(self.day_dir(endpoint, series.end.day));
        }
        for path in &pending.journals {
            if let Some(dir) = path.parent() {
                dirs.insert(dir.to_path_buf());
            }
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        for dir in dirs {
            if dir.try_exists()? && fs::read_dir(&dir)?.next().is_none() {
                fs::remove_dir(dir)?;
            }
        }
        Ok(remaining)
    }
}

fn remove_series(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    for ext in ["ack", "json"] {
        let sibling = path.with_extension(ext);
        if sibling.try_exists()? {
            fs::remove_file(sibling)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{
        Kind, Sdk,
        event::Event,
        usage::counts::{Backend, Context},
    };
    #[test]
    fn same_process_crosses_midnight_and_replays_after_idle_days() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::acquire(&tmp.path().join("state")).unwrap();
        let ctx = Context::new(Sdk::Python, Backend::Local).unwrap();
        let today = chrono::Utc::now().date_naive();
        let old = today - chrono::Duration::days(4);
        let mut event = Event::new(Kind::Create, true, None, Some(uuid::Uuid::new_v4()));
        event.timestamp = old.and_hms_opt(23, 59, 59).unwrap().and_utc();
        state.increment("url", old, &ctx, &["box.create"]).unwrap();
        state.append("url", &ctx, event.clone()).unwrap();
        state
            .increment("url", today, &ctx, &["box.create"])
            .unwrap();
        let first = state.pending("url", old).unwrap();
        assert_eq!(first.series.len(), 1);
        assert_eq!(first.series[0].end.day, old);
        let retry = state.pending("url", old).unwrap();
        assert_eq!(first.journals, retry.journals);
        state.confirm("url", &retry, today).unwrap();
        assert!(!state.day_dir("url", old).exists());
        let now = state.pending("url", today).unwrap();
        assert_eq!(now.series.len(), 1);
        state
            .increment("url", today, &ctx, &["box.create"])
            .unwrap();
        state.confirm("url", &now, today).unwrap();
        let latest = state.pending("url", today).unwrap();
        assert_eq!(latest.series[0].counts["box.create"], 1);
        state.confirm("url", &latest, today).unwrap();
        assert!(state.pending("url", today).unwrap().series.is_empty());
    }
}

#[cfg(test)]
#[path = "../tests/delta.rs"]
mod delta_tests;
