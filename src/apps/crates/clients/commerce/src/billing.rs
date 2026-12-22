use crate::{Commerce, invalid};
use chrono::DateTime;
use cp_common::error::Error;
use serde::Deserialize;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Balance {
    Positive,
    Zero,
    Negative,
    Error,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingState {
    pub organization_id: String,
    pub billing_state: Balance,
    pub evaluated_at: String,
    pub error_code: Option<String>,
}

impl fmt::Debug for BillingState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BillingState")
            .field("state", &self.billing_state)
            .finish_non_exhaustive()
    }
}

impl Commerce {
    /// One authenticated batch for the elected collector. Keep ERROR distinct
    /// from ZERO and POSITIVE when projecting an admission snapshot.
    pub async fn billing_states(&self) -> Result<Vec<BillingState>, Error> {
        let rows: Vec<BillingState> = self
            .internal
            .get(&["internal", "billing-states"])
            .await?
            .json()
            .await?;
        for row in &rows {
            if row.organization_id.trim().is_empty()
                || DateTime::parse_from_rfc3339(&row.evaluated_at).is_err()
                || (row.billing_state == Balance::Error) != row.error_code.is_some()
            {
                return Err(invalid());
            }
        }
        Ok(rows)
    }
}
