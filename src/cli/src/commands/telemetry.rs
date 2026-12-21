use crate::cli::GlobalFlags;
use anyhow::Context;
use boxlite::telemetry;

pub const NOTICE: &str = concat!(
    "Local usage reporting is on by default. Run 'boxlite telemetry disable' to opt out for this home.\n\n",
    "To measure usage and reliability, BoxLite sends random installation, box and event IDs, ",
    "SDK, version, OS, architecture, time zone, operation times, triggers, results, execution ",
    "durations and exit codes to opensource.telemetry.boxlite.ai by default. The receiver can infer ",
    "country from the connection IP. Commands, arguments and output stay local.\n\n",
    "Set BOXLITE_TELEMETRY_URL or the endpoint field in the home's telemetry.json to a full ",
    "HTTP or HTTPS URL. The environment takes precedence. Run 'boxlite telemetry status' to check it. ",
    "Use HTTP only for trusted local debugging because it sends events in cleartext.\n\n",
    "Unsent events expire after 24 hours. The proposed retention period for event details ",
    "on the receiver is 30 days.",
);

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Enable reporting for the selected BoxLite home
    Enable,
    /// Disable reporting for all local runtimes using this home
    Disable,
    /// Show the home preference, effective endpoint and their sources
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
    let (enabled, endpoint) = if matches!(action, Action::Status) {
        let settings =
            telemetry::settings(&home).context("Telemetry paused (invalid configuration)")?;
        println!("Usage interval: {}h", settings.interval_hours);
        if let Some(reason) = settings.disabled_by {
            println!("Telemetry: disabled ({reason})");
            return Ok(());
        }
        (settings.enabled, Some((settings.endpoint, settings.source)))
    } else {
        let enabled = matches!(action, Action::Enable);
        telemetry::set_preference(&home, enabled)
            .with_context(|| format!("saving telemetry preference in {}", home.display()))?;
        (Some(enabled), None)
    };
    println!("Home: {}", home.display());
    match enabled {
        None => println!("Telemetry: enabled (default)"),
        Some(true) => println!("Telemetry: enabled (user setting)"),
        Some(false) => println!("Telemetry: disabled (user setting)"),
    }
    if let Some((url, source)) = endpoint {
        println!("Endpoint: {url} ({source})");
    }
    Ok(())
}
