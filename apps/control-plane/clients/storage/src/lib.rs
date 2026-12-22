//! Google Cloud Storage JSON API. A returned version is immutable.
//! Callers publish staged downloads only after successful verification.

mod client;
mod metadata;

pub use client::Client;
pub use metadata::Version;
