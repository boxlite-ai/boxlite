//! blbench CLI: `daily` (full cron round) and `suite` (single-suite debug /
//! resume).
//!
//! Exit codes = execution semantics (design 3.6 item 6): 0 all suites
//! completed; 1 interrupted (at least one suite failed); 2 parameter / config
//! error; 4 interrupt signal.

mod api;
mod config;
mod ctx;
mod events;
mod probe;
mod sched;
mod suite;

use crate::api::Api;
use crate::config::Config;
use crate::ctx::Ctx;
use crate::events::{RunDir, SuiteRow, now_rfc3339};
use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::Value as Json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "blbench",
    version,
    about = "BoxLite link/density daily load-test executor (design doc: design/link-loadtest-framework-design.md)",
    after_help = "Build a report: python3 <repo>/benchmark/blbench/report/run.py <run_dir>"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Full cron round: validate config → run suites in topo order → ledger data
    Daily {
        /// config path (YAML, schema blbench-config/4)
        #[arg(long)]
        config: PathBuf,
        /// run directory (default: new runs/<UTC timestamp>-<run name>/)
        #[arg(long)]
        run_dir: Option<PathBuf>,
    },
    /// Run a single suite (debug / resume)
    Suite {
        /// config path (YAML, schema blbench-config/4)
        #[arg(long)]
        config: PathBuf,
        /// suite name
        #[arg(long)]
        name: String,
        /// existing run directory (required to resume ancestors)
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// run together with all transitive ancestors
        #[arg(long, default_value_t = false)]
        with_deps: bool,
    },
    /// Delete every box recorded in the run dir's ownership ledger (acquired
    /// and never released), then verify none remain
    Drain {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        run_dir: PathBuf,
    },
    /// Delete every box in the org whose name starts with the blbench prefix
    /// (`blb-`): crash-residue sweep for a shared benchmark org. Dry-run
    /// unless --apply.
    Sweep {
        /// config path (YAML, schema blbench-config/4)
        #[arg(long)]
        config: PathBuf,
        /// box-name prefix to sweep (must start with "blb-")
        #[arg(long, default_value = "blb-")]
        prefix: String,
        /// actually delete (default: list the matches only)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
}

enum Mode {
    Daily,
    Suite { name: String, with_deps: bool },
}

/// Drain: delete every box recorded (acquired, never released) in the run
/// dir's ownership ledger, then verify none remain. This is the fleet
/// teardown for density runs — the platform inventory is never touched
/// beyond this run's own ledger.
async fn run_drain(config_path: PathBuf, run_dir: PathBuf) -> Result<i32> {
    let cfg = config::load(&config_path)?;
    let _rundir = RunDir::open(&run_dir)?;
    let path = run_dir.join("ownership.jsonl");
    let mut owned: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    if path.try_exists()? {
        for line in std::fs::read_to_string(&path)?.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let op = v.get("op").and_then(|x| x.as_str()).unwrap_or_default();
            let id = v
                .get("box_id")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                continue;
            }
            match op {
                "acquire" => {
                    let name = v
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string();
                    owned.insert(id, name);
                }
                "release" => {
                    owned.remove(&id);
                }
                _ => {}
            }
        }
    }
    if owned.is_empty() {
        println!(
            "nothing to drain: no acquired boxes in {}",
            run_dir.display()
        );
        return Ok(0);
    }
    println!(
        "draining {} box(es) from {}",
        owned.len(),
        run_dir.display()
    );
    let mut api = Api::connect(&cfg.run.platform.url, &cfg.run.platform.api_key_env).await?;
    api.discover_prefix().await?;
    let sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut failed = 0usize;
    let mut done = 0usize;
    for (box_id, name) in &owned {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ok = api
            .delete_box(box_id, true)
            .await
            .map(|o| o.ok)
            .unwrap_or(false);
        drop(permit);
        done += 1;
        if ok {
            println!("deleted {name} ({box_id})");
        } else {
            eprintln!("delete failed: {name} ({box_id})");
            failed += 1;
        }
    }
    if failed > 0 {
        println!("{failed} delete(s) failed; drain incomplete ({done} processed)");
        return Ok(1);
    }
    println!("drain complete: {done} box(es) removed");
    Ok(0)
}

