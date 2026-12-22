//! Read-only access to the collector's tables for authorized operators.
//! SQL is private and fixed. Credentials never enter URLs or public error messages.
mod client;
mod config;
mod reader;

pub use client::{Client, Credentials};
pub use reader::{Gauge, Log, Span};

use cp_common::error::{Error, Kind};
use std::fmt;

macro_rules! redacted {
    ($($ty:ty),*)=>{$(
        impl fmt::Debug for $ty {
            fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{
                f.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )*}
}
redacted!(Client, Log, Span, Gauge);

fn invalid(reason: &'static str) -> Error {
    Error::new(Kind::Permanent, reason)
}
