use std::time::Duration;

use anyhow::Context;
use boxlite::{BoxStatus, BoxliteRuntime};
use clap::Args;
use tokio::time::{sleep, timeout};

const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Args, Debug)]
pub struct RestartArgs {
    /// Name or ID of the box(es) to restart
    #[arg(required = true, num_args = 1..)]
    pub targets: Vec<String>,
}

pub async fn execute(args: RestartArgs, global: &crate::cli::GlobalFlags) -> anyhow::Result<()> {
    let runtime = global.create_runtime()?;
    let remote = global.targets_rest()?;

    let mut errors = Vec::new();
    let mut success_count = 0;

    for target in args.targets {
        if let Err(e) = restart_one(&runtime, &target, remote).await {
            eprintln!("Error restarting box '{}': {}", target, e);
            errors.push(format!("{}: {}", target, e));
        } else {
            println!("{}", target);
            success_count += 1;
        }
    }

    if !errors.is_empty() {
        let error_summary = if success_count > 0 {
            format!(
                "Failed to restart {} of {} box(es)",
                errors.len(),
                errors.len() + success_count
            )
        } else {
            format!("Failed to restart all {} box(es)", errors.len())
        };

        anyhow::bail!("{}\nErrors:\n  {}", error_summary, errors.join("\n  "));
    }
    Ok(())
}

async fn restart_one(runtime: &BoxliteRuntime, target: &str, remote: bool) -> anyhow::Result<()> {
    let litebox = runtime.get(target).await?.context("not found")?;
    let id = litebox.id().as_str();
    litebox.stop().await?;

    // REST can acknowledge stop while the runner is still shutting down.
    if remote {
        timeout(STOP_TIMEOUT, wait_for_stop(runtime, id))
            .await
            .with_context(|| {
                format!(
                    "timed out after {}s waiting for stop",
                    STOP_TIMEOUT.as_secs()
                )
            })??;
    }

    // Stop invalidates the handle. Keep the original ID even if the name is reused.
    let stopped = runtime.get(id).await?.context("disappeared after stop")?;
    anyhow::ensure!(stopped.id() == litebox.id(), "box changed after stop");
    stopped.start().await?;
    Ok(())
}

async fn wait_for_stop(runtime: &BoxliteRuntime, id: &str) -> anyhow::Result<()> {
    loop {
        let info = runtime
            .get_info(id)
            .await?
            .context("disappeared after stop")?;
        match info.status {
            BoxStatus::Stopped => return Ok(()),
            BoxStatus::Failed | BoxStatus::Unknown => {
                anyhow::bail!("box became {} while waiting for stop", info.status);
            }
            _ => sleep(STOP_POLL_INTERVAL).await,
        }
    }
}
