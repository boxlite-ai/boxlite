//! The CLI, producers and detached helpers read the same private user file.
use std::{env, ffi::OsString, fs, io, os::unix::fs::OpenOptionsExt, path::Path, sync::OnceLock};

use reqwest::Url;
use serde::{Deserialize, Deserializer, Serialize};

use super::{ENDPOINT, usage};

pub(super) const FILE: &str = "config.json";
const ENV: &str = "BOXLITE_TELEMETRY_URL";
const INTERVAL: &str = "BOXLITE_TELEMETRY_INTERVAL";

// Missing fields inherit defaults. Explicit nulls must not silently enable reporting.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    interval: Option<String>,
}

fn interval_hours(value: &str) -> Option<u8> {
    value
        .strip_suffix('h')?
        .parse()
        .ok()
        .filter(|h| (1..=24).contains(h))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid telemetry config.json")
}

fn load(root: &Path) -> io::Result<Config> {
    let mut file = match fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(FILE))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("config.json must be a regular file"));
    }
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut file, &mut bytes)?;
    // Serde also accepts positional arrays for structs. Only an object is a config.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(invalid());
    }
    let config: Config = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if config
        .interval
        .as_deref()
        .is_some_and(|v| interval_hours(v).is_none())
    {
        return Err(invalid());
    }
    Ok(config)
}

/// Change only the saved switch, even when an environment override is active.
pub(super) fn updated(root: &Path, enabled: bool) -> io::Result<impl Serialize> {
    let mut config = match load(root) {
        Ok(config) => config,
        Err(e) if !enabled && e.kind() == io::ErrorKind::InvalidData => Config::default(),
        Err(e) => return Err(e),
    };
    config.enabled = Some(enabled);
    Ok(config)
}

/// The environment controls as first read. A host program may change its
/// environment from another thread, and reading it then is unsound, so no
/// recording call reads it again.
pub(super) struct Environment {
    do_not_track: bool,
    telemetry_off: bool,
    endpoint: Option<OsString>,
    interval: Option<OsString>,
    /// The variables a detached uploader inherits.
    pub uploader: Vec<(&'static str, OsString)>,
}

const UPLOADER_VARIABLES: [&str; 14] = [
    "HOME",
    "XDG_STATE_HOME",
    "BOXLITE_TELEMETRY_URL",
    "BOXLITE_TELEMETRY",
    "DO_NOT_TRACK",
    "BOXLITE_TELEMETRY_INTERVAL",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
];

pub(super) fn environment() -> &'static Environment {
    static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();
    ENVIRONMENT.get_or_init(|| Environment {
        do_not_track: env::var("DO_NOT_TRACK").as_deref() == Ok("1"),
        telemetry_off: env::var("BOXLITE_TELEMETRY").is_ok_and(|s| s.eq_ignore_ascii_case("off")),
        endpoint: env::var_os(ENV),
        interval: env::var_os(INTERVAL),
        uploader: UPLOADER_VARIABLES
            .into_iter()
            .filter_map(|key| Some((key, env::var_os(key)?)))
            .collect(),
    })
}

fn process_disabled_by() -> Option<&'static str> {
    if environment().do_not_track {
        Some("DO_NOT_TRACK")
    } else if environment().telemetry_off {
        Some("BOXLITE_TELEMETRY")
    } else if !process_allowed() {
        Some("process setting")
    } else {
        None
    }
}

pub struct Settings {
    pub enabled: Option<bool>,
    pub disabled_by: Option<&'static str>,
    pub interval_hours: u8,
    pub endpoint: Url,
    pub source: &'static str,
}

pub fn settings() -> io::Result<Settings> {
    resolve(&usage::directory()?, process_disabled_by())
}

pub(super) fn process_allowed() -> bool {
    super::PROCESS.load(std::sync::atomic::Ordering::Relaxed)
}

pub(super) fn allowed(root: &Path) -> io::Result<Option<Settings>> {
    if process_disabled_by().is_some() {
        return Ok(None);
    }
    let settings = resolve(root, None)?;
    Ok(settings.disabled_by.is_none().then_some(settings))
}

fn resolve(root: &Path, disabled_by: Option<&'static str>) -> io::Result<Settings> {
    let config = load(root)?;
    let saved = config
        .endpoint
        .as_deref()
        .map(|url| parse_endpoint(Some(url), FILE))
        .transpose()?;
    let (endpoint, source) = match (&environment().endpoint, saved) {
        (Some(value), _) => (parse_endpoint(value.to_str(), ENV)?, ENV),
        (None, Some(value)) => (value, FILE),
        (None, None) => (parse_endpoint(Some(ENDPOINT), "default")?, "default"),
    };
    let hours = match &environment().interval {
        Some(value) => value.to_str(),
        None => config.interval.as_deref(),
    };
    Ok(Settings {
        disabled_by: disabled_by.or((config.enabled == Some(false)).then_some("user setting")),
        interval_hours: hours.and_then(interval_hours).unwrap_or(24),
        enabled: config.enabled,
        endpoint,
        source,
    })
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
