use crate::cli::GlobalFlags;
use anyhow::Context;
use boxlite::telemetry;

pub const NOTICE: &str = concat!(
    "BoxLite reports daily usage and sampled Box operations by default to telemetry.boxlite.ai ",
    "or your configured receiver. The same random user UUID covers local and Cloud clients. ",
    "Daily activity includes client OS, architecture, available time zone and detected WSL2. ",
    "The service stores full exit IP, country, subdivision, city and city coordinates without a fixed expiry. ",
    "Guest command text, arguments and output stay local. Use BOXLITE_TELEMETRY=off, DO_NOT_TRACK=1 or ",
    "'boxlite telemetry disable' to opt out. See 'boxlite telemetry preview' for examples."
);

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Enable reporting for this user and selected home
    Enable,
    /// Disable reporting across this user’s CLI and SDKs
    Disable,
    /// Show the home preference, effective endpoint and their sources
    Status,
    /// Print offline examples of the activity, counts and trace requests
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
        if telemetry::usage::directory().is_ok_and(|dir| dir.join("dropped").is_file()) {
            println!("Usage gap detected (storage limit or lock timeout)");
        }
        println!("Usage interval: {}h", settings.interval_hours);
        if let Some(reason) = settings.disabled_by {
            println!("Telemetry: disabled ({reason})");
            return Ok(());
        }
        (settings.enabled, Some((settings.endpoint, settings.source)))
    } else {
        let enabled = matches!(action, Action::Enable);
        telemetry::set_preference(&home, enabled)
            .and_then(|_| telemetry::usage::set_user_preference(enabled))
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
