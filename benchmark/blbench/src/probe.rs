//! b2000 workload probe, ported (mechanism absorbed from workload.rs /
//! workload.sh): FIFO-triggered rounds inside each box, 1/0/E result files,
//! and a public-endpoint egress probe as the egress evidence.
//!
//! Contract (identical to b2000):
//! - The box's main command installs and runs the supervisor script, which
//!   creates `/tmp/workload.trig` (FIFO) and runs one round per trigger line.
//!   Rounds only exist when triggered; a round whose result file already
//!   exists is skipped, so a test_id runs at most once per box.
//! - A trigger is a short exec writing the round id into the FIFO; the
//!   bounded FIFO wait (100 × 0.2 s) absorbs the supervisor bootstrap race,
//!   and a missing FIFO fails loudly (exit 9) instead of silently losing the
//!   round.
//! - A round probes the target URL every random 5-15 s for WORKLOAD_DURATION
//!   seconds of wall clock, appending "1" (success) / "0" (failure) attempts
//!   and one final "E" (deadline reached). No E = killed mid-way; E without
//!   attempt lines = supervisor alive but probe URL never reached.
//!
//! The codex/agent probe mode is not ported; blbench suites use the public
//! endpoint probe. The probe URL is parameterized (WORKLOAD_PROBE_URL env, injected at
//! create) instead of hardcoded.

use crate::ctx::SharedCtx;
use crate::events::{Event, now_epoch_ms};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value as Json, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

/// In-box supervisor script. Installed as the box's main command via a
/// heredoc; reads WORKLOAD_DURATION (seconds per round) and
/// WORKLOAD_PROBE_URL (egress probe URL) from the box env.
pub const WORKLOAD_SH: &str = r#"#!/bin/sh
# blbench workload probe (b2000 workload.sh lineage): public-endpoint egress
# probe. Supervisor: create the trigger FIFO /tmp/workload.trig and run one
# round per trigger line (round ids arrive via short execs from the load
# machine). Round: before every attempt sleep a fresh random 5-15 seconds,
# then hit the probe URL; "1" per reachable response (any HTTP status),
# "0" per transport failure / timeout, one final "E" when the round ran to
# its WORKLOAD_DURATION deadline. A missing E means the round was killed
# mid-way; E without 1/0 lines means the supervisor survived but never
# reached the probe URL.
URL="${WORKLOAD_PROBE_URL:-http://connectivitycheck.gstatic.com/generate_204}"
DURATION="${WORKLOAD_DURATION:-60}"
TRIG=/tmp/workload.trig

probe_once() {
    if command -v curl >/dev/null 2>&1; then
        curl -s -o /dev/null -m 10 "$URL" 2>/dev/null && echo 1 || echo 0
    elif command -v wget >/dev/null 2>&1; then
        wget -T 5 -q -O /dev/null "$URL" 2>/dev/null && echo 1 || echo 0
    else
        echo 0
    fi
}

round() {
    test_id=$1
    res="/tmp/res_${test_id}.txt"
    [ -e "$res" ] && return 0
    : > "$res" || return 1
    exec 3>>"$res"
    end=$(( $(date +%s) + DURATION ))
    while [ "$(date +%s)" -lt "$end" ]; do
        sleep $((5 + $(od -An -N1 -tu1 /dev/urandom) % 11))
        [ "$(date +%s)" -ge "$end" ] && break
        probe_once >&3
    done
    echo E >&3
    exec 3>&-
}

# Fail fast when the randomness source is missing: boxes would otherwise wake
# in lockstep and hammer the probe URL as one synchronized herd.
jitter=$(od -An -N1 -tu1 /dev/urandom 2>/dev/null)
case "$jitter" in *[0-9]*) ;; *) printf '%s\n' 'od/urandom unavailable' >&2; exit 3 ;; esac

if [ "$#" -gt 0 ]; then
    round "$1"
    exit 0
fi

rm -f "$TRIG"
mkfifo "$TRIG" || exit 3
# Hold both ends open in the supervisor so a trigger never finds no reader
# and a writer hangup can never end the loop.
exec 3<>"$TRIG" || exit 3
while read -r test_id <&3; do
    ( round "$test_id" )
