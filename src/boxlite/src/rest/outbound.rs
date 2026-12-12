//! Revision-aware REST control; legacy policy setters keep their existing wire contract.
use super::client::{ApiClient, transport_error};
use super::error::map_http_body;
use crate::net::{
    CompleteOutboundPolicy, CompleteOutboundSnapshot, OutboundApplicationState,
    OutboundReplaceOutcome, OutboundReplacement, OutboundRevision, OutboundSnapshot,
    OutboundSnapshotStatus, OutboundStatus,
};
use crate::runtime::options::OutboundNetworkConfig;
use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use reqwest::{Method, Response, StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize)]
struct CloudOutboundReplacement<'a> {
    policy_version: u8,
    #[serde(flatten)]
    policy: &'a CompleteOutboundPolicy,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CloudPolicyType {
    Legacy,
    Complete,
}

#[derive(Deserialize)]
struct CloudOutboundSnapshot {
    policy_type: CloudPolicyType,
    #[serde(flatten)]
    snapshot: CompleteOutboundSnapshot,
}

impl CloudOutboundSnapshot {
    fn into_legacy(self) -> BoxliteResult<OutboundSnapshot> {
        if self.policy_type != CloudPolicyType::Legacy {
            return Err(complete_policy_required());
        }
        self.snapshot.legacy()
    }
}

#[derive(Deserialize)]
struct CloudObservation {
    snapshot: CompleteOutboundSnapshot,
    application_state: OutboundApplicationState,
}

#[derive(Deserialize)]
struct CloudStatus {
    persisted: Option<CloudOutboundSnapshot>,
    runtime_persisted: Option<CompleteOutboundSnapshot>,
    observed: Option<CloudObservation>,
    application_state: OutboundApplicationState,
    pending_revision: Option<OutboundRevision>,
}

impl CloudStatus {
    fn into_legacy(self) -> BoxliteResult<OutboundStatus> {
        let persisted = self
            .persisted
            .ok_or_else(|| BoxliteError::InvalidState("no committed outbound policy".into()))?
            .into_legacy()?;
        let runtime = self
            .runtime_persisted
            .as_ref()
            .map(CompleteOutboundSnapshot::legacy)
            .transpose()?;
        if self.application_state == OutboundApplicationState::Confirmed
            && runtime.as_ref() != Some(&persisted)
        {
            return Err(uncertain(
                "confirmed status lacks matching Cloud and Runner snapshots",
            ));
        }
        let observed = self
            .observed
            .map(|observation| -> BoxliteResult<_> {
                Ok(OutboundSnapshotStatus {
                    snapshot: observation.snapshot.legacy()?,
                    application_state: observation.application_state,
                })
            })
            .transpose()?;
        Ok(OutboundStatus {
            persisted,
            observed,
            application_state: self.application_state,
            pending_revision: self.pending_revision,
            observation_error: None,
        })
    }
}

fn uncertain(reason: impl std::fmt::Display) -> BoxliteError {
    BoxliteError::Network(format!("invalid revisioned outbound response: {reason}"))
}

fn body_error(error: reqwest::Error) -> BoxliteError {
    if error.is_timeout() {
        BoxliteError::Network("outbound control response timed out".into())
    } else {
        uncertain(error)
    }
}

fn revision(response: &Response) -> BoxliteResult<OutboundRevision> {
    let mut values = response.headers().get_all(header::ETAG).iter();
    let value = values.next().ok_or_else(|| uncertain("missing ETag"))?;
    if values.next().is_some() {
        return Err(uncertain("multiple ETags"));
    }
    let value = value.to_str().map_err(uncertain)?;
    let token = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .ok_or_else(|| uncertain("ETag must be one strong revision"))?;
    OutboundRevision::parse(token).map_err(uncertain)
}

async fn checked(response: Response) -> BoxliteResult<Response> {
    let status = response.status();
    if status == StatusCode::OK {
        return Ok(response);
    }
    let body = response.text().await.map_err(body_error)?;
    if matches!(status.as_u16(), 404 | 405 | 501) {
        // A known resource's structured not-found remains a not-found error.
        let value: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if value.pointer("/error/code").is_none() && value.get("code").is_none() {
            return Err(BoxliteError::Unsupported(
                "server does not support revisioned outbound control".into(),
            ));
        }
    }
    Err(map_http_body(status, &body))
}

fn legacy_reply<T: serde::de::DeserializeOwned>(body: &[u8], value: &Value) -> BoxliteResult<T> {
    for view in std::iter::once(value).chain(
        ["persisted", "observed", "runtime_persisted"]
            .into_iter()
            .filter_map(|field| value.get(field)),
    ) {
        let policy = view.get("policy").unwrap_or(view);
        if view.get("outbound_v1").is_some()
            || view.get("complete_snapshot").is_some()
            || view
                .get("admission")
                .is_some_and(|admission| admission.as_str() != Some("legacy"))
            || policy.get("deny_net").is_some()
            || policy
                .get("admission")
                .is_some_and(|admission| admission.as_str() != Some("legacy"))
        {
            return Err(complete_policy_required());
        }
    }
    serde_json::from_slice(body).map_err(uncertain)
}

fn complete_policy_required() -> BoxliteError {
    BoxliteError::Unsupported("REST policy requires the complete policy interface".into())
}

