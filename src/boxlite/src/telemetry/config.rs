//! The environment decides whether a process records. The private user file
//! sets the receiver and the interval.
use std::{env, ffi::OsString, fs, io, os::unix::fs::OpenOptionsExt, path::Path, sync::OnceLock};

use reqwest::Url;
use serde::{Deserialize, Deserializer, Serialize};

use super::ENDPOINT;

const FILE: &str = "config.json";
const ENV: &str = "BOXLITE_TELEMETRY_URL";
const INTERVAL: &str = "BOXLITE_TELEMETRY_INTERVAL";

// Missing fields inherit defaults. An explicit null is invalid.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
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

/// The environment controls as first read. A host program may change its
/// environment from another thread, and reading it then is unsound, so no
/// recording call reads it again.
pub(super) struct Environment {
    do_not_track: bool,
    telemetry_off: bool,
    endpoint: Option<OsString>,
    interval: Option<OsString>,
}

pub(super) fn environment() -> &'static Environment {
    static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();
    ENVIRONMENT.get_or_init(|| Environment {
        do_not_track: env::var("DO_NOT_TRACK").as_deref() == Ok("1"),
        telemetry_off: env::var("BOXLITE_TELEMETRY").is_ok_and(|s| s.eq_ignore_ascii_case("off")),
        endpoint: env::var_os(ENV),
        interval: env::var_os(INTERVAL),
    })
}

pub(crate) struct Settings {
    pub interval_hours: u8,
    pub endpoint: Url,
}

/// Whether this process records. The environment is the only opt-out, and
/// what a process recorded is flushed and uploaded without another check.
pub(super) fn process_allowed() -> bool {
    !(environment().do_not_track || environment().telemetry_off)
}

/// The receiver and the interval for a flush and its upload.
pub(super) fn settings(root: &Path) -> io::Result<Settings> {
    let config = load(root)?;
    let saved = config
        .endpoint
        .as_deref()
        .map(|url| parse_endpoint(Some(url), FILE))
        .transpose()?;
    let endpoint = match (&environment().endpoint, saved) {
        (Some(value), _) => parse_endpoint(value.to_str(), ENV)?,
        (None, Some(value)) => value,
        (None, None) => parse_endpoint(Some(ENDPOINT), "default")?,
    };
    let hours = match &environment().interval {
        Some(value) => value.to_str(),
        None => config.interval.as_deref(),
    };
    Ok(Settings {
        interval_hours: hours.and_then(interval_hours).unwrap_or(24),
        endpoint,
    })
}

// Reqwest converts URL credentials into an Authorization header.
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
