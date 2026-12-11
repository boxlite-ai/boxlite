//! Retained execution inventory and control recovery for a box.

use std::sync::Arc;

use boxlite_shared::errors::BoxliteResult;

use super::exec::{Execution, ExecutionInfo};
use crate::runtime::backend::BoxBackend;

/// Namespace for the retained execution sessions of one box.
///
/// Discovery and recovery never start or restart the box. Attaching to output
/// stays on [`LiteBox::attach`](super::LiteBox::attach).
#[derive(Clone)]
pub struct ExecutionsHandle {
    backend: Arc<dyn BoxBackend>,
}

impl ExecutionsHandle {
    /// Retain the backend without starting it; the backend decides support.
    pub(super) fn new(backend: Arc<dyn BoxBackend>) -> Self {
        Self { backend }
    }

    /// Discover pending, running, and retained completed sessions, including the main command.
    /// Never starts or restarts a box. Retention is bounded, not durable history.
    pub async fn list(&self) -> BoxliteResult<Vec<ExecutionInfo>> {
        self.backend.list_executions().await
    }

    /// Recover a control-only handle for a retained execution in this box.
    ///
    /// Does not claim the output reader or stdin; use `attach` separately for
    /// streams. Wait remains available for retained terminal results; live controls
    /// remain independent of output ownership. Recovery does not start the box.
    pub async fn get(&self, execution_id: &str) -> BoxliteResult<Execution> {
        self.backend.get_execution(execution_id).await
    }
}
