//! A single origin and connection pool. Dropping a response cancels its body
//! and releases admission. A write must be reconciled after ambiguous failure.

mod client;
mod config;
mod response;

pub use client::{Client, Credentials};
pub use config::Config;
pub use response::Response;
