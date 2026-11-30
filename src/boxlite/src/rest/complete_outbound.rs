use boxlite_shared::errors::{BoxliteError, BoxliteResult};
use reqwest::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::net::{
    CompleteOutboundPolicy, CompleteOutboundSnapshot, OutboundAdmission, OutboundApplicationState,
    OutboundPolicyEffect, OutboundPolicyError, OutboundPolicyObservation,
    OutboundPolicyReplacement, OutboundPolicyResult, OutboundPolicyStatus, OutboundRevision,
    OutboundSnapshot, OutboundSnapshotStatus, OutboundStatus,
};
use crate::runtime::cpu_count::CpuCount;

use super::client::{ApiClient, transport_error};
use super::error::map_http_body;
use super::outbound::{body_error, checked, uncertain};
use super::types::{BoxResponse, CreateBoxRequest};

pub(super) enum OutboundErrorMode {
    Standard,
    WithEffect,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CloudPolicyType {
    Legacy,
    Complete,
}

#[derive(Deserialize)]
pub(super) struct CloudSnapshot {
    policy_type: CloudPolicyType,
    #[serde(flatten)]
    snapshot: Map<String, Value>,
}

impl CloudSnapshot {
    fn into_snapshot(self) -> BoxliteResult<CompleteOutboundSnapshot> {
        let snapshot: CompleteOutboundSnapshot =
            serde_json::from_value(Value::Object(self.snapshot)).map_err(uncertain)?;
        if self.policy_type == CloudPolicyType::Legacy
            && snapshot.admission != OutboundAdmission::Legacy
        {
            return Err(uncertain("legacy Cloud policy has extended admission"));
        }
        snapshot.validate_installed().map_err(uncertain)?;
        Ok(snapshot)
    }

    pub(super) fn into_legacy(self) -> BoxliteResult<OutboundSnapshot> {
        if self.policy_type != CloudPolicyType::Legacy {
            return Err(legacy_policy_required());
        }
        self.into_snapshot()?.legacy()
    }

    fn into_acknowledgement(self) -> BoxliteResult<CompleteOutboundSnapshot> {
        if self.policy_type != CloudPolicyType::Complete {
            return Err(uncertain(
                "complete replacement returned a legacy policy type",
            ));
        }
        self.into_snapshot()
    }
}

#[derive(Deserialize)]
pub(super) struct CloudStatus {
    persisted: Option<CloudSnapshot>,
    runtime_persisted: Option<CompleteOutboundSnapshot>,
    observed: Option<OutboundPolicyObservation>,
    application_state: OutboundApplicationState,
    pending_revision: Option<OutboundRevision>,
}

impl CloudStatus {
    fn into_status(self) -> BoxliteResult<OutboundPolicyStatus> {
        let status = OutboundPolicyStatus {
            persisted: self
                .persisted
                .map(CloudSnapshot::into_snapshot)
                .transpose()?,
            runtime_persisted: self.runtime_persisted,
            observed: self.observed,
            application_state: self.application_state,
            pending_revision: self.pending_revision,
            observation_error: None,
        };
        for snapshot in status
            .runtime_persisted
            .iter()
            .chain(status.observed.iter().map(|observed| &observed.snapshot))
        {
            snapshot.validate_installed().map_err(uncertain)?;
        }
        if status.application_state == OutboundApplicationState::Confirmed
            && (status.runtime_persisted.is_none() || status.confirmed_snapshot().is_none())
        {
            return Err(uncertain(
                "confirmed status lacks matching Cloud, Runner and live snapshots",
            ));
        }
        Ok(status)
    }

    pub(super) fn into_legacy(self) -> BoxliteResult<OutboundStatus> {
        if self
            .persisted
            .as_ref()
            .is_some_and(|snapshot| snapshot.policy_type == CloudPolicyType::Complete)
        {
            return Err(legacy_policy_required());
        }
        let status = self.into_status()?;
        let persisted = status
            .persisted
            .ok_or_else(|| BoxliteError::InvalidState("no committed outbound policy".into()))?
            .legacy()?;
        if let Some(snapshot) = &status.runtime_persisted {
            snapshot.legacy()?;
        }
        let observed = status
            .observed
            .map(|observed| -> BoxliteResult<_> {
                Ok(OutboundSnapshotStatus {
                    snapshot: observed.snapshot.legacy()?,
                    application_state: observed.application_state,
                })
            })
            .transpose()?;
        Ok(OutboundStatus {
            persisted,
            observed,
            application_state: status.application_state,
            pending_revision: status.pending_revision,
            observation_error: status.observation_error,
        })
    }
}

fn legacy_policy_required() -> BoxliteError {
    BoxliteError::Unsupported("REST policy requires the complete policy interface".into())
}

#[derive(Serialize)]
struct CloudReplacement<'a> {
    policy_version: u8,
    #[serde(flatten)]
    policy: &'a CompleteOutboundPolicy,
}

