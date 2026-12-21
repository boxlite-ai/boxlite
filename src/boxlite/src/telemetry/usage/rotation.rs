//! The sender swaps active journals under the journal lock, so later
//! appends survive a slow POST. Counters remain writable during snapshots.
use super::{
    counts::{Snapshot, digest},
    state::{self, State},
};
use chrono::NaiveDate;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) struct Pending {
    pub series: Vec<Snapshot>,
    pub journals: Vec<PathBuf>,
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
                let ack = state::read::<Snapshot>(&path.with_extension("ack"))?;
                if ack.is_some_and(|s| s.series_id == series.series_id && s.counts == series.counts)
                {
                    if day < chrono::Utc::now().date_naive() {
                        remove_series(&path)?;
                    }
                    continue;
                }
                if !series.counts.is_empty() && batch.series.len() < 128 {
                    batch.series.push(series);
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

    pub fn confirm(&self, endpoint: &str, pending: &Pending, today: NaiveDate) -> io::Result<()> {
        for series in &pending.series {
            let dir = self.day_dir(endpoint, series.day);
            let path = dir
                .join(digest(&serde_json::to_vec(&series.context)?))
                .with_extension("mmap");
            if !path.try_exists()? {
                continue;
            }
            let current = self.snapshot(series.day, &path)?;
            if current.series_id != series.series_id {
                continue;
            }
            if series.day < today && current.counts == series.counts {
                remove_series(&path)?;
            } else {
                let ack = path.with_extension("ack");
                let mut merged = series.clone();
                if let Some(old) = state::read::<Snapshot>(&ack)?
                    && old.series_id == series.series_id
                {
                    for (key, n) in old.counts {
                        let slot = merged.counts.entry(key).or_default();
                        *slot = (*slot).max(n);
                    }
                }
                state::save(&ack, &merged)?;
            }
        }
        let mut dirs = std::collections::BTreeSet::new();
        for series in &pending.series {
            dirs.insert(self.day_dir(endpoint, series.day));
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
        Ok(())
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
        assert_eq!(first.series[0].day, old);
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
        assert_eq!(latest.series[0].counts["box.create"], 2);
        state.confirm("url", &latest, today).unwrap();
        assert!(state.pending("url", today).unwrap().series.is_empty());
    }
}
