//! JSON service configuration, read once at startup.
use crate::error::{Error, Kind};
use serde::de::DeserializeOwned;
use std::path::Path;
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub request_timeout_ms: u64,
    pub shutdown_timeout_ms: u64,
    pub max_in_flight: usize,
}

pub trait Validate {
    fn validate(&self) -> Result<(), Error>;
}

impl Validate for Limits {
    fn validate(&self) -> Result<(), Error> {
        if self.request_timeout_ms == 0 {
            return Err(Error::new(
                Kind::Permanent,
                "request_timeout_ms must be positive",
            ));
        }
        if self.shutdown_timeout_ms == 0 {
            return Err(Error::new(
                Kind::Permanent,
                "shutdown_timeout_ms must be positive",
            ));
        }
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.max_in_flight) {
            return Err(Error::new(
                Kind::Permanent,
                "max_in_flight exceeds admission range",
            ));
        }
        Ok(())
    }
}

pub fn parse<T: DeserializeOwned + Validate>(input: &[u8]) -> Result<T, Error> {
    let settings: T = serde_json::from_slice(input).map_err(|e| {
        Error::new(Kind::Permanent, "decode service configuration JSON").with_source(e)
    })?;
    settings.validate()?;
    Ok(settings)
}

pub async fn load<T: DeserializeOwned + Validate>(path: impl AsRef<Path>) -> Result<T, Error> {
    // Limit accidental reads of data files at bootstrap.
    const MAX_BYTES: usize = 1024 * 1024;
    let read_error = |e| Error::new(Kind::Permanent, "read service configuration").with_source(e);
    let file = tokio::fs::File::open(path).await.map_err(read_error)?;
    let mut buf = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(read_error)?;
    if buf.len() > MAX_BYTES {
        return Err(Error::new(Kind::Permanent, "configuration exceeds 1 MiB"));
    }
    parse(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_validated_local_settings() {
        let limits: Limits = load(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/local.json"))
            .await
            .unwrap();
        assert_eq!(limits.max_in_flight, 16);
        assert!(load::<Limits>("nonexistent.json").await.is_err());
    }

    #[test]
    fn rejects_bad_limits_without_quoting_input() {
        let mut data: serde_json::Value =
            serde_json::from_str(include_str!("../../examples/local.json")).unwrap();
        for key in ["max_in_flight", "request_timeout_ms", "shutdown_timeout_ms"] {
            let prev = data[key].take();
            data[key] = 0.into();
            assert!(
                parse::<Limits>(&serde_json::to_vec(&data).unwrap())
                    .unwrap_err()
                    .to_string()
                    .contains(key)
            );
            data[key] = prev;
        }
        let error = parse::<Limits>(br#"{"max_in_flight":"tenant-secret"}"#).unwrap_err();
        assert!(!format!("{error:?}").contains("tenant-secret"));
    }
}