pub(super) fn cloud_create_admission(policy: &CompleteOutboundPolicy) -> OutboundAdmission {
    if policy.deny_net.is_some() {
        OutboundAdmission::ExtendedIpv4
    } else {
        OutboundAdmission::Legacy
    }
}

fn resource(box_id: &str) -> BoxliteResult<String> {
    if !crate::BoxID::is_valid(box_id) {
        return Err(BoxliteError::InvalidArgument(
            "invalid Box ID for outbound policy".into(),
        ));
    }
    Ok(format!("/boxes/{box_id}/network/outbound"))
}

async fn read_snapshot(response: Response) -> BoxliteResult<CloudSnapshot> {
    let body: Value = checked(response).await?.json().await.map_err(body_error)?;
    if body.get("policy_type").is_none() && body.get("mode").is_some() {
        return Err(BoxliteError::Unsupported(
            "server does not support complete outbound policies".into(),
        ));
    }
    serde_json::from_value(body).map_err(uncertain)
}

fn string_field(body: &Value, name: &str) -> Option<String> {
    body.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn request_failure(response: Response, creating: bool) -> OutboundPolicyError {
    let status = response.status();
    let text = response.text().await;
    let body: Value = text
        .as_deref()
        .ok()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    let envelope = body
        .get("error")
        .filter(|value| value.is_object())
        .unwrap_or(&body);
    let code = string_field(envelope, "code");
    let box_id = string_field(envelope, "box_id").or_else(|| string_field(envelope, "boxId"));
    let effect = if creating {
        match envelope.get("creation_effect").and_then(Value::as_str) {
            Some("not_allocated") if box_id.is_none() => OutboundPolicyEffect::NotAllocated,
            Some("allocated") => OutboundPolicyEffect::Allocated,
            _ => OutboundPolicyEffect::Uncertain,
        }
    } else if status == StatusCode::SERVICE_UNAVAILABLE
        && code.as_deref() == Some("outbound_pending")
    {
        OutboundPolicyEffect::Uncertain
    } else if status == StatusCode::PRECONDITION_FAILED
        || envelope.get("effect").and_then(Value::as_str) == Some("not_applied")
        || status == StatusCode::CONFLICT
            && matches!(
                code.as_deref(),
                Some("outbound_replace_busy" | "outbound_not_running")
            )
    {
        OutboundPolicyEffect::NotApplied
    } else {
        OutboundPolicyEffect::Uncertain
    };
    OutboundPolicyError::Request {
        effect,
        status: Some(status.as_u16()),
        code,
        box_id,
        message: match text {
            Ok(text) => map_http_body(status, &text).to_string(),
            Err(error) => body_error(error).to_string(),
        },
    }
}

pub(super) fn request_uncertain(
    status: Option<StatusCode>,
    box_id: Option<String>,
    error: BoxliteError,
) -> OutboundPolicyError {
    OutboundPolicyError::Request {
        effect: OutboundPolicyEffect::Uncertain,
        status: status.map(|status| status.as_u16()),
        code: None,
        box_id,
        message: error.to_string(),
    }
}

impl ApiClient {
    pub(super) async fn create_complete_outbound_box(
        &self,
        request: &CreateBoxRequest,
    ) -> OutboundPolicyResult<BoxResponse> {
        let requested = request.cpus.map(CpuCount::new).transpose()?;
        let response = self
            .complete_outbound_request(Method::POST, "/boxes")
            .await?
            .json(request)
            .send()
            .await
            .map_err(|error| request_uncertain(None, None, transport_error(error)))?;
        if response.status() != StatusCode::CREATED {
            return Err(request_failure(response, true).await);
        }
        let value: Value = response.json().await.map_err(|error| {
            request_uncertain(Some(StatusCode::CREATED), None, body_error(error))
        })?;
        let box_id = string_field(&value, "box_id");
        Self::decode_created_box(value, requested)
            .map_err(|error| request_uncertain(Some(StatusCode::CREATED), box_id, error))
    }

    pub(super) async fn read_complete_outbound_snapshot(
        &self,
        box_id: &str,
    ) -> BoxliteResult<CompleteOutboundSnapshot> {
        let response = self
            .complete_outbound_request(Method::GET, &resource(box_id)?)
            .await?
            .send()
            .await
            .map_err(transport_error)?;
        read_snapshot(response).await?.into_snapshot()
    }

    pub(super) async fn read_outbound_policy_status(
        &self,
        box_id: &str,
    ) -> BoxliteResult<OutboundPolicyStatus> {
        let response = self
            .complete_outbound_request(Method::GET, &format!("{}/status", resource(box_id)?))
            .await?
            .send()
            .await
            .map_err(transport_error)?;
        let wire: CloudStatus = checked(response).await?.json().await.map_err(body_error)?;
        wire.into_status()
    }

    pub(super) async fn replace_verified_outbound_policy(
        &self,
        box_id: &str,
        policy: CompleteOutboundPolicy,
        expected: Option<OutboundRevision>,
    ) -> OutboundPolicyResult<OutboundPolicyReplacement> {
        let acknowledged = self
            .replace_complete_outbound_policy(
                box_id,
                policy,
                expected,
                OutboundErrorMode::WithEffect,
            )
            .await?;
        Ok(OutboundPolicyReplacement::from_readback(
            acknowledged,
            self.read_outbound_policy_status(box_id).await,
        ))
    }

    pub(super) async fn replace_complete_outbound_policy(
        &self,
        box_id: &str,
        policy: CompleteOutboundPolicy,
        expected: Option<OutboundRevision>,
        errors: OutboundErrorMode,
    ) -> OutboundPolicyResult<CompleteOutboundSnapshot> {
        let previous = self.read_complete_outbound_snapshot(box_id).await?;
        if expected
            .as_ref()
            .is_some_and(|expected| expected != &previous.revision)
        {
            return Err(
                BoxliteError::InvalidState("outbound revision does not match".into()).into(),
            );
        }
        if !previous.policy.deny_net.is_empty() && policy.deny_net.is_none() {
            return Err(BoxliteError::InvalidArgument(
                "deny_net is required while outbound denies may be active".into(),
            )
            .into());
        }
        let candidate = previous.prepare_replacement(&policy, OutboundRevision::initial())?;
        let response = self
            .complete_outbound_request(Method::PUT, &resource(box_id)?)
            .await?
            .json(&CloudReplacement {
                policy_version: 2,
                policy: &policy,
            })
            .send()
            .await
            .map_err(|error| request_uncertain(None, None, transport_error(error)))?;
        let status = response.status();
        let response = match errors {
            OutboundErrorMode::Standard => checked(response).await?,
            OutboundErrorMode::WithEffect if status != StatusCode::OK => {
                return Err(request_failure(response, false).await);
            }
            OutboundErrorMode::WithEffect => response,
        };
        let acknowledged = read_snapshot(response)
            .await
            .and_then(CloudSnapshot::into_acknowledgement)
            .map_err(|error| request_uncertain(Some(status), None, error))?;

        // The server prepares against the policy current at reservation time.
        let requested = match (candidate.admission, acknowledged.admission) {
            (OutboundAdmission::Legacy, OutboundAdmission::ExtendedIpv4) => policy
                .prepare(acknowledged.admission, OutboundRevision::initial())
                .map_err(|error| request_uncertain(Some(status), None, error))?,
            _ => candidate,
        };
        if acknowledged.revision == previous.revision
            || acknowledged.revision == OutboundRevision::initial()
            || acknowledged.admission != requested.admission
            || acknowledged.ipv6 != requested.ipv6
            || acknowledged.policy != requested.policy
        {
            return Err(request_uncertain(
                Some(status),
                None,
                uncertain("replacement acknowledgement differs from the requested policy"),
            ));
        }
        Ok(acknowledged)
    }
}

pub(super) fn legacy_request_error(error: OutboundPolicyError) -> BoxliteError {
    match error {
        OutboundPolicyError::Runtime(error) => error,
        request => BoxliteError::Network(request.to_string()),
    }
}
