//! REST checkpoint commands use CheckpointHandle.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use boxlite::{
    BoxliteRuntime, CheckpointHandle, CheckpointInfo, CheckpointKind, CheckpointOptions,
    CheckpointState,
};
use clap::{Args, Subcommand};
use tabled::Tabled;

use crate::cli::GlobalFlags;
use crate::formatter::{self, OutputFormat};

const MAX_WAIT_TIMEOUT_SECS: u64 = 86_400;
const POLL_INITIAL_INTERVAL: Duration = Duration::from_millis(250);
const POLL_MAX_INTERVAL: Duration = Duration::from_secs(2);
const FINAL_POLL_RESERVE: Duration = Duration::from_millis(150);
const MAX_ERROR_COLUMN_CHARS: usize = 60;

#[derive(Args, Debug)]
pub struct CheckpointArgs {
    #[command(subcommand)]
    pub command: CheckpointCommand,
}

#[derive(Subcommand, Debug)]
pub enum CheckpointCommand {
    /// Capture a box's disk (or disk and memory) and execution configuration.
    Create(CaptureArgs),
    /// List checkpoints in all states (including creating and failed) independently of source boxes.
    #[command(visible_alias = "ls")]
    List(ListArgs),
    /// Show checkpoint metadata.
    #[command(visible_alias = "inspect")]
    Get(GetArgs),
    /// Delete checkpoints without deleting boxes created from them.
    #[command(visible_alias = "rm")]
    Delete(DeleteArgs),
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum CheckpointKindArg {
    Disk,
    Full,
}

impl From<CheckpointKindArg> for CheckpointKind {
    fn from(kind: CheckpointKindArg) -> Self {
        match kind {
            CheckpointKindArg::Disk => Self::Disk,
            CheckpointKindArg::Full => Self::Full,
        }
    }
}

#[derive(Args, Debug)]
pub struct CaptureArgs {
    pub source: String,
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long, value_enum)]
    pub kind: Option<CheckpointKindArg>,
    /// Wait until the checkpoint reaches a terminal state (ready or failed).
    #[arg(long)]
    pub wait: bool,
    /// Maximum seconds to wait for completion when --wait is set (1..=86400).
    #[arg(
        long,
        default_value_t = 300,
        requires = "wait",
        value_parser = clap::value_parser!(u64).range(1..=MAX_WAIT_TIMEOUT_SECS)
    )]
    pub timeout: u64,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    #[arg(short, long, conflicts_with = "format")]
    pub quiet: bool,
    #[arg(long, default_value = "table")]
    pub format: String,
}

#[derive(Args, Debug)]
pub struct GetArgs {
    pub checkpoint: String,
    #[arg(long, default_value = "json")]
    pub format: String,
}

#[derive(Args, Debug)]
pub struct DeleteArgs {
    #[arg(required = true)]
    pub checkpoints: Vec<String>,
    /// Ignore missing checkpoints; never bypass an in-use archive.
    #[arg(short, long)]
    pub force: bool,
}

pub(crate) fn runtime(global: &GlobalFlags) -> Result<BoxliteRuntime> {
    if !global.targets_rest()? {
        bail!(
            "checkpoints are only implemented for REST runtimes; select a REST context or use --url"
        );
    }
    global.create_runtime()
}

pub async fn execute(args: CheckpointArgs, global: &GlobalFlags) -> Result<()> {
    let rt = runtime(global)?;
    let checkpoints = rt.checkpoints();
    match args.command {
        CheckpointCommand::Create(args) => {
            let options = CheckpointOptions {
                kind: args.kind.map(Into::into),
            };
            let info = checkpoints
                .create_with_options(&args.source, args.name, options)
                .await?;
            if args.wait {
                let final_info = wait_for_checkpoint(
                    &checkpoints,
                    info,
                    Duration::from_secs(args.timeout),
                    wait_for_ctrl_c(),
                )
                .await?;
                println!("{}", final_info.id);
            } else {
                handle_non_wait_create_result(&info, &mut std::io::stderr().lock())?;
                println!("{}", info.id);
            }
        }
        CheckpointCommand::List(args) => {
            let format = OutputFormat::from_str(&args.format)?;
            let infos = checkpoints.list().await?;
            if args.quiet {
                for info in infos {
                    println!("{}", info.id);
                }
            } else {
                let output: Vec<_> = infos.iter().map(CheckpointJson::from).collect();
                formatter::print_output(
                    &mut std::io::stdout().lock(),
                    &output,
                    format,
                    |writer, _| table(writer, &infos),
                )?;
            }
        }
        CheckpointCommand::Get(args) => {
            let format = OutputFormat::from_str(&args.format)?;
            let info = checkpoints.get(&args.checkpoint).await?;
            formatter::print_output(
                &mut std::io::stdout().lock(),
                &CheckpointJson::from(&info),
                format,
                |writer, _| table(writer, std::slice::from_ref(&info)),
            )?;
        }
        CheckpointCommand::Delete(args) => {
            for key in args.checkpoints {
                checkpoints.remove(&key, args.force).await?;
                println!("{key}");
            }
        }
    }
    Ok(())
}

