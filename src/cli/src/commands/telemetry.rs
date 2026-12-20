use crate::cli::GlobalFlags;
use anyhow::Context;
use boxlite::telemetry;

pub const NOTICE: &str = concat!(
    "Local usage reporting is on by default. Run 'boxlite telemetry disable' to opt out for this home.\n\n",
    "To measure usage and reliability, BoxLite sends random installation, box and event IDs, ",
    "SDK, version, OS, architecture, time zone, operation times, triggers, results, execution ",
    "durations and exit codes to opensource.telemetry.boxlite.ai. The receiver can infer ",
    "country from the connection IP. Commands, arguments and output stay local.\n\n",
    "Unsent events expire after 24 hours. The proposed retention period for event details ",
    "on the receiver is 30 days.",
);

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Enable reporting for the selected BoxLite home
    Enable,
    /// Disable reporting for all local runtimes using this home
    Disable,
    /// Show the home preference and its source
    Status,
    /// Print an example payload offline, using only sample values
    Preview,
}

pub fn execute(action: Action, global: &GlobalFlags) -> anyhow::Result<()> {
    if matches!(action, Action::Preview) {
        println!("{}", telemetry::preview()?);
        return Ok(());
    }
    let home = global.resolve_runtime_options()?.home_dir;
    anyhow::ensure!(home.is_absolute(), "home_dir must be an absolute path");
    if !matches!(action, Action::Status) {
        telemetry::set_preference(&home, matches!(action, Action::Enable))
            .with_context(|| format!("saving telemetry preference in {}", home.display()))?;
    }
    println!("Home: {}", home.display());
    match telemetry::preference(&home) {
        Ok(None) => println!("Telemetry: enabled (default)"),
        Ok(Some(true)) => println!("Telemetry: enabled (user setting)"),
        Ok(Some(false)) => println!("Telemetry: disabled (user setting)"),
        Err(error) => anyhow::bail!("Telemetry paused (unreadable preference): {error}"),
    }
    Ok(())
}
