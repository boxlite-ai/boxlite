//! Operator-selected public images for Runner startup. Create always uses its own image.
use super::spec::valid_image;
use std::env::{self, VarError};

const BUILTINS: [(&str, &str); 3] = [
    (
        "BOXLITE_SYSTEM_BASE_IMAGE",
        "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0",
    ),
    (
        "BOXLITE_SYSTEM_PYTHON_IMAGE",
        "ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0",
    ),
    (
        "BOXLITE_SYSTEM_NODE_IMAGE",
        "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
    ),
];

pub(super) fn from_env() -> Vec<String> {
    parse(|key| env::var(key)).unwrap_or_else(|| {
        tracing::warn!("invalid curated image configuration; skipping Runner prewarm");
        Vec::new()
    })
}

fn parse(read: impl Fn(&str) -> Result<String, VarError>) -> Option<Vec<String>> {
    let get = |key: &str| match read(key) {
        Ok(value) => Some(value),
        Err(VarError::NotPresent) => Some(String::new()),
        Err(VarError::NotUnicode(_)) => None,
    };
    // Leave room for the identity, ledger and control fields in a 64 KiB Runner frame.
    let mut remaining = 32 * 1024usize;
    let mut refs = Vec::new();
    let mut add = |image: &str| {
        if !valid_image(image) {
            return None;
        }
        // Field 9 takes one key byte and at most two length bytes for a 512-byte ref.
        remaining = remaining.checked_sub(image.len() + 3)?;
        refs.push(image.to_owned());
        Some(())
    };
    for (key, default) in BUILTINS {
        let value = get(key)?;
        add(if value.is_empty() { default } else { &value })?;
    }
    let extra = get("BOXLITE_SYSTEM_IMAGES")?;
    for entry in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, image) = entry.split_once('=')?;
        if name.trim().is_empty() {
            return None;
        }
        add(image.trim())?;
    }
    Some(refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_carries_defaults_overrides_and_additions_in_order() {
        let defaults = parse(|_| Err(VarError::NotPresent)).unwrap();
        assert_eq!(
            defaults,
            [
                "ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0",
                "ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0",
                "ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0",
            ]
        );
        let refs = parse(|key| {
            Ok(match key {
                "BOXLITE_SYSTEM_PYTHON_IMAGE" => "example.org/python:2",
                "BOXLITE_SYSTEM_IMAGES" => {
                    " tools = example.org/tool:v1 , , cli=example.org/cli:2 "
                }
                _ => "",
            }
            .to_owned())
        })
        .unwrap();
        assert_eq!(
            refs,
            [
                defaults[0].as_str(),
                "example.org/python:2",
                defaults[2].as_str(),
                "example.org/tool:v1",
                "example.org/cli:2"
            ]
        );
    }

    #[test]
    fn invalid_or_oversize_configuration_discards_the_entire_list() {
        for extra in [
            "missing",
            "=image",
            "name=",
            "a=ok,b=../path",
            &"x=image,".repeat(5000),
        ] {
            assert!(
                parse(|key| match key {
                    "BOXLITE_SYSTEM_IMAGES" => Ok(extra.to_owned()),
                    _ => Err(VarError::NotPresent),
                })
                .is_none()
            );
        }
        assert!(parse(|_| Ok("x".repeat(513))).is_none());
    }
}