fn state_name(state: CheckpointState) -> String {
    format!("{state:?}").to_lowercase()
}

fn error_reason_or_default(info: &CheckpointInfo) -> &str {
    info.error_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("unknown error")
}

fn handle_non_wait_create_result(info: &CheckpointInfo, stderr: &mut dyn Write) -> Result<()> {
    match info.state {
        CheckpointState::Ready => Ok(()),
        CheckpointState::Creating => {
            let _ = writeln!(
                stderr,
                "Checkpoint {} is creating; run `boxlite checkpoint inspect {}` to check status or pass `--wait`.",
                info.id, info.id
            );
            Ok(())
        }
        CheckpointState::Failed => {
            bail!(
                "checkpoint {} failed: {}",
                info.id,
                error_reason_or_default(info)
            );
        }
        other => {
            bail!(
                "checkpoint {} entered unexpected state {}; run `boxlite checkpoint inspect {}` to check status",
                info.id,
                state_name(other),
                info.id
            );
        }
    }
}

async fn wait_for_ctrl_c() {
    // Only treat an actual signal delivery as user cancellation; if listener
    // registration fails in a restricted environment, wait passively instead.
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn wait_for_checkpoint(
    checkpoints: &CheckpointHandle,
    initial: CheckpointInfo,
    timeout: Duration,
    interrupt: impl std::future::Future<Output = ()>,
) -> Result<CheckpointInfo> {
    let mut current = initial;
    let id = current.id.clone();
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        bail!(
            "timeout {}s is too large while waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
            timeout.as_secs(),
            id,
            id
        );
    };
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    let mut interval = POLL_INITIAL_INTERVAL;
    let mut final_poll_done = false;
    tokio::pin!(interrupt);

    loop {
        match current.state {
            CheckpointState::Ready => return Ok(current),
            CheckpointState::Failed => {
                bail!(
                    "checkpoint {} failed: {}",
                    current.id,
                    error_reason_or_default(&current)
                );
            }
            CheckpointState::Creating => {}
            other => {
                bail!(
                    "checkpoint {} entered unexpected state {} while waiting; run `boxlite checkpoint inspect {}` to check status",
                    current.id,
                    state_name(other),
                    current.id
                );
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!(
                "timed out after {}s waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
                timeout.as_secs(),
                id,
                id
            );
        }

        // If the normal backoff would sleep past the deadline, wake slightly
        // early once so a final status check still runs within the timeout.
        let sleep_for = if remaining > interval {
            interval
        } else if !final_poll_done {
            final_poll_done = true;
            remaining.saturating_sub(FINAL_POLL_RESERVE)
        } else {
            remaining
        };

        if !sleep_for.is_zero() {
            tokio::select! {
                biased;
                _ = &mut interrupt => {
                    bail!(
                        "interrupted while waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
                        id,
                        id
                    );
                }
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }

        if Instant::now() >= deadline {
            bail!(
                "timed out after {}s waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
                timeout.as_secs(),
                id,
                id
            );
        }

        current = tokio::select! {
            biased;
            _ = &mut interrupt => {
                bail!(
                    "interrupted while waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
                    id,
                    id
                );
            }
            result = checkpoints.get(&id) => {
                result.with_context(|| {
                    format!(
                        "failed to poll checkpoint {id}; run `boxlite checkpoint inspect {id}` to check status"
                    )
                })?
            }
            _ = tokio::time::sleep_until(tokio_deadline) => {
                bail!(
                    "timed out after {}s waiting for checkpoint {}; run `boxlite checkpoint inspect {}` to check status",
                    timeout.as_secs(),
                    id,
                    id
                );
            }
        };

        interval = (interval * 2).min(POLL_MAX_INTERVAL);
    }
}

#[derive(serde::Serialize)]
struct CheckpointJson<'a> {
    id: &'a str,
    name: &'a str,
    source_box_id: &'a str,
    created_at: &'a chrono::DateTime<chrono::Utc>,
    size_bytes: u64,
    state: &'a CheckpointState,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_reason: Option<&'a str>,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_size_bytes: Option<u64>,
}

impl<'a> From<&'a CheckpointInfo> for CheckpointJson<'a> {
    fn from(info: &'a CheckpointInfo) -> Self {
        Self {
            id: &info.id,
            name: &info.name,
            source_box_id: &info.source_box_id,
            created_at: &info.created_at,
            size_bytes: info.size_bytes,
            state: &info.state,
            error_reason: info.error_reason.as_deref(),
            kind: info.kind.as_str(),
            memory_size_bytes: info.memory_size_bytes,
        }
    }
}

