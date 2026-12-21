//! HTTP DTOs and service boundary for the control-plane prototype.
pub mod http;
pub mod middleware;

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

#[derive(Debug, Clone)]
pub struct Identity {
    pub org_id: String,
    pub caller_id: String,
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
        who: Identity,
        box_id: String,
        request: Exec,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send;
    fn stop(
        &self,
        who: Identity,
        box_id: String,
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
pub mod clickhouse;
pub mod commerce;
