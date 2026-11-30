//! Local App projects, source uploads and deployment plans.
mod checkout;
mod manifest;
mod source;
mod stream;

use super::{Context, detailed_failure, failure, send};
use anyhow::{Context as _, Result};
use clap::{Args, Subcommand};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, IsTerminal, Read, Write},
    path::Path,
};

use manifest::Diagnostics;
use source::Source;
pub(super) use stream::{events, follow};

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Link this directory to a hosted App and initialize its manifest.
    Init {
        name: Option<String>,
        /// Create the hosted App before linking this project.
        #[arg(long, conflicts_with = "pull")]
        create: bool,
        /// Fetch the published manifest and back up the local one.
        #[arg(long, conflicts_with = "no_agents_md")]
        pull: bool,
        /// Retrieve a particular published spec with --pull.
        #[arg(long, requires = "pull")]
        spec_version: Option<u64>,
        /// Leave AGENTS.md untouched during project setup.
        #[arg(long)]
        no_agents_md: bool,
    },
    /// Validate the manifest, referenced files and migrations.
    Check {
        #[arg(long)]
        online: bool,
    },
    /// Preview config and source changes against the selected environment.
    Plan {
        #[arg(long, conflicts_with = "request")]
        force: bool,
        #[arg(long)]
        request: Option<String>,
    },
    /// Apply configuration and resource changes without publishing source.
    Apply(Apply),
    /// Upload, build and publish the current project.
    Deploy(Deploy),
    /// Queue a prepared deployment request from JSON on disk or stdin.
    Submit {
        file: String,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// Manage content-addressed source uploads.
    Upload {
        #[command(subcommand)]
        command: Upload,
    },
    /// Retrieve an environment's manifest, keeping the previous file in boxlite.toml.bak.
    Pull {
        #[arg(long)]
        spec_version: Option<u64>,
    },
    /// Download a deployment's source into a linked project directory.
    Clone {
        app: Option<String>,
        #[arg(long)]
        deployment: Option<u64>,
    },
}
#[derive(Debug, Args, Default)]
pub struct Apply {
    /// Publish changes even when the platform has a newer spec version.
    #[arg(long)]
    force: bool,
    /// Describe this change in the deployment history.
    #[arg(short, long)]
    message: Option<String>,
    /// Reuse a request key when submitting the same deployment again.
    #[arg(long)]
    idempotency_key: Option<String>,
}
#[derive(Debug, Args, Default)]
pub struct Deploy {
    #[command(flatten)]
    apply: Apply,
    /// Validate this project without publishing it.
    #[arg(long, conflicts_with_all = ["plan", "dry_run", "config_only", "request", "snapshot", "base_version", "detach", "force", "message", "idempotency_key"])]
    check: bool,
    /// Include platform checks when validating with --check.
    #[arg(long, requires = "check")]
    online: bool,
    /// Show configuration changes and the source upload estimate.
    #[arg(long, conflicts_with_all = ["dry_run", "config_only", "snapshot", "base_version", "detach", "message", "idempotency_key"])]
    plan: bool,
    /// Submit prepared REST JSON from a file or stdin (-), or plan it with --plan.
    #[arg(long, conflicts_with_all = ["dry_run", "config_only", "snapshot", "base_version", "force", "message"])]
    request: Option<String>,
    /// Compare the local project with the environment without deploying.
    #[arg(long,conflicts_with_all=["snapshot","base_version","idempotency_key","detach"])]
    dry_run: bool,
    /// Provision the manifest's resources without uploading code.
    #[arg(long, conflicts_with = "snapshot")]
    config_only: bool,
    /// Use an existing source snapshot instead of uploading files.
    #[arg(long)]
    snapshot: Option<String>,
    /// Specify the spec version this deployment was based on.
    #[arg(long)]
    base_version: Option<u64>,
    /// Return as soon as the deployment is queued.
    #[arg(long)]
    detach: bool,
    /// Show build and service log lines while following the deployment.
    #[arg(short, long)]
    verbose: bool,
}
impl Deploy {
    pub(super) fn local_only(&self) -> bool {
        self.check && !self.online
    }
}
#[derive(Debug, Subcommand)]
pub enum Upload {
    /// Discover the files missing from the platform.
    Start {
        #[arg(long)]
        manifest: Option<String>,
    },
    /// Send a file identified by a SHA-256 from upload start.
    Put {
        id: String,
        sha256: String,
        file: String,
    },
    /// Finish an upload and create a reusable snapshot.
    Complete { id: String },
}

