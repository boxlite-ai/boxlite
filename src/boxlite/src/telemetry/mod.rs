//! Client-side usage. The public operation layer owns counts. Lifecycle
//! observers write only traces, including automatic transitions.
mod config;
mod event;
mod http;
#[cfg(test)]
#[path = "tests/receiver.rs"]
pub(crate) mod receiver;
#[cfg(test)]
mod tests;
pub mod usage;

use crate::BoxID;
pub use config::{Settings, settings};
pub(crate) use event::{Kind, Trigger};
pub use http::ENDPOINT;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use usage::Usage;

const USAGE_VERSION: u8 = 1;
static GENERATION: AtomicU64 = AtomicU64::new(0);
static PROCESS: AtomicBool = AtomicBool::new(true);

/// Enable or disable client usage reporting for this process, including existing
/// runtimes. User and environment opt-outs take precedence. Call before
/// creating a runtime to opt out for the entire process.
pub fn set_telemetry_enabled(enabled: bool) {
    PROCESS.store(enabled, Ordering::Relaxed);
    if !enabled {
        GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Binding entry point, never inferred from process names or arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sdk {
    Cli,
    Serve,
    Python,
    Node,
    Rust,
    Go,
    C,
    Unknown,
}

#[derive(Default)]
pub(crate) struct Telemetry(pub(crate) Usage);

impl Telemetry {
    pub(crate) fn record(
        &self,
        kind: Kind,
        id: Option<&BoxID>,
        success: bool,
        trigger: Option<Trigger>,
    ) {
        if let Some(id) = id {
            self.0.trace(kind, id, success, trigger);
        }
    }
}
