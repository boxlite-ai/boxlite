use base64::{Engine, engine::general_purpose::STANDARD};
use cp_common::error::{Error, Kind};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub generation: u64,
    pub crc32c: u32,
}

#[derive(Deserialize)]
pub(super) struct Metadata {
    generation: String,
    crc32c: String,
}

impl Metadata {
    pub(super) fn version(&self, kind: Kind) -> Result<Version, Error> {
        let bad = || Error::new(kind, "invalid GCS generation or CRC32C");
        let generation = self
            .generation
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(bad)?;
        let crc: [u8; 4] = STANDARD
            .decode(&self.crc32c)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(bad)?;
        Ok(Version {
            generation,
            crc32c: u32::from_be_bytes(crc),
        })
    }
}
