//! Suite registry and execution entry point.
//!
//! Adding a suite takes three steps: write `suite/<name>.rs`, register it in
//! `exists` / `run` / `validate_params`, then add an entry to the config
//! (name + enabled + depends_on + introduction + params).

pub mod api_gate;
pub mod churn;
pub mod common;
pub mod create_ramp;
pub mod reimage;
pub mod resident_egress;
pub mod start_loop;

use crate::ctx::SharedCtx;
use anyhow::{Result, bail};
use serde_json::Value as Json;
use std::collections::BTreeMap;

pub fn exists(name: &str) -> bool {
    matches!(
        name,
        "link-create-ramp"
            | "link-api-gate"
            | "link-start-loop"
            | "b500-suite1-resident-egress"
            | "b500-suite2-churn"
            | "b500-suite3-reimage"
    )
}

/// Startup-time param validation (param errors count as config errors, exit
/// code 2; catching typos before any load is issued).
pub fn validate_params(name: &str, params: &BTreeMap<String, Json>) -> Result<()> {
    match name {
        "link-create-ramp" => create_ramp::validate_params(params),
        "link-api-gate" => api_gate::validate_params(params),
        "link-start-loop" => start_loop::validate_params(params),
        "b500-suite1-resident-egress" => resident_egress::validate_params(params),
        "b500-suite2-churn" => churn::validate_params(params),
        "b500-suite3-reimage" => reimage::validate_params(params),
        other => bail!("unregistered suite: {other}"),
    }
}

pub async fn run(name: &str, ctx: SharedCtx) -> Result<()> {
    match name {
        "link-create-ramp" => create_ramp::run(ctx).await,
        "link-api-gate" => api_gate::run(ctx).await,
        "link-start-loop" => start_loop::run(ctx).await,
        "b500-suite1-resident-egress" => resident_egress::run(ctx).await,
        "b500-suite2-churn" => churn::run(ctx).await,
        "b500-suite3-reimage" => reimage::run(ctx).await,
        other => bail!("unregistered suite: {other}"),
    }
}
