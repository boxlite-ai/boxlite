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

pub(crate) use event::Kind;
pub use http::ENDPOINT;
use serde::{Deserialize, Serialize};

const USAGE_VERSION: u8 = 1;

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