fn invalid(errors: &[Value], warnings: &[Value]) -> anyhow::Error {
    let first = errors.first().cloned().unwrap_or_default();
    let file = first["file"].as_str().unwrap_or("boxlite.toml");
    let rule = first["rule"].as_str().unwrap_or("invalid_manifest");
    let message = first["message"].as_str().unwrap_or("invalid project");
    detailed_failure(
        json!({"code":"invalid_manifest","message":format!("{} project error(s): {file}: {message} ({rule})",errors.len()),
        "next":"fix the reported errors, then run boxlite app check","errors":errors,"warnings":warnings}),
    )
}

fn read_manifest(dir: &Path, env: &str, d: &mut Diagnostics) -> Result<Option<Value>> {
    match fs::read_to_string(dir.join("boxlite.toml")) {
        Ok(text) => Ok(manifest::parse(&text, env, d)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            d.error(
                "boxlite.toml",
                "missing_manifest",
                "boxlite.toml not found; run boxlite app init",
            );
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}
pub(super) fn manifest(env: &str) -> Result<Value> {
    let mut diagnostics = Diagnostics::default();
    let spec = read_manifest(Path::new("."), env, &mut diagnostics)?;
    if !diagnostics.errors.is_empty() {
        return Err(invalid(&diagnostics.errors, &diagnostics.warnings));
    }
    spec.context("empty App manifest")
}
struct Project {
    spec: Value,
    source: Source,
    warnings: Vec<Value>,
}
impl Project {
    fn read(ctx: &Context<'_>) -> Result<Self> {
        let dir = Path::new(".");
        let mut d = Diagnostics::default();
        let spec = read_manifest(dir, &ctx.env, &mut d)?;
        let mut source = Source::default();
        if let Some(spec) = &spec
            && d.errors.is_empty()
        {
            source = source::inventory(dir, spec, &mut d)?;
        }
        if !d.errors.is_empty() {
            return Err(invalid(&d.errors, &d.warnings));
        }
        Ok(Self {
            spec: spec.context("empty App manifest")?,
            source,
            warnings: d.warnings,
        })
    }
    fn plan(&self, ctx: &Context<'_>, force: bool) -> Value {
        let mut body = json!({"manifest":self.spec,"base_version":base_version(ctx),"migrations":self.source.migrations,"upload":{
            "files":self.source.files.len(),"bytes":self.source.bytes,"warnings":self.warnings.iter().filter_map(|w|w["message"].as_str()).collect::<Vec<_>>() }});
        if force {
            body["force"] = json!(true);
        }
        body
    }
}
fn base_version(ctx: &Context<'_>) -> u64 {
    ctx.link.as_ref().map_or(0, |link| {
        if ctx.env == link.env {
            link.base_version
        } else {
            *link.base_versions.get(&ctx.env).unwrap_or(&0)
        }
    })
}

async fn env_request(ctx: &Context<'_>, method: Method, path: &[&str]) -> Result<RequestBuilder> {
    let mut segments = vec!["apps", ctx.app()?, "envs", &ctx.env];
    segments.extend_from_slice(path);
    ctx.api().await?.request(method, &segments)
}

async fn response(builder: RequestBuilder) -> Result<Value> {
    Ok(send(builder).await?.json().await?)
}

fn input(file: &str) -> Result<Vec<u8>> {
    if file == "-" {
        let mut bytes = Vec::new();
        io::stdin().read_to_end(&mut bytes)?;
        Ok(bytes)
    } else {
        fs::read(file).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                failure(
                    "not_found",
                    format!("no such file: {file}"),
                    "supply an existing file or - for stdin",
                )
            } else {
                e.into()
            }
        })
    }
}
fn json_input(file: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&input(file)?).context("expected JSON in the request file")?)
}

