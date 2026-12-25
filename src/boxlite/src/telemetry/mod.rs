//! Count public client calls and sample successful Box operations.
mod config;
mod event;
mod http;
#[cfg(test)]
#[path = "tests/receiver.rs"]
pub(crate) mod receiver;
#[cfg(test)]
mod tests;
pub mod usage;

pub use config::{Settings, settings};
pub(crate) use event::Kind;
pub use http::ENDPOINT;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