#[derive(Tabled)]
struct Row {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "NAME")]
    name: String,
    #[tabled(rename = "SOURCE")]
    source: String,
    #[tabled(rename = "KIND")]
    kind: String,
    #[tabled(rename = "STATE")]
    state: String,
    #[tabled(rename = "SIZE")]
    size: String,
    #[tabled(rename = "CREATED")]
    created: String,
}

impl From<&CheckpointInfo> for Row {
    fn from(info: &CheckpointInfo) -> Self {
        Self {
            id: info.id.clone(),
            name: info.name.clone(),
            source: info.source_box_id.clone(),
            kind: info.kind.as_str().to_string(),
            state: state_name(info.state),
            size: format_checkpoint_size(info),
            created: formatter::format_time(&info.created_at),
        }
    }
}

#[derive(Tabled)]
struct RowWithError {
    #[tabled(inline)]
    row: Row,
    #[tabled(rename = "ERROR")]
    error: String,
}

fn format_checkpoint_size(info: &CheckpointInfo) -> String {
    if matches!(
        info.state,
        CheckpointState::Creating | CheckpointState::Failed
    ) && info.size_bytes == 0
    {
        "-".to_string()
    } else {
        crate::commands::volume::ls::format_size(Some(info.size_bytes))
    }
}

fn format_error_column(info: &CheckpointInfo) -> String {
    let Some(raw) = info.error_reason.as_deref() else {
        return if info.state == CheckpointState::Failed {
            "unknown error".to_string()
        } else {
            "-".to_string()
        };
    };
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return if info.state == CheckpointState::Failed {
            "unknown error".to_string()
        } else {
            "-".to_string()
        };
    }
    truncate_chars(&collapsed, MAX_ERROR_COLUMN_CHARS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}...")
}

fn has_error_column(infos: &[CheckpointInfo]) -> bool {
    infos.iter().any(|info| {
        info.state == CheckpointState::Failed
            || info
                .error_reason
                .as_deref()
                .is_some_and(|reason| !reason.trim().is_empty())
    })
}