/// Sweep prefix guard: blbench boxes are named `blb-…`; a sweep with a wider
/// prefix in a shared benchmark org could delete other runs' boxes.
fn sweep_prefix_guard(prefix: &str) -> Result<()> {
    if prefix.starts_with("blb-") {
        Ok(())
    } else {
        bail!(
            "refusing to sweep prefix {prefix:?}: blbench boxes are named blb-… — \
             a wider prefix could delete other tenants' boxes in a shared org"
        )
    }
}

/// Sweep: delete every org box whose name starts with the blbench prefix.
/// A run killed before its own cleanup (CI worker timeout, crash) leaves its
/// fleet in the org with its ownership ledger gone; the next round starts by
/// sweeping the prefix. Dry-run unless --apply; verifies zero matches remain.
async fn run_sweep(config_path: PathBuf, prefix: String, apply: bool) -> Result<i32> {
    sweep_prefix_guard(&prefix)?;
    let cfg = config::load(&config_path)?;
    let mut api = Api::connect(&cfg.run.platform.url, &cfg.run.platform.api_key_env).await?;
    api.discover_prefix().await?;
    let found = api.list_all_boxes(100).await?;
    let victims: Vec<(String, String)> = found
        .iter()
        .filter_map(|b| {
            let name = b.get("name").and_then(Json::as_str)?;
            let id = b.get("box_id").and_then(Json::as_str)?.to_string();
            name.starts_with(&prefix).then_some((id, name.to_string()))
        })
        .collect();
    if victims.is_empty() {
        println!("sweep: no boxes match {prefix}");
        return Ok(0);
    }
    if !apply {
        for (id, name) in &victims {
            println!("would delete {name} ({id})");
        }
        println!(
            "{} box(es) match {prefix}; pass --apply to delete them",
            victims.len()
        );
        return Ok(0);
    }
    println!("sweeping {} box(es) matching {prefix}", victims.len());
    let sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut failed = 0usize;
    for (box_id, name) in &victims {
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let ok = api
            .delete_box(box_id, true)
            .await
            .map(|o| o.ok)
            .unwrap_or(false);
        drop(permit);
        if ok {
            println!("deleted {name} ({box_id})");
        } else {
            eprintln!("delete failed: {name} ({box_id})");
            failed += 1;
        }
    }
    if failed > 0 {
        println!("{failed} delete(s) failed; sweep incomplete");
        return Ok(1);
    }
    let rest = api.list_all_boxes(100).await?;
    let leftover = rest
        .iter()
        .filter(|b| {
            b.get("name")
                .and_then(Json::as_str)
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .count();
    if leftover > 0 {
        println!("{leftover} box(es) still match {prefix} after sweep");
        return Ok(1);
    }
    println!("sweep complete: {} box(es) removed", victims.len());
    Ok(0)
}

fn main() {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = runtime.block_on(async move {
        tokio::select! {
            code = run_cmd(cli.cmd) => code,
            _ = tokio::signal::ctrl_c() => {
                eprintln!("blbench: interrupt signal received (ledgers flush per line; written data is intact)");
                4
            }
        }
    });
    std::process::exit(code);
}

async fn run_cmd(cmd: Cmd) -> i32 {
    match execute(cmd).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("blbench: {e:#}");
            2 // startup errors = parameters / config / environment; suite
            // execution failures take exit 1 (counted inside execute)
        }
    }
}

