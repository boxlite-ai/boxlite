//! Translate cloud verifier failures at the API boundary.
use crate::{ApiError, UNAVAILABLE};
pub(crate) use cp_gce::{Cloud, Instance, Pool};

pub(crate) const DENIED: ApiError = ApiError::new(403, "runner_forbidden");

pub(super) fn credentials_error(error: cp_gce::Error) -> ApiError {
    match error {
        cp_gce::Error::Denied => DENIED,
        cp_gce::Error::Unavailable => UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests;