fn table(writer: &mut dyn Write, infos: &[CheckpointInfo]) -> Result<()> {
    if has_error_column(infos) {
        let rows: Vec<_> = infos
            .iter()
            .map(|info| RowWithError {
                row: Row::from(info),
                error: format_error_column(info),
            })
            .collect();
        writeln!(writer, "{}", formatter::create_table(rows))?;
    } else {
        let rows: Vec<_> = infos.iter().map(Row::from).collect();
        writeln!(writer, "{}", formatter::create_table(rows))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(
        id: &str,
        state: CheckpointState,
        size_bytes: u64,
        error: Option<&str>,
    ) -> CheckpointInfo {
        CheckpointInfo {
            id: id.to_string(),
            name: "base".to_string(),
            source_box_id: "src-box".to_string(),
            created_at: chrono::DateTime::parse_from_rfc3339("2026-11-05T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            size_bytes,
            state,
            error_reason: error.map(str::to_string),
            kind: CheckpointKind::Disk,
            memory_size_bytes: None,
        }
    }

    #[test]
    fn format_checkpoint_size_renders_dash_for_zero_creating_or_failed() {
        assert_eq!(
            format_checkpoint_size(&sample("1", CheckpointState::Creating, 0, None)),
            "-"
        );
        assert_eq!(
            format_checkpoint_size(&sample("2", CheckpointState::Failed, 0, None)),
            "-"
        );
        assert_eq!(
            format_checkpoint_size(&sample("3", CheckpointState::Ready, 0, None)),
            "0B"
        );
        assert_eq!(
            format_checkpoint_size(&sample("4", CheckpointState::Failed, 4096, None)),
            "4.0KiB"
        );
        assert_eq!(
            format_checkpoint_size(&sample("5", CheckpointState::Deleting, 0, None)),
            "0B"
        );
    }

    #[test]
    fn format_error_column_collapses_whitespace_and_truncates_utf8_safely() {
        assert_eq!(
            format_error_column(&sample("1", CheckpointState::Ready, 1024, None)),
            "-"
        );
        assert_eq!(
            format_error_column(&sample("2", CheckpointState::Ready, 1024, Some("   \n"))),
            "-"
        );
        assert_eq!(
            format_error_column(&sample("3", CheckpointState::Failed, 0, None)),
            "unknown error"
        );
        assert_eq!(
            format_error_column(&sample(
                "4",
                CheckpointState::Failed,
                0,
                Some("  disk\nfull\tnow  ")
            )),
            "disk full now"
        );
        let cjk = "错".repeat(80);
        let truncated = format_error_column(&sample("5", CheckpointState::Failed, 0, Some(&cjk)));
        assert!(truncated.ends_with("..."), "got {truncated}");
        assert_eq!(truncated.chars().count(), MAX_ERROR_COLUMN_CHARS);
    }

    #[test]
    fn table_omits_error_column_when_healthy_and_shows_it_when_failed() {
        let healthy = vec![sample("cp-1", CheckpointState::Ready, 4096, None)];
        let mut out = Vec::new();
        table(&mut out, &healthy).unwrap();
        let healthy_table = String::from_utf8(out).unwrap();
        assert!(!healthy_table.contains("ERROR"), "{healthy_table}");
        assert!(healthy_table.contains("4.0KiB"), "{healthy_table}");

        let mixed = vec![
            sample("cp-1", CheckpointState::Ready, 4096, None),
            sample("cp-2", CheckpointState::Creating, 0, None),
            sample("cp-3", CheckpointState::Failed, 0, Some("upload\nfailed")),
        ];
        let mut out = Vec::new();
        table(&mut out, &mixed).unwrap();
        let mixed_table = String::from_utf8(out).unwrap();
        assert!(mixed_table.contains("ERROR"), "{mixed_table}");
        assert!(mixed_table.contains("upload failed"), "{mixed_table}");
        assert!(!mixed_table.contains("0B"), "{mixed_table}");
    }

    #[test]
    fn handle_non_wait_create_result_routes_states_correctly() {
        let mut stderr = Vec::new();
        handle_non_wait_create_result(
            &sample("cp-1", CheckpointState::Ready, 4096, None),
            &mut stderr,
        )
        .unwrap();
        assert!(stderr.is_empty());

        handle_non_wait_create_result(
            &sample("cp-2", CheckpointState::Creating, 0, None),
            &mut stderr,
        )
        .unwrap();
        let msg = String::from_utf8(stderr).unwrap();
        assert!(msg.contains("cp-2"), "{msg}");
        assert!(msg.contains("boxlite checkpoint inspect cp-2"), "{msg}");
        assert!(msg.contains("--wait"), "{msg}");

        let mut stderr = Vec::new();
        let err = handle_non_wait_create_result(
            &sample("cp-3", CheckpointState::Failed, 0, Some("boom")),
            &mut stderr,
        )
        .unwrap_err();
        assert!(err.to_string().contains("cp-3"), "{err}");
        assert!(err.to_string().contains("boom"), "{err}");
    }

    #[tokio::test]
    async fn wait_for_checkpoint_reports_interrupt_with_inspect_hint() {
        let rt =
            BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new("http://127.0.0.1:9")).unwrap();
        let err = wait_for_checkpoint(
            &rt.checkpoints(),
            sample("cp-int", CheckpointState::Creating, 0, None),
            Duration::from_secs(30),
            std::future::ready(()),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("interrupted"), "{msg}");
        assert!(msg.contains("cp-int"), "{msg}");
        assert!(msg.contains("boxlite checkpoint inspect cp-int"), "{msg}");
    }

    #[tokio::test]
    async fn wait_for_checkpoint_rejects_overflowing_timeout_without_panic() {
        let rt =
            BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new("http://127.0.0.1:9")).unwrap();
        let err = wait_for_checkpoint(
            &rt.checkpoints(),
            sample("cp-ovf", CheckpointState::Creating, 0, None),
            Duration::MAX,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("too large"), "{msg}");
        assert!(msg.contains("cp-ovf"), "{msg}");
        assert!(msg.contains("boxlite checkpoint inspect cp-ovf"), "{msg}");
    }
}