async fn upload_call(ctx: &Context<'_>, method: Method, tail: &[&str]) -> Result<RequestBuilder> {
    let mut path = vec!["apps", ctx.app()?, "uploads"];
    path.extend_from_slice(tail);
    ctx.api().await?.request(method, &path)
}

async fn start(ctx: &Context<'_>, files: Value) -> Result<Value> {
    anyhow::ensure!(
        files.is_array(),
        "upload manifest must contain an array of files"
    );
    response(
        upload_call(ctx, Method::POST, &[])
            .await?
            .json(&json!({"manifest":files})),
    )
    .await
}

async fn put(ctx: &Context<'_>, id: &str, digest: &str, bytes: Vec<u8>) -> Result<Value> {
    anyhow::ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "expected a SHA-256 from upload start"
    );
    response(
        upload_call(ctx, Method::PUT, &[id, "files", digest])
            .await?
            .header("content-type", "application/octet-stream")
            .body(bytes),
    )
    .await
}

async fn complete(ctx: &Context<'_>, id: &str) -> Result<Value> {
    response(
        upload_call(ctx, Method::POST, &[id, "complete"])
            .await?
            .json(&json!({})),
    )
    .await
}

async fn snapshot(ctx: &Context<'_>, project: &Project) -> Result<String> {
    let started = start(ctx, json!(project.source.files)).await?;
    let id = started["upload_id"]
        .as_str()
        .context("platform did not return an upload ID")?;
    let files: HashMap<_, _> = project
        .source
        .files
        .iter()
        .map(|f| (&*f.sha256, &*f.path))
        .collect();
    let missing = started["missing"]
        .as_array()
        .context("upload response is missing the digest list")?;
    for digest in missing {
        let digest = digest.as_str().context("invalid upload digest")?;
        let path = files
            .get(digest)
            .context("platform requested a file outside this upload")?;
        put(ctx, id, digest, fs::read(path)?).await?;
    }
    complete(ctx, id).await?["snapshot_id"]
        .as_str()
        .map(str::to_owned)
        .context("platform did not return a source snapshot")
}

