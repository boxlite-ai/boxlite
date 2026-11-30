//! Initialize linked projects and recover local state from a hosted deployment.

use super::super::{Link, failure, send};
use super::{Context, response};
use anyhow::{Context as _, Result, ensure};
use flate2::read::GzDecoder;
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Seek, Write},
    path::{Component, Path},
};

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}
pub(super) fn write_link(directory: &Path, link: &Link) -> Result<()> {
    let config = directory.join(".boxlite");
    fs::create_dir_all(&config)?;
    let mut data = serde_json::to_vec_pretty(link)?;
    data.push(b'\n');
    write_atomic(&config.join("link.json"), &data)
}
fn file_text(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
async fn app_info(ctx: &Context<'_>, name: &str) -> Result<Value> {
    let api = ctx.api().await?;
    let app = if name == "deleted" {
        let view = response(
            api.request(Method::GET, &["apps", name, "view"])?
                .query(&[("env", "main")]),
        )
        .await?;
        view["appId"]
            .as_str()
            .context("the platform returned no App ID")?
            .to_owned()
    } else {
        name.to_owned()
    };
    response(api.request(Method::GET, &["apps", &app])?).await
}
pub(super) async fn init(
    ctx: &Context<'_>,
    name: Option<&str>,
    create: bool,
    agents: bool,
) -> Result<()> {
    let requested = ctx.target(name)?;
    if create {
        response(
            ctx.api()
                .await?
                .request(Method::POST, &["apps"])?
                .json(&json!({"name":requested})),
        )
        .await?;
    }
    let info = app_info(ctx, requested).await?;
    let name = info["name"].as_str().unwrap_or(requested);
    let env_info = info["envs"]
        .as_array()
        .and_then(|envs| envs.iter().find(|env| env["name"] == ctx.env));
    let base = env_info
        .and_then(|e| {
            e["spec_version"]
                .as_u64()
                .or_else(|| e["latest_deployment"]["spec_version"].as_u64())
        })
        .unwrap_or(0);
    let api_url = ctx.api().await?.base.to_string();
    let mut created = Vec::new();
    let mut unchanged = Vec::new();
    let path = Path::new("boxlite.toml");
    if path.try_exists()? {
        unchanged.push("boxlite.toml");
    } else {
        let quoted = toml::Value::String(name.to_string()).to_string();
        let mut text = format!(
            "# Hosted App project\n[app]\nname = {quoted}\n\n[runtime]\nimage = \"node\"\nsize = \"small\"\nbuild = []\n\n[[service]]\nname = \"web\"\ncommand = \"npm start\"\nport = 3000\nhealth = \"/\"\n"
        );
        let providers = info["sign_in_providers"]
            .as_array()
            .map(|p| {
                p.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| vec!["github".to_string()]);
        if !providers.is_empty() {
            text.push_str(&format!(
                "\n[auth]\nproviders = {}\n",
                toml::Value::try_from(providers)?
            ));
        }
        fs::write(path, text)?;
        created.push("boxlite.toml".to_string());
    }
    if ctx.link.is_some() {
        unchanged.push(".boxlite/link.json");
    } else {
        write_link(
            Path::new("."),
            &Link {
                app: name.into(),
                env: ctx.env.clone(),
                api_url: api_url.clone(),
                base_version: base,
                ..Default::default()
            },
        )?;
        created.push(".boxlite/link.json".to_string());
    }
    let ignore = Path::new(".gitignore");
    let before = file_text(ignore)?;
    let mut text = before.clone().unwrap_or_default();
    let mut extra = Vec::new();
    for line in [".boxlite/", ".env.local"] {
        if !text.lines().any(|s| s.trim() == line) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
            extra.push(line);
        }
    }
    if extra.is_empty() {
        unchanged.push(".gitignore");
    } else {
        fs::write(ignore, text)?;
        created.push(if before.is_some() {
            format!(".gitignore (+{})", extra.join(", "))
        } else {
            ".gitignore".to_string()
        });
    }
    if agents {
        let path = Path::new("AGENTS.md");
        let before = file_text(path)?;
        let text = before.as_deref().unwrap_or("");
        const START: &str = "<!-- BOXLITE:START -->";
        const END: &str = "<!-- BOXLITE:END -->";
        let block = format!(
            "{START}\n## Hosted App {name}\n\nRun `boxlite app deploy --check` to validate the project and `boxlite app deploy --dry-run` to preview changes. Publish with `boxlite app deploy`. Services listen on `$PORT`. Use `boxlite app deploy --help` for deployment options.\n{END}"
        );
        let after = if let Some((prefix, block_and_suffix)) = text.split_once(START)
            && let Some((_, suffix)) = block_and_suffix.split_once(END)
        {
            format!("{prefix}{block}{suffix}")
        } else if text.trim().is_empty() {
            format!("# AGENTS.md\n\n{block}\n")
        } else {
            format!("{}\n\n{block}\n", text.trim_end())
        };
        if text == after {
            unchanged.push("AGENTS.md");
        } else {
            fs::write(path, after)?;
            created.push(
                if before.is_some() {
                    "AGENTS.md (BoxLite block)"
                } else {
                    "AGENTS.md"
                }
                .to_string(),
            );
        }
    }
    ctx.print(&json!({"app":name,"env":ctx.env,"base_version":base,"api_url":api_url,"created":created,"unchanged":unchanged}))
}

fn select(object: &Value, fields: &[&str]) -> Value {
    let entries = fields
        .iter()
        .filter_map(|&f| {
            object
                .get(f)
                .filter(|v| !v.is_null())
                .map(|v| (f.to_owned(), v.clone()))
        })
        .collect();
    Value::Object(entries)
}
fn spec_toml(spec: &Value) -> Result<String> {
    let mut doc = json!({"app":{"name":spec.get("app").or_else(||spec.get("name")).context("spec has no App name")?},
        "runtime":select(&spec["runtime"],&["image","size","build","output"]),
        "access":spec["access"].as_str().unwrap_or("private")});
    for (src, out, fields) in [
        (
            "services",
            "service",
            &["name", "command", "port", "health", "static"][..],
        ),
        ("schedules", "schedule", &["name", "cron", "target"][..]),
        (
            "volumes",
            "volume",
            &["name", "mount", "mode", "from", "path"][..],
        ),
    ] {
        if let Some(list) = spec[src].as_array().filter(|a| !a.is_empty()) {
            let values: Vec<_> = list
                .iter()
                .map(|item| {
                    let mut v = select(item, fields);
                    if src == "services" && v["port"] == true {
                        v["port"] = json!(3000);
                    }
                    v
                })
                .collect();
            doc[out] = json!(values);
        }
    }
    if spec["database"].is_object() {
        doc["database"] =
            json!({"migrations":spec["database"]["migrations"].as_str().unwrap_or("migrations/")});
    }
    if spec["auth"].is_object() {
        doc["auth"] = select(&spec["auth"], &["providers", "protect"]);
    }
    if spec["domains"]["custom"]
        .as_array()
        .is_some_and(|v| !v.is_empty())
    {
        doc["domains"] = select(&spec["domains"], &["custom"]);
    }
    for key in ["public_paths", "variables", "secrets"] {
        if spec[key].as_array().is_some_and(|v| !v.is_empty())
            || spec[key].as_object().is_some_and(|v| !v.is_empty())
        {
            doc[key] = spec[key].clone();
        }
    }
    Ok(toml::to_string_pretty(&doc)?)
}
pub(super) async fn pull(
    ctx: &Context<'_>,
    target: Option<&str>,
    version: Option<u64>,
) -> Result<()> {
    let name = ctx.target(target)?;
    let builder = ctx
        .api()
        .await?
        .request(Method::GET, &["apps", name, "envs", &ctx.env, "spec"])?;
    let spec = response(if let Some(v) = version {
        builder.query(&[("version", v)])
    } else {
        builder
    })
    .await?;
    let text = spec_toml(&spec)?;
    let path = Path::new("boxlite.toml");
    let backup = if path.try_exists()? {
        fs::copy(path, "boxlite.toml.bak")?;
        Some("boxlite.toml.bak")
    } else {
        None
    };
    write_atomic(path, text.as_bytes())?;
    if let Some(version) = spec["version"].as_u64() {
        write_link(
            Path::new("."),
            &Link {
                app: name.to_owned(),
                env: ctx.env.clone(),
                api_url: ctx.api().await?.base.to_string(),
                base_version: version,
                ..Default::default()
            },
        )?;
    }
    ctx.print(&json!({"file":"boxlite.toml","version":spec["version"],"backup":backup}))
}
pub(super) async fn clone(
    ctx: &Context<'_>,
    name: Option<&str>,
    deployment: Option<u64>,
) -> Result<()> {
    let name = ctx.target(name)?;
    ensure!(
        Path::new(name).components().count() == 1
            && matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            )
            && !name.contains('/'),
        "clone requires a single App name or ID"
    );
    let api = ctx.api().await?;
    let path = ["apps", name, "envs", &ctx.env];
    let env = response(api.request(Method::GET, &path)?).await?;
    let mut deps = path.to_vec();
    deps.push("deployments");
    let number = match deployment {
        Some(n) => n,
        None => {
            let deployments =
                response(api.request(Method::GET, &deps)?.query(&[("limit", 100)])).await?;
            let live = env["live_deployment"]["release"]
                .as_u64()
                .or_else(|| env["live_deployment"]["number"].as_u64());
            deployments
                .as_array()
                .into_iter()
                .flatten()
                .filter(|d| d["kind"] == "deploy" && d["snapshot_id"].is_string())
                .max_by_key(|d| {
                    (
                        live.is_some() && live == d["number"].as_u64(),
                        matches!(
                            d["status"].as_str(),
                            Some("live" | "superseded" | "rolled_back")
                        ),
                        d["number"].as_u64(),
                    )
                })
                .and_then(|d| d["number"].as_u64())
                .ok_or_else(|| {
                    failure(
                        "not_found",
                        "no deployed source to clone",
                        "initialize a new project with boxlite app init",
                    )
                })?
        }
    };
    let destination = std::env::current_dir()?.join(name);
    if destination.exists()
        && (!destination.is_dir() || fs::read_dir(&destination)?.next().is_some())
    {
        return Err(failure(
            "exists",
            format!("{} already exists and is not empty", destination.display()),
            "clone into an empty directory",
        ));
    }
    let temp = tempfile::tempdir_in(".")?;
    let n = number.to_string();
    deps.push(&n);
    let mut source = deps.clone();
    source.push("source");
    let mut body = send(
        api.request(Method::GET, &source)?
            .header("accept", "application/gzip"),
    )
    .await?;
    let mut archive = tempfile::tempfile()?;
    while let Some(bytes) = body.chunk().await? {
        archive.write_all(&bytes)?;
    }
    archive.rewind()?;
    tar::Archive::new(GzDecoder::new(archive)).unpack(temp.path())?;
    let deployment = response(api.request(Method::GET, &deps)?).await?;
    let link = Link {
        app: name.to_string(),
        env: ctx.env.clone(),
        api_url: api.base.to_string(),
        base_version: deployment["spec_version"].as_u64().unwrap_or(0),
        ..Default::default()
    };
    write_link(temp.path(), &link)?;
    fs::rename(temp.path(), &destination)?;
    ctx.print(&json!({"app":name,"env":ctx.env,"deployment":number,"dir":destination}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pulled_manifest_uses_only_editable_fields_and_preserves_static_and_worker_services() {
        let spec = json!({"app":"shop","version":3,"access":"public","runtime":{"image":"node","output":null,"build":[]},
            "services":[{"name":"web","static":"dist/","assigned":443},{"name":"worker","command":"run jobs"}],
            "database":{"applied":["0001_first.sql"],"migrations":"schema/"},
            "domains":{"builtin":"generated","custom":["shop.example.org"]},"public_paths":["/checkout/*"]});
        let text = spec_toml(&spec).unwrap();
        assert!(
            !text.contains("assigned") && !text.contains("applied") && !text.contains("builtin")
        );
        let mut d = super::super::Diagnostics::default();
        let parsed = super::super::manifest::parse(&text, "main", &mut d).unwrap();
        assert!(d.errors.is_empty(), "{:?}", d.errors);
        assert_eq!(parsed["services"][0]["static"], "dist/");
        assert_eq!(parsed["services"][1]["command"], "run jobs");
        assert_eq!(parsed["database"]["migrations"], "schema/");
    }
}