done
"#;

/// The create spec `cmd` for workload boxes: install the supervisor via a
/// heredoc, then exec it as the box's main process.
pub fn workload_cmd() -> Result<Json> {
    const DELIMITER: &str = "WLEOF_B2000";
    if WORKLOAD_SH.lines().any(|l| l.trim_end() == DELIMITER) {
        bail!("workload script contains the heredoc delimiter");
    }
    Ok(json!([
        "sh",
        "-c",
        format!(
            "cat > /tmp/workload.sh <<'{DELIMITER}'\n{WORKLOAD_SH}{DELIMITER}\nexec sh /tmp/workload.sh\n"
        )
    ]))
}

/// One round file judged by its 1/0 attempt lines; the final "E" only closes
/// the round. A file with no attempt line never reads as success.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct RoundStats {
    pub attempts: usize,
    pub successes: usize,
    pub complete: bool,
}

pub fn parse_round(text: &str) -> RoundStats {
    let mut attempts = 0;
    let mut successes = 0;
    for line in text.lines() {
        match line {
            "1" => {
                attempts += 1;
                successes += 1;
            }
            "0" => attempts += 1,
            _ => {}
        }
    }
    RoundStats {
        attempts,
        successes,
        complete: text.lines().next_back() == Some("E"),
    }
}

/// One fleet member the probe talks to.
#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub box_id: String,
}

/// Suite-side event recorder shared by the probe suites (same Event shape as
/// the ledger contract; probe failures carry their reason in `error` and the
/// error_kind vocabulary stays with the transport/HTTP classification).
#[allow(clippy::too_many_arguments)]
pub fn record(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    op: &str,
    box_name: Option<&str>,
    ok: bool,
    error: Option<String>,
    http_status: Option<u16>,
    latency_ms: Option<u64>,
    detail: Option<Json>,
) {
    let e = Event {
        ts: crate::events::now_rfc3339(),
        ts_ms: now_epoch_ms(),
        run: ctx.run_id.clone(),
        suite: suite.to_string(),
        phase,
        op: op.to_string(),
        box_name: box_name.map(String::from),
        ok,
        error_kind: None,
        error,
        http_status,
        latency_ms,
        trace_id: None,
        detail,
    };
    if let Err(err) = ctx.rundir.event(&e) {
        eprintln!("[{suite}] failed to write events.jsonl: {err:#}");
    }
}

#[derive(Debug, Default)]
pub struct TriggerStats {
    pub n_boxes: usize,
    pub n_failed: usize,
    pub n_skipped_unconfirmed: usize,
}

