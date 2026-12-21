//! Commerce v1 meters closed periods separately from open allocation snapshots.
use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};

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

/// Resource quantities use the existing usage export units (vCPU, GPU, GiB).
#[derive(Clone)]
pub struct Allocation {
    pub organization_id: String,
    pub box_id: String,
    pub region: String,
    pub start_at_ms: i64,
    pub cpu: f64,
    pub gpu: f64,
    pub mem: f64,
    pub disk: f64,
}

impl fmt::Debug for Allocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Allocation").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct ClosedPeriod {
    pub allocation: Allocation,
    pub end_at_ms: i64,
}

fn iso(ms: i64) -> Result<String, Error> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(invalid)
}

fn quantity(n: f64) -> Result<String, Error> {
    if !(0.0..=1e15).contains(&n) {
        return Err(invalid());
    }
    if n == 0.0 {
        return Ok("0".into());
    }
    // JS toFixed(12) rounds exact half cases upward. A binary fraction at
    // that boundary is an odd multiple of 1/8192. Rust otherwise uses ties-even.
    let fraction = n.fract() * 8192.0;
    let fixed = if fraction.fract() == 0.0 && (fraction as u64) % 2 == 1 {
        let digits = (fraction as u64 * 244_140_625).div_ceil(2);
        format!("{}.{digits:012}", n.trunc() as u64)
    } else {
        format!("{n:.12}")
    };
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "0" {
        return Err(invalid());
    }
    Ok(trimmed.to_owned())
}

fn billing_memory(mem: f64) -> Result<String, Error> {
    let rounded = (mem * 1_000_000.0).round() / 1_000_000.0;
    if mem > 0.0 && rounded == 0.0 {
        return Err(invalid());
    }
    quantity(rounded)
}

impl Allocation {
    fn payload(&self) -> Result<Value, Error> {
        for id in [&self.organization_id, &self.box_id, &self.region] {
            if id.trim().is_empty() || id.encode_utf16().count() > 200 {
                return Err(invalid());
            }
        }
        Ok(
            json!({"organizationId":self.organization_id,"boxId":self.box_id,
            "region":self.region,"startAt":iso(self.start_at_ms)?,
            "cpu":quantity(self.cpu)?,"gpu":quantity(self.gpu)?,"mem":quantity(self.mem)?,"disk":quantity(self.disk)?}),
        )
    }
}

impl ClosedPeriod {
    /// Hash exact usage before rounding memory for the Commerce billing DTO.
    fn payload(&self) -> Result<Value, Error> {
        if self.end_at_ms < self.allocation.start_at_ms {
            return Err(invalid());
        }
        let mut data = self.allocation.payload()?;
        data["schemaVersion"] = json!(1);
        data["endAt"] = json!(iso(self.end_at_ms)?);
        data.sort_all_objects();
        let canonical = serde_json::to_vec(&data).map_err(|_| invalid())?;
        data["eventKey"] = json!(format!("{:x}", Sha256::digest(canonical)));
        data["mem"] = json!(billing_memory(self.allocation.mem)?);
        Ok(data)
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

    async fn post(&self, target: &str, body: Value) -> Result<(), Error> {
        let request = serde_json::to_vec(&body).map_err(|_| invalid())?;
        let mut response = self
            .internal
            .send(
                Method::POST,
                &["internal", target],
                &[],
                Some((request.into(), "application/json")),
                Stage::Http,
            )
            .await?;
        while response.chunk().await?.is_some() {}
        Ok(())
    }

    /// Send one outbox batch. A lost response is not a retry authorization.
    pub async fn publish_usage(&self, periods: &[ClosedPeriod]) -> Result<(), Error> {
        if periods.is_empty() {
            return Err(invalid());
        }
        let events = periods
            .iter()
            .map(ClosedPeriod::payload)
            .collect::<Result<Vec<_>, _>>()?;
        self.post("usage-events", json!({"events":events})).await
    }

    /// A complete snapshot replaces the previous one. An empty slice explicitly clears it.
    pub async fn publish_snapshot(&self, as_of_ms: i64, open: &[Allocation]) -> Result<(), Error> {
        let mut allocations = Vec::with_capacity(open.len());
        for item in open {
            let mut allocation = item.payload()?;
            allocation["mem"] = json!(billing_memory(item.mem)?);
            allocations.push(allocation);
        }
        self.post(
            "allocation-snapshot",
            json!({"asOf":iso(as_of_ms)?,"allocations":allocations}),
        )
        .await
    }
}
