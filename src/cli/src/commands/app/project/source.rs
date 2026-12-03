//! Build the source inventory used by the App upload and deployment endpoints.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{Context, Result};
use glob::{MatchOptions, Pattern};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::manifest::Diagnostics;

#[derive(Serialize)]
pub(super) struct SourceFile {
    pub path: String,
    pub size: u64,
    mode: u32,
    pub sha256: String,
}

#[derive(Default)]
pub(super) struct Source {
    pub files: Vec<SourceFile>,
    pub bytes: u64,
    pub migrations: Vec<Value>,
}

struct IgnoreRule {
    pattern: Pattern,
    only_directories: bool,
    ignore: bool,
    full_path: bool,
}

fn ignore_rules(root: &Path) -> Result<Vec<IgnoreRule>> {
    let mut patterns = String::from(
        ".git/\n.boxlite/\n.env*\nnode_modules/\n.venv/\n__pycache__/\ndist/\nbuild/\n.next/\n*.pem\nid_rsa*\n",
    );
    for name in [".gitignore", ".boxliteignore"] {
        match fs::read_to_string(root.join(name)) {
            Ok(text) => {
                patterns.push_str(&text);
                patterns.push('\n');
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut rules = Vec::new();
    for line in patterns
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (ignore, line) = line
            .strip_prefix('!')
            .map_or((true, line), |pat| (false, pat));
        let dir = line.ends_with('/');
        let line = line.trim_end_matches('/');
        let full_path = line.contains('/');
        if let Ok(pattern) = Pattern::new(line.trim_start_matches('/')) {
            rules.push(IgnoreRule {
                pattern,
                only_directories: dir,
                ignore,
                full_path,
            });
        }
    }
    Ok(rules)
}

fn read_migrations(root: &Path, dir: &str, diagnostics: &mut Diagnostics) -> Result<Vec<Value>> {
    let entries = match fs::read_dir(root.join(dir)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            diagnostics.warn(
                "path_missing",
                format!("{dir} does not exist; no migrations will run"),
            );
            return Ok(Vec::new());
        }
        Err(e) => return Err(e.into()),
    };
    let mut names = entries
        .map(|e| e.map(|f| f.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    let mut migrations = BTreeMap::new();
    for name in names
        .into_iter()
        .filter(|s| s.to_ascii_lowercase().ends_with(".sql"))
    {
        let valid = name
            .strip_suffix(".sql")
            .and_then(|s| s.split_once('_'))
            .filter(|(number, slug)| {
                number.len() >= 4
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
            .and_then(|(n, _)| n.parse::<u64>().ok());
        let file = format!("{dir}{name}");
        let Some(number) = valid else {
            diagnostics.error(
                &file,
                "migration_name",
                "name migration files NNNN_name.sql",
            );
            continue;
        };
        if migrations.contains_key(&number) {
            diagnostics.error(
                &file,
                "migration_duplicate",
                format!("migration number {number} appears twice"),
            );
            continue;
        }
        let sql = fs::read_to_string(root.join(&file))?;
        migrations.insert(
            number,
            json!({"file":name,"sha256":format!("{:x}",Sha256::digest(sql.as_bytes())),"sql":sql}),
        );
    }
    Ok(migrations.into_values().collect())
}

fn secret_in(bytes: &[u8]) -> Option<&'static str> {
    static PATTERNS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"-----BEGIN [A-Z ]*PRIVATE KEY-----", "a private key"),
            (r"AKIA[0-9A-Z]{16}", "an AWS access key id"),
            (r"sk-[A-Za-z0-9]{20,}", "an API secret key"),
            (r"bxl_app_", "a BoxLite App key"),
            (
                r"\b[a-z][a-z0-9]{1,15}_(live|test|svc)_[A-Za-z0-9]{6,}",
                "a BoxLite platform key",
            ),
        ]
        .into_iter()
        .map(|(pat, kind)| (Regex::new(pat).unwrap(), kind))
        .collect()
    });
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    PATTERNS
        .iter()
        .find_map(|(regex, kind)| regex.is_match(&text).then_some(*kind))
}

fn walk(
    root: &Path,
    rel: &Path,
    rules: &[IgnoreRule],
    output: &mut Source,
    d: &mut Diagnostics,
) -> Result<()> {
    let mut entries = fs::read_dir(root.join(rel))?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    let options = MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    for entry in entries {
        let kind = entry.file_type()?;
        if !kind.is_file() && !kind.is_dir() {
            continue;
        }
        let relative = rel.join(entry.file_name());
        let path = relative
            .to_str()
            .context("project source file name must be UTF-8")?;
        let name = relative.file_name().unwrap().to_str().unwrap();
        let ignored = rules
            .iter()
            .rev()
            .find(|rule| {
                (!rule.only_directories || kind.is_dir())
                    && rule
                        .pattern
                        .matches_with(if rule.full_path { path } else { name }, options)
            })
            .is_some_and(|r| r.ignore);
        if ignored {
            if kind.is_file()
                && (name == ".env"
                    || name.starts_with(".env.")
                    || name.ends_with(".pem")
                    || name.ends_with(".key")
                    || name.starts_with("id_rsa"))
            {
                d.warn(
                    "secret_file",
                    format!("{path} looks like a secret file (excluded)"),
                );
            }
            continue;
        }
        if kind.is_dir() {
            walk(root, &relative, rules, output, d)?;
            continue;
        }
        let metadata = entry.metadata()?;
        let size = metadata.len();
        let mut file = File::open(entry.path())?;
        let mut digest = Sha256::new();
        if (1..=1024 * 1024).contains(&size) {
            let mut head = Vec::new();
            Read::by_ref(&mut file).take(65536).read_to_end(&mut head)?;
            digest.update(&head);
            if let Some(kind) = secret_in(&head) {
                d.warn("secret_file",format!("{path} looks like it contains {kind} and is not excluded; add it to .boxliteignore"));
            }
        }
        io::copy(&mut file, &mut digest)?;
        output.bytes += size;
        output.files.push(SourceFile {
            path: path.to_owned(),
            size,
            mode: metadata.permissions().mode() & 0o777,
            sha256: format!("{:x}", digest.finalize()),
        });
    }
    Ok(())
}