/// Trigger one round per box: a short exec writes every round id into the
/// box's FIFO (the bounded wait inside the script absorbs the bootstrap
/// race). Failures are loud: each one lands in the ledger.
pub async fn trigger(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    boxes: &[Member],
    ids: &[u64],
    concurrency: usize,
) -> Result<TriggerStats> {
    if ids.is_empty() {
        bail!("trigger needs at least one round id");
    }
    let script = ids
        .iter()
        .map(|id| {
            format!(
                "n=0; while [ ! -p /tmp/workload.trig ] && [ $n -lt 100 ]; do sleep 0.2; n=$((n+1)); done; [ -p /tmp/workload.trig ] || {{ echo 'no supervisor fifo after 20s' >&2; exit 9; }}; echo {id} > /tmp/workload.trig"
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let sem = Arc::new(Semaphore::new(concurrency));
    let failed = Arc::new(AtomicUsize::new(0));
    let mut jobs = tokio::task::JoinSet::new();
    for m in boxes.iter().filter(|m| !m.box_id.is_empty()) {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ctx = ctx.clone();
        let suite = suite.to_string();
        let script = script.clone();
        let ids = ids.to_vec();
        let failed = failed.clone();
        let name = m.name.clone();
        let id = m.box_id.clone();
        jobs.spawn(async move {
            let _permit = permit;
            let args = ["-c", script.as_str()];
            let outcome = ctx.api.exec(&id, "sh", &args).await;
            let (ok, error, http_status) = match &outcome {
                Ok(o) => {
                    let exit = o.body.get("exit_code").and_then(Json::as_i64);
                    match exit {
                        Some(0) => (true, None, Some(o.status)),
                        Some(code) => (
                            false,
                            Some(format!(
                                "FIFO write exited {code}: {}",
                                o.body
                                    .get("stderr")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                            )),
                            Some(o.status),
                        ),
                        None => (
                            false,
                            Some("exec response has no exit_code".to_string()),
                            Some(o.status),
                        ),
                    }
                }
                Err(t) => (false, Some(format!("{t}")), None),
            };
            if !ok {
                failed.fetch_add(1, Ordering::SeqCst);
            }
            record(
                &ctx,
                &suite,
                phase,
                "workload_trigger",
                Some(&name),
                ok,
                error,
                http_status,
                None,
                Some(json!({"box_id": id, "test_ids": ids})),
            );
        });
    }
    while jobs.join_next().await.is_some() {}
    Ok(TriggerStats {
        n_boxes: boxes.iter().filter(|m| !m.box_id.is_empty()).count(),
        n_failed: failed.load(Ordering::SeqCst),
        n_skipped_unconfirmed: boxes.iter().filter(|m| m.box_id.is_empty()).count(),
    })
}

/// Collect one round file per box per id (exec `cat`), saving the content to
/// `<dir>/<box_name>.<id>.txt`. A cat failure inside the box marks the round
/// missing (it never ran or was killed before opening the file).
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct CollectStats {
    pub collected: usize,
    pub missing: usize,
    pub incomplete: usize,
    pub failed: usize,
}

pub async fn collect(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    boxes: &[Member],
    ids: &[u64],
    out_dir: &Path,
    concurrency: usize,
) -> Result<CollectStats> {
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create workload dir: {}", out_dir.display()))?;
    let sem = Arc::new(Semaphore::new(concurrency));
    let (collected, missing, incomplete, failed) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let mut jobs = tokio::task::JoinSet::new();
    for m in boxes.iter().filter(|m| !m.box_id.is_empty()) {
        for id in ids {
            let Ok(permit) = sem.clone().acquire_owned().await else {
                break;
            };
            let ctx = ctx.clone();
            let suite = suite.to_string();
            let name = m.name.clone();
            let box_id = m.box_id.clone();
            let id = *id;
            let out_dir = out_dir.to_path_buf();
            let (collected, missing, incomplete, failed) = (
                collected.clone(),
                missing.clone(),
                incomplete.clone(),
                failed.clone(),
            );
            jobs.spawn(async move {
                let _permit = permit;
                let path = format!("/tmp/res_{id}.txt");
                let args = [path.as_str()];
                let outcome = ctx.api.exec(&box_id, "cat", &args).await;
                let mut row = json!({"missing": false, "complete": false});
                let (ok, error) = match &outcome {
                    Ok(o) if o.ok => {
                        let exit = o.body.get("exit_code").and_then(Json::as_i64);
                        if exit != Some(0) {
                            row["missing"] = json!(true);
                            missing.fetch_add(1, Ordering::SeqCst);
                            (true, None)
                        } else {
                            let text = o
                                .body
                                .get("stdout")
                                .and_then(Json::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let file = out_dir.join(format!("{}.{}.txt", name, id));
                            match std::fs::write(&file, &text)
                                .map_err(|e| format!("failed to save {}: {e}", file.display()))
                            {
                                Ok(()) => {
                                    let complete = text.lines().next_back() == Some("E");
                                    row["complete"] = json!(complete);
                                    row["bytes"] = json!(text.len());
                                    if !complete {
                                        incomplete.fetch_add(1, Ordering::SeqCst);
                                    }
                                    collected.fetch_add(1, Ordering::SeqCst);
                                    (true, None)
                                }
                                Err(e) => {
                                    failed.fetch_add(1, Ordering::SeqCst);
                                    (false, Some(e))
                                }
                            }
                        }
                    }
                    Ok(o) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        (
                            false,
                            Some(format!(
                                "HTTP {}: {}",
                                o.status,
                                o.body
                                    .get("message")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                            )),
                        )
                    }
                    Err(t) => {
                        failed.fetch_add(1, Ordering::SeqCst);
                        (false, Some(format!("{t}")))
                    }
                };
                record(
                    &ctx,
                    &suite,
                    phase,
                    "workload_collect",
                    Some(&name),
                    ok && row.get("missing").and_then(Json::as_bool) != Some(true),
                    error,
                    None,
                    None,
                    Some(row),
                );
            });
        }
    }
    while jobs.join_next().await.is_some() {}
    Ok(CollectStats {
        collected: collected.load(Ordering::SeqCst),
        missing: missing.load(Ordering::SeqCst),
        incomplete: incomplete.load(Ordering::SeqCst),
        failed: failed.load(Ordering::SeqCst),
    })
}

/// Read back one collected round file and judge it. None = file absent.
pub fn read_round(dir: &Path, box_name: &str, id: u64) -> Result<Option<RoundStats>> {
    let path = dir.join(format!("{box_name}.{id}.txt"));
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(parse_round(
        &std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?,
    )))
}

/// Read one round file DIRECTLY from the box (exec cat) without ledger
/// recording; callers decide whether a miss is worth a `round_read` event.
pub async fn read_round_remote_raw(
    ctx: &SharedCtx,
    box_id: &str,
    round_id: u64,
) -> Option<RoundStats> {
    let path = format!("/tmp/res_{round_id}.txt");
    let outcome = ctx.api.exec(box_id, "cat", &[&path]).await;
    match outcome {
        Ok(o) if o.ok && o.body.get("exit_code").and_then(Json::as_i64) == Some(0) => {
            let text = o
                .body
                .get("stdout")
                .and_then(Json::as_str)
                .unwrap_or_default();
            Some(parse_round(text))
        }
        _ => None,
    }
}

/// Read one round file DIRECTLY from the box (exec cat) — used for progress
/// sampling where the file has not been collected to the load machine. A miss
/// is recorded as a `round_read` failure (it never ran or was killed before
/// opening the file).
pub async fn read_round_remote(
    ctx: &SharedCtx,
    suite: &str,
    phase: Option<usize>,
    box_name: &str,
    box_id: &str,
    round_id: u64,
) -> Option<RoundStats> {
    match read_round_remote_raw(ctx, box_id, round_id).await {
        Some(stats) => Some(stats),
        None => {
            record(
                ctx,
                suite,
                phase,
                "round_read",
                Some(box_name),
                false,
                Some(format!(
                    "round file missing on box: /tmp/res_{round_id}.txt"
                )),
                None,
                None,
                Some(json!({"box_id": box_id, "round_id": round_id})),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_round_counts_attempts_and_completion() {
        assert_eq!(
            parse_round("1\nE"),
            RoundStats {
                attempts: 1,
                successes: 1,
                complete: true
            }
        );
        assert_eq!(
            parse_round("1\n0\nE"),
            RoundStats {
                attempts: 2,
                successes: 1,
                complete: true
            }
        );
        assert_eq!(
            parse_round("1"),
            RoundStats {
                attempts: 1,
                successes: 1,
                complete: false
            }
        );
        // Attempts with no success still count as attempts (never a success).
        assert_eq!(parse_round("0\n0\nE").successes, 0);
        // An empty file (supervisor alive, target never reached) never passes.
        assert_eq!(parse_round("E").attempts, 0);
    }

    #[test]
    fn workload_cmd_installs_script() {
        let cmd = workload_cmd().unwrap();
        let installed = cmd[2].as_str().unwrap();
        assert!(installed.contains("cat > /tmp/workload.sh <<'WLEOF_B2000'"));
        assert!(installed.contains("exec sh /tmp/workload.sh"));
        assert!(installed.contains("mkfifo \"$TRIG\""));
    }

    #[test]
    fn workload_script_urls_parameterized() {
        assert!(WORKLOAD_SH.contains("WORKLOAD_PROBE_URL"));
        assert!(WORKLOAD_SH.contains("connectivitycheck.gstatic.com"));
    }
}
