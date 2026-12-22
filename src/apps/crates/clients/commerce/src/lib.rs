//! Commerce protocol client. Callers own their caches, admission policy and outbox.
mod billing;
mod client;
mod plans;
mod referral;
mod usage;

pub use billing::{Balance, BillingState};
pub use client::Commerce;
pub use plans::{OrganizationPlan, PerBoxLimits, Plan, Status, validate_catalog};
pub use usage::{Allocation, ClosedPeriod};

fn invalid() -> cp_common::error::Error {
    use cp_common::error::{Error, Kind};
    Error::new(Kind::Permanent, "unverified Commerce data")
}