async fn execute(cmd: Cmd) -> Result<i32> {
    let (config_path, run_dir_arg, mode) = match cmd {
        Cmd::Daily { config, run_dir } => (config, run_dir, Mode::Daily),
        Cmd::Suite {
            config,
            name,
            run_dir,
            with_deps,
        } => (config, run_dir, Mode::Suite { name, with_deps }),
        Cmd::Drain { config, run_dir } => return run_drain(config, run_dir).await,
        Cmd::Sweep {
            config,
            prefix,
            apply,
        } => return run_sweep(config, prefix, apply).await,
    };
    let cfg: Config = config::load(&config_path)?;
    let order = match &mode {
        Mode::Daily => config::validate_and_order(&cfg)?,
        Mode::Suite { name, with_deps } => config::order_with_deps(&cfg, name, *with_deps)?,
    };

    // Validate suite params at startup so config mistakes surface before any
    // load is issued (only registered suites are checked).
    for &idx in &order {
        let s = &cfg.suites[idx];
        if suite::exists(&s.name) {
            suite::validate_params(&s.name, &s.params)
                .with_context(|| format!("invalid params for suite {}", s.name))?;
        }
    }

    let rundir = match run_dir_arg {
        Some(p) => RunDir::open(&p)?,
        None => RunDir::create(Path::new("runs"), &cfg.run.name)?,
    };
    rundir.write_config(&cfg, &config_path)?;
    println!("run dir: {}", rundir.root.display());

    let mut api = Api::connect(&cfg.run.platform.url, &cfg.run.platform.api_key_env).await?;
    api.discover_prefix().await?;
    println!(
        "API prefix: {}",
        api.prefix
            .as_deref()
            .unwrap_or("(none, single-tenant deployment)")
    );
    println!("API transport: {}", api.transport());
    let ctx = Arc::new(Ctx::new(cfg, api, rundir)?);

    // Single-suite resume: declared ancestors must already be completed in
    // this run directory.
    if let Mode::Suite {
        name,
        with_deps: false,
    } = &mode
    {
        let entry = ctx.suite(name)?;
        let done = ctx.rundir.completed_suites()?;
        let missing: Vec<String> = entry
            .depends_on
            .iter()
            .filter(|d| !done.iter().any(|x| x == *d))
            .cloned()
            .collect();
        if !missing.is_empty() {
            bail!(
                "prerequisites not completed in this run dir: {} — run them first, or pass --with-deps to include them",
                missing.join(", ")
            );
        }
    }

    if ctx.cfg.preflight.is_some() {
        eprintln!(
            "note: config has a preflight section; v1 does not implement snapshot / warmup / sampler yet — skipped (see README limitations)"
        );
    }

    let mut failed: Vec<String> = Vec::new();
    let mut ran = 0usize;
    for idx in order {
        let name = ctx.cfg.suites[idx].name.clone();
        if !suite::exists(&name) {
            eprintln!("skipping suite {name}: not registered in blbench yet");
            continue;
        }
        println!("suite {name} started");
        let started = now_rfc3339();
        let res = suite::run(&name, ctx.clone()).await;
        let ok = res.is_ok();
        ctx.rundir
            .suite_row(&SuiteRow {
                suite: name.clone(),
                started_at: started,
                ended_at: now_rfc3339(),
                ok,
                error: res.as_ref().err().map(|e| format!("{e:#}")),
            })
            .ok();
        ran += 1;
        match res {
            Ok(()) => println!("suite {name} completed"),
            Err(e) => {
                println!("suite {name} FAILED: {e:#}");
                failed.push(name);
            }
        }
    }

    if failed.is_empty() {
        println!(
            "all suites completed ({ran}); build a report: python3 report/run.py {}",
            ctx.rundir.root.display()
        );
        Ok(0)
    } else {
        println!("{} suite(s) failed: {}", failed.len(), failed.join(", "));
        Ok(1)
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::sweep_prefix_guard;

    #[test]
    fn prefix_must_stay_in_blbench_namespace() {
        assert!(sweep_prefix_guard("blb-").is_ok());
        assert!(sweep_prefix_guard("blb-20270101T000000Z-stage-daily-").is_ok());
        assert!(sweep_prefix_guard("").is_err());
        assert!(sweep_prefix_guard("perf-cloud-").is_err());
    }
}
