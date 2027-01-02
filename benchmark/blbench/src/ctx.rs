//! Shared per-run context: config + API client + run-directory ledgers.

use crate::api::Api;
use crate::config::Config;
use crate::events::RunDir;
use anyhow::{Context as _, Result};
use chrono::Utc;
use std::sync::Arc;

pub struct Ctx {
    pub cfg: Config,
    pub api: Api,
    pub rundir: RunDir,
    /// Short id baked into box names. Uniqueness relies on it: two runs started
    /// in the same minute would collide on the workspace-unique box name (409),
    /// so a seconds-resolution timestamp is enough.
    pub run_id: String,
}

impl Ctx {
    pub fn new(cfg: Config, api: Api, rundir: RunDir) -> Result<Ctx> {
        let run_id = Utc::now().format("%m%d%H%M%S").to_string();
        Ok(Ctx {
            cfg,
            api,
            rundir,
            run_id,
        })
    }

    pub fn suite(&self, name: &str) -> Result<&crate::config::SuiteEntry> {
        self.cfg
            .suites
            .iter()
            .find(|s| s.name == name)
            .with_context(|| format!("suite not found in config: {name}"))
    }
}

pub type SharedCtx = Arc<Ctx>;
