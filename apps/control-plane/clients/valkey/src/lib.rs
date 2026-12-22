//! Multiplexed connections to one Envoy endpoint. Services supply scripts and reconcile writes.

mod command;
mod config;
mod error;
mod pool;

pub use command::Effect;
pub use config::Config;
pub use error::Error;
pub use pool::Valkey;
