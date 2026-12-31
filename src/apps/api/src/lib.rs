//! Synchronous box lifecycle and the control-plane HTTP boundary.
mod app;
pub mod http;
pub mod middleware;
#[cfg(test)]
#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod recorder;
mod runner;
mod scheduler;
pub mod service;
mod store;
mod worker;

pub use app::boxes::{
    Access, BoxCredential, Boxes, Deletion, DiskCheck, DiskState, DrainChange, Overcommit,
    RemovalChecks, RetirementChecks, RetirementReceipt, RunnerAuthority, RunnerLinks, Settings,
    VerifiedRunner,
};
pub use http::HttpServer;
use serde_json::Value;
use std::{future::Future, time::Duration};
use tokio::net::TcpStream;

#[derive(Clone, Debug)]
pub struct Limits {
    pub connections: usize,
    pub requests: usize,
    pub bytes: usize,
    pub timeout: Duration,
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 1024,
            requests: 512,
            bytes: 1024 * 1024,
            timeout: Duration::from_secs(30),
            drain: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub org_id: String,
    pub caller_id: String,
    pub permissions: BoxPermissions,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct BoxPermissions {
    pub write: bool,
    pub delete: bool,
}

#[derive(Clone)]
pub struct Create {
    pub operation_id: String,
    pub keyed: bool,
    pub request_hash: String,
    pub body: Value,
    pub traceparent: String,
}

#[derive(Clone)]
pub struct Exec {
    pub body: Value,
    pub traceparent: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Action {
    Create,
    Get,
    Start,
    Stop,
    Delete,
}

pub struct Lifecycle {
    pub action: Action,
    pub operation_id: String,
    pub request_hash: String,
    pub traceparent: String,
    pub force: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
}

impl ApiError {
    pub const fn new(status: u16, code: &'static str) -> Self {
        Self { status, code }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} {}", self.status, self.code)
    }
}

impl std::error::Error for ApiError {}

/// Authentication binds the caller and organisation. Implementations also check
/// per-operation permissions and the current box owner before opening a session.
pub trait Backend: Clone + Send + Sync + 'static {
    const SYNC_EXEC: bool;

    /// The native backend authorizes a command and its target in one snapshot.
    fn native(&self) -> Option<&Boxes> {
        None
    }

    fn authenticate(
        &self,
        token: String,
    ) -> impl Future<Output = Result<Identity, ApiError>> + Send;
    fn create(
        &self,
        who: Identity,
        request: Create,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send;
    fn exec(
        &self,
        _who: Identity,
        _box_id: String,
        _request: Exec,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send {
        async { Err(ApiError::new(501, "unsupported")) }
    }
    fn lifecycle(
        &self,
        who: Identity,
        box_id: String,
        request: Lifecycle,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send;
    /// Return the upstream socket after a successful WebSocket upgrade.
    fn attach(
        &self,
        _who: Identity,
        _box_id: String,
        _execution_id: String,
    ) -> impl Future<Output = Result<TcpStream, ApiError>> + Send {
        std::future::ready(Err(ApiError::new(403, "attach_forbidden")))
    }
}
pub mod audit;
pub mod backend;
pub mod commerce;

type ResultOf<T> = Result<T, ApiError>;
const UNKNOWN: ApiError = ApiError::new(422, "idempotency_outcome_unknown");
const UNAVAILABLE: ApiError = ApiError::new(503, "scheduler_unavailable");
const CONFLICT: ApiError = ApiError::new(409, "idempotency_in_progress");
const NOT_FOUND: ApiError = ApiError::new(404, "not_found");
const INVALID: ApiError = ApiError::new(400, "invalid_argument");

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}
