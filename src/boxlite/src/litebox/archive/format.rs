//! Fail-closed manifest format discriminator.

use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use std::fmt;

/// Classified archive manifest format before domain-specific deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestKind {
    LegacyDisk(u32),
    TaggedDisk(u32),
    FullCheckpoint(u32),
    LegacyFullDraft,
}

fn set_once<'de, A: MapAccess<'de>, T>(
    slot: &mut Option<Option<T>>,
    name: &'static str,
    val: Option<T>,
) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *slot = Some(val);
    Ok(())
}

#[derive(Default)]
struct DiscriminantRaw {
    format: Option<Option<String>>,
    format_version: Option<Option<u32>>,
    version: Option<Option<u32>>,
    memory_checkpoint: Option<Option<()>>,
}

impl<'de> serde::Deserialize<'de> for DiscriminantRaw {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = DiscriminantRaw;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a JSON object manifest")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut raw = DiscriminantRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "format" => set_once::<A, _>(&mut raw.format, "format", map.next_value()?)?,
                        "format_version" => set_once::<A, _>(
                            &mut raw.format_version,
                            "format_version",
                            map.next_value()?,
                        )?,
                        "version" => {
                            set_once::<A, _>(&mut raw.version, "version", map.next_value()?)?
                        }
                        "memory_checkpoint" => {
                            let v: Option<IgnoredAny> = map.next_value()?;
                            set_once::<A, _>(
                                &mut raw.memory_checkpoint,
                                "memory_checkpoint",
                                v.map(|_| ()),
                            )?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(raw)
            }
        }
        deserializer.deserialize_map(V)
    }
}

pub(crate) fn inspect_manifest_kind(bytes: &[u8]) -> BoxliteResult<ManifestKind> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| BoxliteError::Storage(format!("Invalid manifest UTF-8: {e}")))?;
    let raw: DiscriminantRaw = serde_json::from_str(text)
        .map_err(|e| BoxliteError::Storage(format!("Invalid manifest: {e}")))?;
    if matches!(raw.format, Some(None))
        || matches!(raw.format_version, Some(None))
        || matches!(raw.version, Some(None))
    {
        return Err(BoxliteError::Storage(
            "Invalid manifest: discriminant fields must not be null".into(),
        ));
    }
    if (raw.format.is_some() || raw.format_version.is_some()) && raw.version.is_some() {
        return Err(BoxliteError::Storage(
            "Invalid manifest: cannot mix 'version' with 'format'/'format_version'".into(),
        ));
    }
    match (
        raw.format,
        raw.format_version,
        raw.version,
        raw.memory_checkpoint,
    ) {
        (Some(Some(fmt)), Some(Some(fv)), None, mc) => {
            if fv == 0 {
                return Err(BoxliteError::Storage(
                    "Invalid manifest: format_version must be >= 1".into(),
                ));
            }
            match fmt.as_str() {
                "disk" if mc.is_some() => Err(BoxliteError::Storage(
                    "Invalid disk manifest: memory_checkpoint is not allowed".into(),
                )),
                "disk" => Ok(ManifestKind::TaggedDisk(fv)),
                "full" => Ok(ManifestKind::FullCheckpoint(fv)),
                _ => Err(BoxliteError::Storage(format!(
                    "Unsupported archive format: {fmt}"
                ))),
            }
        }
        (Some(_), None, _, _) | (None, Some(_), _, _) => Err(BoxliteError::Storage(
            "Invalid manifest: 'format' and 'format_version' must appear together".into(),
        )),
        (None, None, Some(Some(0)), _) => Err(BoxliteError::Storage(
            "Invalid manifest: version must be >= 1".into(),
        )),
        (None, None, Some(Some(8)), _) | (None, None, Some(Some(_)), Some(Some(()))) => {
            Ok(ManifestKind::LegacyFullDraft)
        }
        (None, None, Some(Some(v)), _) => Ok(ManifestKind::LegacyDisk(v)),
        (None, None, None, _) => Err(BoxliteError::Storage(
            "Invalid manifest: missing version or format".into(),
        )),
        _ => Err(BoxliteError::Storage(
            "Invalid manifest discriminants".into(),
        )),
    }
}
