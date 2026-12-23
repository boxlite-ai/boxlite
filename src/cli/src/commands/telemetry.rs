use anyhow::Context;
use boxlite::telemetry;

pub const NOTICE: &str = concat!(
    "BoxLite reports daily usage and sampled Box operations by default to telemetry.boxlite.ai ",
    "or your configured receiver. The same random user UUID covers local and Cloud clients. ",
    "Daily activity includes client OS, architecture, available time zone and detected WSL2. ",
    "The service stores full exit IP, country, subdivision, city and city coordinates without a fixed expiry. ",
    "Guest command text, arguments and output stay local. Use BOXLITE_TELEMETRY=off, DO_NOT_TRACK=1 or ",
    "'boxlite telemetry disable' to opt out."
);

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Enable reporting for this user
    Enable,
    /// Disable reporting across this user’s CLI and SDKs
    Disable,
    /// Show effective settings and the user telemetry directory
    Status,
}

pub fn execute(action: Action) -> anyhow::Result<()> {
    let dir = telemetry::usage::directory()?;
    if !matches!(action, Action::Status) {
        let enabled = matches!(action, Action::Enable);
        telemetry::usage::set_user_preference(enabled)
            .with_context(|| format!("saving telemetry preference in {}", dir.display()))?;
        let choice = if enabled { "enabled" } else { "disabled" };
        println!("Telemetry preference: {choice} (user setting)");
        return Ok(());
    }
    println!("Telemetry directory: {}", dir.display());
    let settings = telemetry::settings()
        .context("Telemetry: disabled (invalid configuration, reporting paused)")?;
    if let Some(reason) = settings.disabled_by {
        println!("Telemetry: disabled ({reason})");
    } else if settings.enabled.is_some() {
        println!("Telemetry: enabled (user setting)");
    } else {
        println!("Telemetry: enabled (default)");
    }
    println!("Endpoint: {} ({})", settings.endpoint, settings.source);
    println!("Usage interval: {}h", settings.interval_hours);
    if dir.join("dropped").is_file() {
        println!("Usage gap detected (storage limit or lock timeout)");
    }
    Ok(())
}
