//! Run directory and JSONL ledgers.
//!
//! Contract carried over from b2000 (verified across 30+ run directories);
//! ledgers append and flush line by line:
//! - `events.jsonl`: one row per operation (op / box / ok / error_kind / latency / trace_id)
//! - `phases.jsonl`: one row per load phase (param snapshot, issued count, window bounds)
//! - `ownership.jsonl`: ownership ledger (acquire / release); destruction only ever
//!   touches boxes recorded here
//! - `suites.jsonl`: one row per suite execution (v1 addition; the prerequisite
//!   check for single-suite mode reads it)
//! - `run_config.json`: normalized config (keeps the Python read side free of a
//!   YAML dependency)
//! - `config.yaml`: raw config archived for provenance

use anyhow::{Context as _, Result};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value as Json;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "run".to_string()
    } else {
        cleaned
    }
}

fn open_append(path: &Path) -> Result<BufWriter<File>> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open ledger: {}", path.display()))?;
    Ok(BufWriter::new(f))
}

pub struct RunDir {
    pub root: PathBuf,
    events: Mutex<BufWriter<File>>,
    phases: Mutex<BufWriter<File>>,
    ownership: Mutex<BufWriter<File>>,
    suites: Mutex<BufWriter<File>>,
}

/// One row per operation. Field contract: design 3.7 / 3.11.
#[derive(Serialize)]
pub struct Event {
    pub ts: String,
    pub ts_ms: i64,
    pub run: String,
    pub suite: String,
    /// Load-phase index. Suite-level events (reconcile / cleanup) belong to no
    /// phase and omit the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<usize>,
    pub op: String,
    #[serde(rename = "box", skip_serializing_if = "Option::is_none")]
    pub box_name: Option<String>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Json>,
}

#[derive(Serialize)]
pub struct PhaseRow {
    pub run: String,
    pub suite: String,
    pub phase: usize,
    pub params: Json,
    pub started_at: String,
    pub ended_at: String,
    pub issued: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize)]
pub struct SuiteRow {
    pub suite: String,
    pub started_at: String,
    pub ended_at: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct OwnershipRow {
    pub ts: String,
    pub suite: String,
    /// `acquire` (created by this run) | `release` (deleted by this run)
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub box_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl RunDir {
    /// Creates `runs/<UTC timestamp>-<run name>/`.
    pub fn create(base: &Path, run_name: &str) -> Result<RunDir> {
        let stamp = Utc::now().format("%Y%m%d-%H%M%S");
        let root = base.join(format!("{stamp}-{}", sanitize(run_name)));
        std::fs::create_dir_all(&root)
            .with_context(|| format!("failed to create run dir: {}", root.display()))?;
        Self::open(&root)
    }

    /// Opens an existing run dir (`blbench suite --run-dir` resume); ledgers
    /// continue in append mode.
    pub fn open(root: &Path) -> Result<RunDir> {
        Ok(RunDir {
            events: Mutex::new(open_append(&root.join("events.jsonl"))?),
            phases: Mutex::new(open_append(&root.join("phases.jsonl"))?),
            ownership: Mutex::new(open_append(&root.join("ownership.jsonl"))?),
            suites: Mutex::new(open_append(&root.join("suites.jsonl"))?),
            root: root.to_path_buf(),
        })
    }

    pub fn write_config(&self, cfg: &crate::config::Config, src: &Path) -> Result<()> {
        let json =
            serde_json::to_string_pretty(cfg).context("failed to serialize run_config.json")?;
        std::fs::write(self.root.join("run_config.json"), json)
            .context("failed to write run_config.json")?;
        std::fs::copy(src, self.root.join("config.yaml"))
            .with_context(|| format!("failed to archive config: {}", src.display()))?;
        Ok(())
    }

    fn write_line<T: Serialize>(w: &Mutex<BufWriter<File>>, row: &T, what: &str) -> Result<()> {
        let mut w = w.lock().expect("ledger mutex poisoned");
        serde_json::to_writer(&mut *w, row)
            .with_context(|| format!("failed to serialize {what}"))?;
        w.write_all(b"\n")
            .with_context(|| format!("failed to write {what}"))?;
        w.flush()
            .with_context(|| format!("failed to flush {what}"))?;
        Ok(())
    }

    pub fn event(&self, e: &Event) -> Result<()> {
        Self::write_line(&self.events, e, "events.jsonl")
    }
    pub fn phase_row(&self, row: &PhaseRow) -> Result<()> {
        Self::write_line(&self.phases, row, "phases.jsonl")
    }
    pub fn ownership_row(&self, row: &OwnershipRow) -> Result<()> {
        Self::write_line(&self.ownership, row, "ownership.jsonl")
    }
    pub fn suite_row(&self, row: &SuiteRow) -> Result<()> {
        Self::write_line(&self.suites, row, "suites.jsonl")
    }

    /// Suite names with an ok=true row in suites.jsonl (prerequisite check).
    pub fn completed_suites(&self) -> Result<Vec<String>> {
        let path = self.root.join("suites.jsonl");
        let mut done = Vec::new();
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return Ok(done),
        };
        for line in content.lines() {
            let Ok(v) = serde_json::from_str::<Json>(line) else {
                continue;
            };
            if v.get("ok").and_then(Json::as_bool) == Some(true)
                && let Some(name) = v.get("suite").and_then(Json::as_str)
            {
                done.push(name.to_string());
            }
        }
        Ok(done)
    }

    /// Persist the resident-fleet manifest (suite1 writes it; suite2/3 reuse
    /// the fleet from it within the same run dir).
    pub fn write_fleet(&self, fleet: &Json) -> Result<()> {
        let json = serde_json::to_string_pretty(fleet).context("failed to serialize fleet.json")?;
        std::fs::write(self.root.join("fleet.json"), json).context("failed to write fleet.json")?;
        Ok(())
    }

    /// Load fleet.json; None when this run dir has no resident fleet yet.
    pub fn read_fleet(&self) -> Result<Option<Json>> {
        let path = self.root.join("fleet.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).context("failed to read fleet.json")?;
        serde_json::from_str(&raw)
            .context("failed to parse fleet.json")
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_safe_chars() {
        assert_eq!(sanitize("daily-20261230"), "daily-20261230");
        assert_eq!(sanitize("a b/c"), "a-b-c");
        assert_eq!(sanitize(""), "run");
    }
}
