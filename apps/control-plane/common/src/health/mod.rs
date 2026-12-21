//! Liveness remains true during drain so an orchestrator can let requests finish.
use tokio::sync::watch;

#[derive(Debug, Default)]
pub(crate) struct State {
    pub ready: bool,
    pub closing: bool,
    pub stopped: bool,
    pub active: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Health(pub(crate) watch::Sender<State>);

impl Health {
    pub fn is_live(&self) -> bool {
        !self.0.borrow().stopped
    }

    pub fn is_ready(&self) -> bool {
        self.0.borrow().ready
    }

    /// A late dependency probe cannot reopen a draining process.
    pub fn set_ready(&self, ready: bool) {
        self.0.send_modify(|s| s.ready = ready && !s.closing);
    }
}
