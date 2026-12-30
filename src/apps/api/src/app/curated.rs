//! Operator-selected images for both Runner startup and Create.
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

pub(super) fn from_env() -> Vec<(String, String)> {
    parse(|key| env::var(key)).unwrap_or_else(|| {
        tracing::warn!("invalid curated image configuration; skipping Runner prewarm");
        Vec::new()
    })
}

fn parse(read: impl Fn(&str) -> Result<String, VarError>) -> Option<Vec<(String, String)>> {
    let get = |key: &str| match read(key) {
        Ok(value) => Some(value),
        Err(VarError::NotPresent) => Some(String::new()),
        Err(VarError::NotUnicode(_)) => None,
    };
    // Leave room for the identity, ledger and control fields in a 64 KiB Runner frame.
    let mut remaining = 32 * 1024usize;
    let mut refs = Vec::new();
    let mut add = |name: &str, image: &str| {
        if !valid_image(image) {
            return None;
        }
        // Field 9 takes one key byte and at most two length bytes for a 512-byte ref.
        remaining = remaining.checked_sub(image.len() + 3)?;
        refs.push((name.to_owned(), image.to_owned()));
        Some(())
    };
    for ((key, default), name) in BUILTINS.into_iter().zip(["base", "python", "node"]) {
        let value = get(key)?;
        add(name, if value.is_empty() { default } else { &value })?;
    }
    let extra = get("BOXLITE_SYSTEM_IMAGES")?;
    for entry in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, image) = entry.split_once('=')?;
        if name.trim().is_empty() {
            return None;
        }
        add(name.trim(), image.trim())?;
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
            defaults.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>(),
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
            refs.iter().map(|(_, r)| r.as_str()).collect::<Vec<_>>(),
            [
                defaults[0].1.as_str(),
                "example.org/python:2",
                defaults[2].1.as_str(),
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
