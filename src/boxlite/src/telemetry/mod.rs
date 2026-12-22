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
pub use config::{Settings, preference, set_preference, settings};
pub(crate) use event::{Kind, Trigger};
pub use http::ENDPOINT;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::LazyLock, time::Instant};
use tokio::sync::watch;
use usage::Usage;
use uuid::Uuid;

const USAGE_VERSION: u8 = 1;
static PROCESS: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(true).0);

/// Enable or disable client usage reporting for this process, including existing
/// runtimes. A disabled home preference still takes precedence. Call before
/// creating a runtime to opt out for the entire process.
pub fn set_telemetry_enabled(enabled: bool) {
    PROCESS.send_if_modified(|current| {
        let changed = *current != enabled;
        *current = enabled;
        changed
    });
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
    pub(crate) fn new(home: &Path, sdk: Sdk) -> Self {
        Self(Usage::new(home, sdk, None))
    }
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
    pub(crate) fn accepted(&self, id: &BoxID) -> Option<Execution> {
        self.0.accepted(id)
    }
}

pub(crate) struct Execution {
    pub(super) parent: Uuid,
    pub(super) box_ref: Uuid,
    pub(super) started: Instant,
    pub(super) usage: Usage,
}

impl Execution {
    pub(crate) fn completed(self, code: i32) {
        self.usage.complete(
            self.parent,
            self.box_ref,
            self.started.elapsed().as_millis() as u64,
            code,
        );
    }
}