impl ApiClient {
    pub(super) async fn read_cloud_outbound_snapshot(
        &self,
        box_id: &str,
    ) -> BoxliteResult<CompleteOutboundSnapshot> {
        let path = format!("/boxes/{box_id}/network/outbound");
        let response = self
            .outbound_request(Method::GET, &path)
            .await?
            .send()
            .await
            .map_err(transport_error)?;
        let response = checked(response).await?;
        let body: serde_json::Value = response.json().await.map_err(body_error)?;
        if body.get("policy_type").is_none() {
            return Err(BoxliteError::Unsupported(
                "server does not support complete outbound policies".into(),
            ));
        }
        let current: CloudOutboundSnapshot = serde_json::from_value(body).map_err(uncertain)?;
        current.snapshot.validate_installed().map_err(uncertain)?;
        if current.policy_type == CloudPolicyType::Legacy
            && current.snapshot.admission != crate::net::OutboundAdmission::Legacy
        {
            return Err(uncertain("legacy Cloud policy has extended admission"));
        }
        Ok(current.snapshot)
    }

    pub(super) async fn replace_cloud_outbound(
        &self,
        box_id: &str,
        policy: &CompleteOutboundPolicy,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        policy.validate()?;
        // A flat response identifies a server that cannot safely accept a versioned write.
        self.read_cloud_outbound_snapshot(box_id).await?;
        let path = format!("/boxes/{box_id}/network/outbound");
        let response = self
            .outbound_request(Method::PUT, &path)
            .await?
            .json(&CloudOutboundReplacement {
                policy_version: 2,
                policy,
            })
            .send()
            .await
            .map_err(transport_error)?;
        let applied: CloudOutboundSnapshot =
            checked(response).await?.json().await.map_err(body_error)?;
        applied.snapshot.validate_installed().map_err(uncertain)?;
        let requested = policy.prepare(
            applied.snapshot.admission,
            applied.snapshot.revision.clone(),
        )?;
        if applied.policy_type != CloudPolicyType::Complete
            || applied.snapshot != requested
            || (policy.deny_net.is_some()
                && applied.snapshot.admission == crate::net::OutboundAdmission::Legacy)
        {
            return Err(uncertain(
                "acknowledgement does not match the requested complete policy",
            ));
        }
        Ok(OutboundReplaceOutcome::Applied)
    }

    pub(super) async fn read_outbound_snapshot(
        &self,
        box_id: &str,
    ) -> BoxliteResult<OutboundSnapshot> {
        let response = self
            .outbound_request(Method::GET, &format!("/boxes/{box_id}/network/outbound"))
            .await?
            .send()
            .await
            .map_err(transport_error)?;
        let response = checked(response).await?;
        let standalone_revision = revision(&response);
        let body = response.bytes().await.map_err(body_error)?;
        let shape: Value = serde_json::from_slice(&body).map_err(uncertain)?;
        let snapshot = if shape.get("policy_type").is_some() {
            serde_json::from_slice::<CloudOutboundSnapshot>(&body)
                .map_err(uncertain)?
                .into_legacy()?
        } else {
            OutboundSnapshot {
                revision: standalone_revision?,
                policy: legacy_reply(&body, &shape)?,
            }
        };
        snapshot
            .policy
            .equivalent_gvproxy_policy()
            .map_err(uncertain)?;
        Ok(snapshot)
    }

    pub(super) async fn read_outbound_status(&self, box_id: &str) -> BoxliteResult<OutboundStatus> {
        let response = self
            .outbound_request(
                Method::GET,
                &format!("/boxes/{box_id}/network/outbound/status"),
            )
            .await?
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked(response).await?.bytes().await.map_err(body_error)?;
        let shape: Value = serde_json::from_slice(&body).map_err(uncertain)?;
        let status: OutboundStatus = if shape.pointer("/persisted/policy_type").is_some()
            || shape.get("persisted") == Some(&Value::Null)
        {
            serde_json::from_slice::<CloudStatus>(&body)
                .map_err(uncertain)?
                .into_legacy()?
        } else {
            legacy_reply(&body, &shape)?
        };
        status
            .persisted
            .policy
            .equivalent_gvproxy_policy()
            .map_err(uncertain)?;
        if let Some(observed) = &status.observed {
            observed
                .snapshot
                .policy
                .equivalent_gvproxy_policy()
                .map_err(uncertain)?;
        }
        if status.application_state == OutboundApplicationState::Confirmed
            && (status.pending_revision.is_some()
                || !status.observed.as_ref().is_some_and(|observed| {
                    observed.application_state == OutboundApplicationState::Confirmed
                        && observed.snapshot == status.persisted
                }))
        {
            return Err(uncertain(
                "confirmed status lacks matching durable and completed live state",
            ));
        }
        Ok(status)
    }

    pub(super) async fn replace_outbound_snapshot(
        &self,
        box_id: &str,
        replacement: &OutboundReplacement,
    ) -> BoxliteResult<OutboundReplaceOutcome> {
        let response = self
            .outbound_request(
                Method::PUT,
                &format!("/boxes/{box_id}/network/outbound/snapshot"),
            )
            .await?
            .header(header::IF_MATCH, format!("\"{}\"", replacement.expected()))
            .header(
                "X-Boxlite-Outbound-Revision",
                replacement.candidate().revision.as_str(),
            )
            .json(&replacement.candidate().policy)
            .send()
            .await
            .map_err(transport_error)?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(OutboundReplaceOutcome::PreconditionFailed);
        }
        let response = checked(response).await?;
        if revision(&response)? != replacement.candidate().revision {
            return Err(uncertain(
                "acknowledgement revision does not match candidate",
            ));
        }
        let body = response.bytes().await.map_err(body_error)?;
        let shape: Value = serde_json::from_slice(&body).map_err(uncertain)?;
        let policy: OutboundNetworkConfig = legacy_reply(&body, &shape)?;
        if policy != replacement.candidate().policy {
            return Err(uncertain("acknowledgement policy does not match candidate"));
        }
        Ok(OutboundReplaceOutcome::Applied)
    }
}

#[cfg(test)]
#[path = "tests/outbound.rs"]
mod tests;
