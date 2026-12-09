//! Read a local boxlite.toml into the deployment API's environment-specific specification.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Component, Path},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Document {
    name: Option<String>,
    app: App,
    runtime: Option<Runtime>,
    service: Vec<Service>,
    schedule: Vec<Schedule>,
    database: Option<Database>,
    volume: Vec<Volume>,
    auth: Option<Auth>,
    domains: Domains,
    access: Option<String>,
    public_paths: Vec<String>,
    variables: BTreeMap<String, toml::Value>,
    secrets: BTreeMap<String, toml::Value>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct App {
    name: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Runtime {
    image: Option<String>,
    size: Option<String>,
    build: Vec<String>,
    output: Option<String>,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Service {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "static")]
    static_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<String>,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Schedule {
    name: String,
    cron: String,
    target: String,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Database {
    migrations: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Volume {
    name: String,
    mount: String,
    mode: Option<String>,
    from: Option<String>,
    path: Option<String>,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Auth {
    providers: Vec<String>,
    protect: Vec<String>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Domains {
    custom: Vec<String>,
}

#[derive(Default)]
pub(super) struct Diagnostics {
    pub errors: Vec<Value>,
    pub warnings: Vec<Value>,
}

impl Diagnostics {
    pub fn error(&mut self, file: &str, rule: &str, message: impl AsRef<str>) {
        self.errors
            .push(json!({"file":file,"rule":rule,"message":message.as_ref()}))
    }
    pub fn warn(&mut self, rule: &str, message: impl AsRef<str>) {
        self.warnings
            .push(json!({"rule":rule,"message":message.as_ref()}))
    }
    fn manifest(&mut self, rule: &str, message: impl AsRef<str>) {
        self.error("boxlite.toml", rule, message);
    }
}

pub(super) fn relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

fn merge(base: &mut toml::Value, patch: toml::Value) {
    match (base, patch) {
        (toml::Value::Table(base), toml::Value::Table(patch)) => {
            for (key, value) in patch {
                if let Some(old) = base.get_mut(&key) {
                    merge(old, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

fn name_valid(name: &str, minimum: usize) -> bool {
    (minimum..=31).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn position_error(source: &str, error: toml::de::Error, rule: &str, d: &mut Diagnostics) {
    let mut entry = json!({"file":"boxlite.toml","rule":rule,"message":error.message()});
    if let Some(span) = error.span() {
        entry["line"] = json!(source[..span.start].lines().count().max(1));
    }
    d.errors.push(entry);
}

fn cron_valid(expr: &str) -> bool {
    let fields: Vec<_> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    let limits: [(u8, u8, &[&str]); 5] = [
        (0, 59, &[]),
        (0, 23, &[]),
        (1, 31, &[]),
        (
            1,
            12,
            &[
                "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
            ],
        ),
        (0, 7, &["sun", "mon", "tue", "wed", "thu", "fri", "sat"]),
    ];
    fields
        .into_iter()
        .zip(limits)
        .all(|(field, (low, high, names))| {
            let number = |s: &str| {
                s.parse::<u8>()
                    .ok()
                    .or_else(|| {
                        names
                            .iter()
                            .position(|n| n.eq_ignore_ascii_case(s))
                            .map(|i| low + i as u8)
                    })
                    .filter(|v| (low..=high).contains(v))
            };
            field.split(',').all(|entry| {
                let (range, step) = entry.split_once('/').unwrap_or((entry, "1"));
                if !step.parse::<u32>().is_ok_and(|s| s > 0) {
                    return false;
                }
                if range == "*" {
                    return true;
                }
                let (a, b) = range.split_once('-').unwrap_or((range, range));
                matches!((number(a),number(b)),(Some(a),Some(b)) if a<=b)
            })
        })
}

fn environment_map(
    values: BTreeMap<String, toml::Value>,
    secret: bool,
    d: &mut Diagnostics,
) -> BTreeMap<String, String> {
    static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z_][A-Z_0-9]*$").unwrap());
    static REFERENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]*/[A-Za-z0-9_./-]+$").unwrap());
    let mut output = BTreeMap::new();
    for (key, value) in values {
        let value = match value {
            toml::Value::String(s) => s,
            toml::Value::Integer(_) | toml::Value::Float(_) | toml::Value::Boolean(_) => {
                value.to_string()
            }
            _ => {
                d.manifest("invalid_type", format!("{key} requires a scalar value"));
                continue;
            }
        };
        if !KEY.is_match(&key) {
            d.manifest(
                if secret {
                    "invalid_secret_ref"
                } else {
                    "invalid_variable"
                },
                format!("invalid environment variable name {key}"),
            );
        }
        if key == "PORT" || key == "DATABASE_URL" || key.starts_with("BOXLITE_") {
            d.manifest("reserved_variable", format!("{key} is set by BoxLite"));
        }
        if secret && !REFERENCE.is_match(&value) {
            d.manifest(
                "invalid_secret_ref",
                format!("{key} needs a secret reference such as app/name"),
            );
        }
        output.insert(key, value);
    }
    output
}

pub(super) fn parse(source: &str, env: &str, d: &mut Diagnostics) -> Option<Value> {
    let mut raw = match source.parse::<toml::Value>() {
        Ok(v) => v,
        Err(e) => {
            position_error(source, e, "toml_syntax", d);
            return None;
        }
    };
    let overrides = raw.as_table_mut()?.remove("env");
    if let Some(overrides) = overrides {
        let Some(environments) = overrides.as_table() else {
            d.manifest("invalid_type", "env must be a table");
            return None;
        };
        for (name, value) in environments {
            let Some(fields) = value.as_table() else {
                d.manifest("invalid_type", format!("env.{name} must be a table"));
                continue;
            };
            for key in fields.keys() {
                if !matches!(
                    key.as_str(),
                    "runtime"
                        | "service"
                        | "schedule"
                        | "volume"
                        | "database"
                        | "variables"
                        | "secrets"
                        | "public_paths"
                        | "domains"
                        | "auth"
                        | "access"
                ) {
                    d.manifest(
                        "unknown_field",
                        format!("unknown override env.{name}.{key}"),
                    );
                }
            }
        }
        if let Some(patch) = environments.get(env) {
            merge(&mut raw, patch.clone());
        }
    }
    let doc: Document = match raw.try_into() {
        Ok(doc) => doc,
        Err(e) => {
            let rule = if e.message().contains("unknown field") {
                "unknown_field"
            } else {
                "invalid_type"
            };
            position_error(source, e, rule, d);
            return None;
        }
    };
    let name = doc
        .app
        .name
        .as_deref()
        .or(doc.name.as_deref())
        .unwrap_or("");
    if doc
        .name
        .as_ref()
        .zip(doc.app.name.as_ref())
        .is_some_and(|(a, b)| a != b)
    {
        d.manifest("conflicting_name", "app.name and name differ");
    }
    if name.is_empty() {
        d.manifest("missing_field", "app.name is required");
    } else if !name_valid(name, 2) {
        d.manifest("invalid_name", format!("invalid App name {name}"));
    }
    let rt = doc.runtime.unwrap_or_default();
    let image = rt.image.as_deref().unwrap_or("");
    if image.is_empty() {
        d.manifest("missing_field", "runtime.image is required");
    } else if !matches!(image, "base" | "python" | "node") {
        d.manifest(
            "invalid_image",
            "runtime.image must be base, python or node",
        );
    }
    let size = rt.size.as_deref().unwrap_or("small");
    if !matches!(size, "nano" | "small" | "medium" | "large") {
        d.manifest("invalid_size", "invalid runtime.size");
    }
    let mut services = doc.service;
    let mut names = HashSet::new();
    let mut exposed: Vec<String> = Vec::new();
    for service in &mut services {
        if !name_valid(&service.name, 1) {
            d.manifest(
                "invalid_name",
                format!("invalid service name {}", service.name),
            );
        }
        if !names.insert(service.name.clone()) {
            d.manifest(
                "duplicate_service",
                format!("duplicate service {}", service.name),
            );
        }
        if service.port.is_some_and(|p| !(1..=65535).contains(&p)) {
            d.manifest("invalid_port", "service port must be between 1 and 65535");
        }
        if let Some(path) = &service.static_dir {
            if !relative(path) {
                d.manifest(
                    "invalid_path",
                    "service static directory must be inside the project",
                );
            }
            if service.command.is_some() {
                d.manifest(
                    "static_with_command",
                    "a static service cannot also specify command",
                );
            }
            if service.port.is_some() {
                d.warn("port_ignored", "port is ignored for static services");
            }
        } else if service.command.is_none() {
            d.manifest("missing_field", "service needs command or static");
        }
        if service.health.as_ref().is_some_and(|s| !s.starts_with('/')) {
            d.manifest("invalid_health", "service health must start with /");
        }
        if service.port.is_some() || service.static_dir.is_some() {
            exposed.push(service.name.clone());
            if service.command.is_some() && service.health.is_none() {
                service.health = Some("/".to_string());
            }
        } else if service.health.is_some() {
            d.warn(
                "health_ignored",
                "health is only checked on the exposed service",
            );
        }
    }
    if services.is_empty() {
        d.manifest("missing_field", "at least one [[service]] is required");
    } else if exposed.is_empty() {
        d.manifest(
            "no_exposed_service",
            "expose one service with port or static",
        );
    } else if exposed.len() > 1 {
        d.manifest(
            "multiple_exposed_services",
            "only one service can be exposed",
        );
    }
    for s in &doc.schedule {
        if !name_valid(&s.name, 1) {
            d.manifest("invalid_name", format!("invalid schedule name {}", s.name));
        }
        if !cron_valid(&s.cron) {
            d.manifest(
                "invalid_cron",
                format!("invalid schedule expression {}", s.cron),
            );
        }
        if !s
            .target
            .split_once(':')
            .is_some_and(|(name, path)| exposed.iter().any(|s| s == name) && path.starts_with('/'))
        {
            d.manifest(
                "invalid_schedule_target",
                "schedule target must name the exposed service and include a path",
            );
        }
    }
    let database = doc.database.map(|db| {
        let path = db.migrations.unwrap_or_else(|| "migrations/".into());
        if !relative(&path) {
            d.manifest(
                "invalid_path",
                "database.migrations must be inside the project",
            );
        }
        json!({"migrations":format!("{}/",path.trim_end_matches('/'))})
    });
    let mut mounts = HashSet::new();
    let volumes: Vec<_> = doc
        .volume
        .into_iter()
        .map(|vol| {
            let mode = vol.mode.as_deref().unwrap_or("rw");
            if !name_valid(&vol.name, 1) {
                d.manifest("invalid_name", "invalid volume name");
            }
            if !mounts.insert(vol.name.clone()) {
                d.manifest("duplicate_volume", format!("duplicate volume {}", vol.name));
            }
            if !vol.mount.starts_with('/') {
                d.manifest("invalid_path", "volume.mount must be absolute");
            }
            if !matches!(mode, "rw" | "ro") {
                d.manifest("invalid_volume_mode", "volume.mode must be rw or ro");
            }
            json!({"name":vol.name,"mount":vol.mount,"mode":mode,"from":vol.from,"path":vol.path})
        })
        .collect();
    let access = doc.access.as_deref().unwrap_or("private");
    if !matches!(access, "private" | "public" | "org") {
        d.manifest("invalid_access", "access must be private, org or public");
    }
    for path in &doc.public_paths {
        if !path.starts_with('/') || path == "/" || path.starts_with("/*") {
            d.manifest("invalid_path", format!("invalid public path {path}"));
        }
    }
    if let Some(auth) = &doc.auth {
        if auth.providers.is_empty()
            || auth.providers.iter().any(|p| {
                !matches!(
                    p.as_str(),
                    "github" | "google" | "email" | "apple" | "x" | "facebook" | "microsoft"
                )
            })
        {
            d.manifest(
                "invalid_auth",
                "auth.providers must name supported providers",
            );
        }
        if auth.protect.iter().any(|p| !p.starts_with('/')) {
            d.manifest("invalid_path", "auth.protect entries must start with /");
        }
    }
    static HOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,}$").unwrap()
    });
    for domain in &doc.domains.custom {
        if domain.len() > 253 || !HOST.is_match(domain) {
            d.manifest("invalid_domain", format!("invalid hostname {domain}"));
        }
    }
    let variables = environment_map(doc.variables, false, d);
    let secrets = environment_map(doc.secrets, true, d);
    for key in secrets.keys() {
        if variables.contains_key(key) {
            d.manifest(
                "duplicate_variable",
                format!("{key} is both a secret and variable"),
            );
        }
    }
    Some(
        json!({"app":name,"environment":env,"runtime":{"image":image,"size":size,"build":rt.build,"output":rt.output},
        "services":services,"schedules":doc.schedule,"database":database,"volumes":volumes,"auth":doc.auth,
        "domains":{"builtin":name,"custom":doc.domains.custom},"access":access,"public_paths":doc.public_paths,"variables":variables,"secrets":secrets}),
    )
}