async fn compare(ctx: &Context<'_>, project: &Project) -> Result<Value> {
    let reply = start(ctx, json!(project.source.files)).await?;
    let missing: HashSet<_> = reply["missing"]
        .as_array()
        .context("missing upload digest list")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut distinct = HashSet::new();
    let mut count = 0;
    let mut bytes = 0;
    for f in &project.source.files {
        if missing.contains(f.sha256.as_str()) {
            count += 1;
            if distinct.insert(&f.sha256) {
                bytes += f.size;
            }
        }
    }
    Ok(
        json!({"files":project.source.files.len(),"bytes":project.source.bytes,"new_files":count,"new_bytes":bytes}),
    )
}
async fn plan(ctx: &Context<'_>, project: &Project, force: bool) -> Result<Value> {
    let mut plan = response(
        env_request(ctx, Method::POST, &["plan"])
            .await?
            .json(&project.plan(ctx, force)),
    )
    .await?;
    let mut warnings = project.warnings.clone();
    warnings.extend(plan["warnings"].as_array().into_iter().flatten().cloned());
    if let Some(errors) = plan["errors"]
        .as_array()
        .filter(|errors| !errors.is_empty())
    {
        return Err(invalid(errors, &warnings));
    }
    if !force && plan["stale"] == true {
        return Err(detailed_failure(
            json!({"code":"stale_base","message":"the environment changed after this project was linked",
        "next":"run boxlite app pull to merge the online changes before deploying","base_version":base_version(ctx),"latest_version":plan["latest_version"],"changes":plan["changes"]}),
        ));
    }
    plan["warnings"] = json!(warnings);
    plan["app"] = json!(ctx.app()?);
    plan["environment"] = json!(ctx.env);
    plan["base_version"] = json!(base_version(ctx));
    Ok(plan)
}
async fn queue(ctx: &Context<'_>, body: &Value, key: Option<String>) -> Result<Value> {
    let key = key.unwrap_or_else(|| ulid::Ulid::new().to_string());
    response(
        env_request(ctx, Method::POST, &["deployments"])
            .await?
            .header("idempotency-key", key)
            .json(body),
    )
    .await
}
fn confirm(ctx: &Context<'_>) -> Result<bool> {
    if ctx.yes {
        return Ok(true);
    }
    if ctx.json || !io::stdin().is_terminal() {
        return Err(failure(
            "confirmation_required",
            "applying configuration needs confirmation",
            "rerun the same command with --yes",
        ));
    }
    eprint!("Apply configuration to {}/{}? [y/N] ", ctx.app()?, ctx.env);
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
async fn deploy(ctx: &Context<'_>, opts: Deploy) -> Result<()> {
    let project = Project::read(ctx)?;
    if opts.dry_run {
        let mut result = plan(ctx, &project, opts.apply.force).await?;
        result["dry_run"] = json!(true);
        if !opts.config_only {
            result["upload"] = compare(ctx, &project).await?;
        }
        return ctx.print(&result);
    }
    let version = opts.base_version.unwrap_or_else(|| base_version(ctx));
    let mut body = json!({"manifest":project.spec,"migrations":project.source.migrations,"base_version":version});
    if opts.config_only {
        let plan = plan(ctx, &project, opts.apply.force).await?;
        let changes: Vec<_> = plan["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["kind"] != "online_only")
            .collect();
        if changes.is_empty() {
            return ctx.print(&json!({"applied":false,"changes":[]}));
        }
        if !confirm(ctx)? {
            return Ok(());
        }
        body["kind"] = json!("apply");
        let mut paths = Vec::new();
        for change in changes {
            if let Some(root) = change["path"].as_str().and_then(|p| p.split('.').next())
                && !paths.contains(&root)
            {
                paths.push(root);
            }
        }
        body["message"] = json!(format!("Apply {}", paths.join(", ")));
    } else {
        body["kind"] = json!("deploy");
        body["snapshot_id"] = json!(match opts.snapshot {
            Some(id) => id,
            None => snapshot(ctx, &project).await?,
        });
    }
    if let Some(m) = opts.apply.message {
        body["message"] = json!(m);
    }
    if opts.apply.force {
        body["force"] = json!(true);
    }
    let queued = queue(ctx, &body, opts.apply.idempotency_key).await?;
    if opts.detach {
        return ctx.print(&queued);
    }
    let number = queued["number"]
        .as_u64()
        .context("platform did not return a deployment number")?;
    if !ctx.json {
        println!("Deployment #{number} started");
    }
    if let Some(mut finished) = follow(ctx, number, opts.verbose).await? {
        if opts.config_only {
            finished["applied"] = json!(true);
            finished["serving"] = if finished["status"] == "live" {
                match response(env_request(ctx, Method::GET, &[]).await?).await {
                    Ok(env) => json!(!env["live_deployment"]["release"].is_null()),
                    Err(_) => Value::Null,
                }
            } else {
                Value::Null
            };
        } else {
            if finished["status"] == "live" && finished["build_warnings"].is_null() {
                let n = number.to_string();
                if let Ok(details) =
                    response(env_request(ctx, Method::GET, &["deployments", &n]).await?).await
                {
                    finished["build_warnings"] = details["build_warnings"].clone();
                }
            }
            if finished["build_warnings"].is_null() {
                finished["build_warnings"] = json!([]);
            }
        }
        ctx.print(&finished)?;
    }
    Ok(())
}

pub async fn execute(cmd: ProjectCommand, ctx: &Context<'_>) -> Result<()> {
    let cmd = match cmd {
        ProjectCommand::Deploy(opts) if opts.check => ProjectCommand::Check {
            online: opts.online,
        },
        ProjectCommand::Deploy(opts) if opts.plan => ProjectCommand::Plan {
            force: opts.apply.force,
            request: opts.request,
        },
        ProjectCommand::Deploy(Deploy {
            request: Some(file),
            apply,
            ..
        }) => ProjectCommand::Submit {
            file,
            idempotency_key: apply.idempotency_key,
        },
        other => other,
    };
    match cmd {
        ProjectCommand::Init {
            name,
            create,
            pull,
            spec_version,
            no_agents_md,
        } => {
            if pull {
                checkout::pull(ctx, name.as_deref(), spec_version).await
            } else {
                checkout::init(ctx, name.as_deref(), create, !no_agents_md).await
            }
        }
        ProjectCommand::Pull { spec_version } => checkout::pull(ctx, None, spec_version).await,
        ProjectCommand::Clone { app, deployment } => {
            checkout::clone(ctx, app.as_deref(), deployment).await
        }
        ProjectCommand::Check { online } => {
            let checked = Project::read(ctx)?;
            let mut warnings = checked.warnings.clone();
            if online {
                let plan = response(
                    env_request(ctx, Method::POST, &["plan"])
                        .await?
                        .json(&checked.plan(ctx, false)),
                )
                .await?;
                warnings.extend(plan["warnings"].as_array().into_iter().flatten().cloned());
                if let Some(errors) = plan["errors"].as_array().filter(|v| !v.is_empty()) {
                    return Err(invalid(errors, &warnings));
                }
            }
            ctx.print(&json!({"ok":true,"errors":[],"warnings":warnings}))
        }
        ProjectCommand::Plan { force, request } => {
            if let Some(file) = request {
                let body = json_input(&file)?;
                anyhow::ensure!(
                    body.get("manifest").is_some(),
                    "a plan request must contain a manifest"
                );
                return ctx.print(
                    &response(env_request(ctx, Method::POST, &["plan"]).await?.json(&body)).await?,
                );
            }
            let project = Project::read(ctx)?;
            let mut plan = plan(ctx, &project, force).await?;
            plan["code"] = compare(ctx, &project).await?;
            plan["upload"] =
                json!({"files":project.source.files.len(),"bytes":project.source.bytes});
            ctx.print(&plan)
        }
        ProjectCommand::Apply(apply) => {
            deploy(
                ctx,
                Deploy {
                    apply,
                    config_only: true,
                    ..Default::default()
                },
            )
            .await
        }
        ProjectCommand::Deploy(opts) => deploy(ctx, opts).await,
        ProjectCommand::Submit {
            file,
            idempotency_key,
        } => {
            let body = json_input(&file)?;
            anyhow::ensure!(
                matches!(body["kind"].as_str(), Some("deploy" | "apply"))
                    && body.get("manifest").is_some(),
                "provide a deploy or apply request with its manifest"
            );
            if body["kind"] == "apply" && !confirm(ctx)? {
                return Ok(());
            }
            ctx.print(&queue(ctx, &body, idempotency_key).await?)
        }
        ProjectCommand::Upload { command } => {
            let result = match command {
                Upload::Start { manifest } => {
                    let files = match manifest {
                        Some(file) => json_input(&file)?,
                        None => json!(Project::read(ctx)?.source.files),
                    };
                    start(ctx, files).await?
                }
                Upload::Put { id, sha256, file } => put(ctx, &id, &sha256, input(&file)?).await?,
                Upload::Complete { id } => complete(ctx, &id).await?,
            };
            ctx.print(&result)
        }
    }
}