pub(super) fn inventory(root: &Path, spec: &Value, d: &mut Diagnostics) -> Result<Source> {
    let mut source = Source::default();
    if let Some(dir) = spec["database"]["migrations"].as_str() {
        source.migrations = read_migrations(root, dir, d)?;
    }
    for service in spec["services"].as_array().into_iter().flatten() {
        if let Some(dir) = service["static"]
            .as_str()
            .filter(|dir| !root.join(dir).exists())
        {
            if spec["runtime"]["build"]
                .as_array()
                .is_some_and(|cmds| !cmds.is_empty())
            {
                d.warn(
                    "path_missing",
                    format!("static directory {dir} must be produced by runtime.build"),
                );
            } else {
                d.error(
                    "boxlite.toml",
                    "path_missing",
                    format!("static directory {dir} does not exist"),
                );
            }
        }
    }
    walk(root, &PathBuf::new(), &ignore_rules(root)?, &mut source, d)?;
    if source.bytes > 200 * 1024 * 1024 {
        d.error(
            "project",
            "upload_too_large",
            "source exceeds the 200 MB upload limit; exclude files in .boxliteignore",
        );
    } else if source.bytes > 50 * 1024 * 1024 {
        d.warn(
            "upload_large",
            "source exceeds 50 MB; consider excluding build output",
        );
    }
    let lockfiles: &[&str] = match spec["runtime"]["image"].as_str() {
        Some("node") if root.join("package.json").exists() => &[
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ],
        Some("python") if root.join("pyproject.toml").exists() => &[
            "uv.lock",
            "poetry.lock",
            "pdm.lock",
            "Pipfile.lock",
            "requirements.txt",
        ],
        _ => &[],
    };
    if !lockfiles.is_empty() && !lockfiles.iter().any(|name| root.join(name).exists()) {
        d.warn(
            "no_lockfile",
            "project has no dependency lockfile; builds will not be reproducible",
        );
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::app::project::manifest::parse;

    #[test]
    fn inventory_resolves_environment_and_uploads_only_included_source_and_ordered_sql() {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path();
        let toml = r#"
[app]
name = "shop"
[runtime]
image = "base"
[[service]]
name = "web"
command = "./web"
port = 3000
[database]
migrations = "schema"
[env.staging.runtime]
size = "large"
[env.staging.variables]
MARKET = "test"
"#;
        fs::write(dir.join("boxlite.toml"), toml).unwrap();
        fs::write(dir.join(".env"), "LOCAL=yes").unwrap();
        fs::write(dir.join("cache.bin"), "ignored").unwrap();
        fs::write(dir.join("keep.bin"), "keep").unwrap();
        fs::write(dir.join(".gitignore"), "*.bin\n").unwrap();
        fs::write(dir.join(".boxliteignore"), "!keep.bin\n").unwrap();
        fs::create_dir(dir.join("schema")).unwrap();
        fs::write(dir.join("schema/10000_second.sql"), "select 2;").unwrap();
        fs::write(dir.join("schema/0009_first.sql"), "select 1;").unwrap();
        let mut checks = Diagnostics::default();
        let spec = parse(toml, "staging", &mut checks).unwrap();
        assert_eq!(spec["environment"], "staging");
        assert_eq!(spec["runtime"]["size"], "large");
        assert_eq!(spec["services"][0]["health"], "/");
        assert_eq!(spec["variables"]["MARKET"], "test");
        let result = inventory(dir, &spec, &mut checks).unwrap();
        assert!(checks.errors.is_empty(), "{:?}", checks.errors);
        let paths: Vec<_> = result.files.iter().map(|v| v.path.as_str()).collect();
        assert!(paths.contains(&"keep.bin"));
        assert!(!paths.contains(&".env") && !paths.contains(&"cache.bin"));
        assert_eq!(result.migrations[0]["file"], "0009_first.sql");
        assert_eq!(result.migrations[1]["file"], "10000_second.sql");
        let checksum = format!("{:x}", Sha256::digest(b"select 1;"));
        assert_eq!(result.migrations[0]["sha256"], checksum);
        assert!(checks.warnings.iter().any(|w| w["rule"] == "secret_file"));
    }

    #[test]
    fn invalid_manifest_rejects_multiple_public_services_and_platform_variable_override() {
        let manifest = r#"
name = "orders"
[runtime]
image = "base"
[[service]]
name = "api"
command = "./server"
port = 8080
[[service]]
name = "static"
static = "assets/"
[variables]
PORT = 123
"#;
        let mut d = Diagnostics::default();
        parse(manifest, "main", &mut d);
        let rules: Vec<_> = d
            .errors
            .iter()
            .map(|e| e["rule"].as_str().unwrap())
            .collect();
        assert!(rules.contains(&"multiple_exposed_services"));
        assert!(rules.contains(&"reserved_variable"));
    }
}
