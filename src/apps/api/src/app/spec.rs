//! The hosted image subset. Keep the VM crate out of the API binary. The
//! integration test decodes these bytes with the Runner's real BoxOptions.
mod name;

use crate::{ApiError, INVALID, ResultOf};
use cp_contracts::types::{MAX_LUA, Resources};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    image: String,
    name: Option<String>,
    cpus: Option<f64>,
    memory_mib: Option<u32>,
    disk_size_gb: Option<u64>,
    network: Option<Network>,
    detach: Option<bool>,
    tty: Option<bool>,
    user: Option<String>,
    working_dir: Option<String>,
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Network {
    mode: String,
}

pub(super) struct Spec {
    pub amount: Resources,
    pub body: Value,
    pub runtime: Vec<u8>,
}

pub(super) fn valid_image(image: &str) -> bool {
    !image.is_empty()
        && image.len() <= 512
        && image.as_bytes()[0].is_ascii_alphanumeric()
        && image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/.:_-@".contains(&c))
        && !image.split('/').any(|part| matches!(part, "" | "." | ".."))
}

impl Spec {
    pub fn parse(body: Value, id: &str) -> ResultOf<Self> {
        let input: Input = serde_json::from_value(body).map_err(|_| INVALID)?;
        let cpu = input.cpus.unwrap_or(1.);
        let cpu_milli = (cpu * 1000.).round() as u64;
        let memory_mib = u64::from(input.memory_mib.unwrap_or(1024));
        let disk = input.disk_size_gb.unwrap_or(10);
        if !(125..=255_000).contains(&cpu_milli)
            || cpu_milli as f64 / 1000. != cpu
            || memory_mib == 0
            || disk == 0
            || disk > MAX_LUA >> 30
            || !valid_image(&input.image)
            || input.name.as_deref().is_some_and(|name| {
                name.is_empty()
                    || name.len() > 128
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            })
            || input
                .env
                .iter()
                .any(|(key, v)| key.is_empty() || key.contains(['=', '\0']) || v.contains('\0'))
        {
            return Err(INVALID);
        }
        let network = match input.network.as_ref().map(|n| n.mode.as_str()) {
            Some("disabled") => json!("Disabled"),
            None | Some("enabled") => json!({"Enabled":{"allow_net":[]}}),
            _ => return Err(INVALID),
        };
        let name = match input.name {
            Some(name) => name,
            None => name::generate(id).ok_or(ApiError::new(500, "internal"))?,
        };
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let body = json!({
            "box_id":id,"name":name,"image":input.image,"status":"running",
            "cpus":cpu,"memory_mib":memory_mib,"labels":input.labels,
            "created_at":at,"updated_at":at,"privileged":false,
            "auto_stop":0,"auto_delete":0,"auto_resume":false,
        });
        let runtime = serde_json::to_vec(&json!({
            "rootfs":{"Image":input.image}, "cpus":cpu, "memory_mib":memory_mib, "disk_size_gb":disk,
            "network":network, "detach":input.detach.unwrap_or(false), "auto_remove":false,
            "env":input.env.into_iter().collect::<Vec<_>>(), "working_dir":input.working_dir,
            "user":input.user,"entrypoint":input.entrypoint,"cmd":input.cmd,
            "tty":input.tty.unwrap_or(false),
        })).map_err(|_|INVALID)?;
        Ok(Self {
            body,
            amount: Resources {
                cpu_milli,
                memory_mib,
                disk_bytes: disk << 30,
            },
            runtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_names_encode_the_entire_box_id() {
        for (id, expected) in [
            ("000000000000", "agile-alpaca-0000000"),
            ("000000000077", "agile-wren-0000000"),
            ("000000000078", "amber-alpaca-0000000"),
            ("00000000257f", "zippy-wren-0000000"),
            ("000000002580", "agile-alpaca-0000001"),
            ("00000004b000", "agile-alpaca-0000010"),
            ("b43333fb05e3", "cozy-otter-k72mp4x"),
            ("ffffffffffff", "astute-capybara-v9t0v9t"),
        ] {
            let spec = Spec::parse(json!({"image":"alpine"}), id).unwrap();
            assert_eq!(spec.body["name"], expected, "{id}");
        }
    }

    #[test]
    fn null_requests_a_default_and_explicit_names_keep_their_validation() {
        let parse =
            |name: Value| Spec::parse(json!({"image":"alpine","name":name}), "b43333fb05e3");
        let generated = parse(Value::Null).unwrap();
        assert_eq!(generated.body["name"], "cozy-otter-k72mp4x");

        let maximum = "A_9.".repeat(32);
        let named = parse(json!(maximum)).unwrap();
        assert_eq!(named.body["name"], maximum);
        assert_eq!(named.runtime, generated.runtime);
        for invalid in [json!(""), json!("a/b"), json!(maximum + "x"), json!(42)] {
            assert!(matches!(
                parse(invalid),
                Err(ApiError {
                    status: 400,
                    code: "invalid_argument"
                })
            ));
        }
    }

    #[test]
    fn image_subset_is_exact_and_runtime_decodable() {
        let input = json!({"image":"alpine:3.21","cpus":0.125,"env":{"K":"V"},"network":{"mode":"disabled"}});
        let spec = Spec::parse(input, "012345abcdef").unwrap();
        let options: boxlite_rest::BoxOptions = serde_json::from_slice(&spec.runtime).unwrap();
        assert!(!options.tty);
        let interactive =
            Spec::parse(json!({"image":"alpine","tty":true}), "012345abcdef").unwrap();
        assert!(
            serde_json::from_slice::<boxlite_rest::BoxOptions>(&interactive.runtime)
                .unwrap()
                .tty
        );
        assert_eq!(options.cpus, Some(0.125));
        assert_eq!(options.env, [("K".to_owned(), "V".to_owned())]);
        assert_eq!(spec.amount.cpu_milli, 125);
        assert_eq!(spec.amount.memory_mib, 1024);
        assert_eq!(spec.amount.disk_bytes, 10 << 30);
        assert!(spec.body.get("env").is_none());
        for invalid in [
            json!({"image":"a","cpus":1.0001}),
            json!({"image":"a","memory_mib":0}),
            json!({"image":"a","disk_size_gb":1<<23}),
            json!({"image":"a","advanced":{"privileged":true}}),
            json!({"image":"a","rootfs_path":"/tmp"}),
            json!({"image":"../etc"}),
            json!({"image":"a","network":{"mode":"enabled","allow_net":["example.com"]}}),
        ] {
            assert!(Spec::parse(invalid, "012345abcdef").is_err());
        }
    }
}
