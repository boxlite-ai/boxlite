//! Per-home reporting controls shared by the CLI and the background sender.
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use reqwest::Url;
use serde_json::{Map, Value};

use super::ENDPOINT;

const FILE: &str = "telemetry.json";
const ENV: &str = "BOXLITE_TELEMETRY_URL";

fn load(home: &Path) -> io::Result<Map<String, Value>> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "telemetry.json must contain a JSON object",
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error),
    }
}

fn enabled(config: &Map<String, Value>) -> io::Result<Option<bool>> {
    match config.get("enabled") {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "telemetry.json requires a boolean enabled field",
        )),
    }
}

/// None means the user has never set a reporting switch for this home.
pub fn preference(home: &Path) -> io::Result<Option<bool>> {
    enabled(&load(home)?)
}

/// Replace only the switch. An environment override must never become a saved preference.
pub fn set_preference(home: &Path, enabled: bool) -> io::Result<()> {
    let mut config = match load(home) {
        Ok(config) => config,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Map::new(),
        Err(error) => return Err(error),
    };
    config.insert("enabled".into(), Value::Bool(enabled));
    fs::create_dir_all(home)?;
    let file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer(&file, &config)?;
    file.persist(home.join(FILE))?;
    Ok(())
}

/// One snapshot keeps the home switch and the destination consistent.
pub struct Settings {
    pub enabled: Option<bool>,
    pub endpoint: Url,
    pub source: &'static str,
}

pub fn settings(home: &Path) -> io::Result<Settings> {
    Source::new(home).read()
}

/// Capture the process override once, but reload the home before each send.
pub(super) struct Source {
    pub home: PathBuf,
    pub env_url: Option<OsString>,
}

impl Source {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.into(),
            env_url: env::var_os(ENV),
        }
    }

    pub fn active_endpoint(&self) -> Option<Url> {
        let settings = self.read().ok()?;
        (settings.enabled != Some(false)).then_some(settings.endpoint)
    }

    fn read(&self) -> io::Result<Settings> {
        let config = load(&self.home)?;
        let enabled = enabled(&config)?;
        let (raw, source) = match (self.env_url.as_ref(), config.get("endpoint")) {
            (Some(value), _) => (value.to_str(), ENV),
            (None, Some(value)) => (value.as_str(), FILE),
            (None, None) => (Some(ENDPOINT), "default"),
        };
        Ok(Settings {
            enabled,
            endpoint: parse_endpoint(raw, source)?,
            source,
        })
    }
}

// Reqwest converts URL credentials into an Authorization header.
// Only accept destinations that can also be shown by status.
fn parse_endpoint(raw: Option<&str>, source: &str) -> io::Result<Url> {
    raw.filter(|s| {
        s.split_once(':')
            .is_some_and(|(_, rest)| rest.starts_with("//"))
    })
    .and_then(|value| Url::parse(value).ok())
    .filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{source} requires an HTTP or HTTPS URL without credentials, query or fragment"
            ),
        )
    })
}
