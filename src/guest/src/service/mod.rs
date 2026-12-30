//! Guest agent service implementations.
//!
//! This module contains the gRPC server and service implementations:
//! - `guest`: Guest initialization and management (Init, Ping, Shutdown RPCs)
//! - `ssh`: Live configure/status/disable control plus the SSH data plane
//! - `container`: Container lifecycle (Init RPC)
//! - `execution`: Command execution (Exec, Wait, Kill RPCs)

mod container;
pub(crate) mod exec;
pub(crate) mod files;
mod guest;
mod metrics;
pub(crate) mod memory_growth_client;
pub(crate) mod memory_pressure;
pub(crate) mod server;
pub(crate) mod ssh;
