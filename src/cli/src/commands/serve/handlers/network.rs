use super::super::{
    AppState, error_from_boxlite, error_response, get_or_fetch_box,
    outbound_replay::{Claim, ReplayStore},
};
use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use boxlite::net::constants::OUTBOUND_REQUIRES_RUNNING;
use boxlite::runtime::options::{InboundNetworkConfig, OutboundNetworkConfig};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

// `Response` is wide enough to trip clippy's `result_large_err`; see
// `get_active_for_box` in executions.rs.
#[allow(clippy::result_large_err)]
fn policy_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(policy)| policy).map_err(|error| {
        error_from_boxlite(&boxlite::BoxliteError::InvalidArgument(error.body_text()))
    })
}

pub(in crate::commands::serve) async fn set_inbound(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
    body: Result<Json<InboundNetworkConfig>, JsonRejection>,
) -> Response {
    let config = match policy_body(body) {
        Ok(config) => config,
        Err(error) => return error,
    };
    let handle = match get_or_fetch_box(&state, &box_id).await {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    match handle.network().update_inbound(config.clone()).await {
        Ok(()) => Json(config).into_response(),
        Err(error) => error_from_boxlite(&error),
    }
}

pub(in crate::commands::serve) async fn set_outbound(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
    replay: Option<Extension<Arc<ReplayStore>>>,
    headers: HeaderMap,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if headers.contains_key("x-boxlite-outbound-revision") {
        return error_from_boxlite(&boxlite::BoxliteError::InvalidArgument(
            "Outbound candidate revisions are internal control metadata".into(),
        ));
    }
    if headers.contains_key(header::IF_MATCH) {
        return error_from_boxlite(&boxlite::BoxliteError::InvalidArgument(
            "If-Match is not supported for outbound replacement".into(),
        ));
    }
    let mut keys = headers.get_all("idempotency-key").iter();
    let key = match keys.next() {
        None => None,
        Some(value) => {
            let key = value.to_str().ok().and_then(|value| {
                let uuid = Uuid::parse_str(value).ok()?;
                value
                    .eq_ignore_ascii_case(&uuid.to_string())
                    .then_some(uuid)
            });
            match (key, keys.next()) {
                (Some(key), None) => Some(key),
                _ => {
                    return error_from_boxlite(&boxlite::BoxliteError::InvalidArgument(
                        "Idempotency-Key must be a single UUID".into(),
                    ));
                }
            }
        }
    };
    let mut payload = match policy_body(body) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let fingerprint = key.map(|_| {
        payload.sort_all_objects();
        payload.to_string()
    });
    let config = serde_json::from_value::<OutboundNetworkConfig>(payload)
        .map_err(|error| boxlite::BoxliteError::InvalidArgument(error.to_string()))
        .and_then(|config| {
            config.validate()?;
            Ok(config)
        });
    if key.is_none()
        && let Err(error) = &config
    {
        return error_from_boxlite(error);
    }
    let handle = match get_or_fetch_box(&state, &box_id).await {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    let permit = if let Some((key, fingerprint)) = key.zip(fingerprint) {
        let Some(Extension(replay)) = replay else {
            return replay_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "idempotency_unavailable",
                "Idempotency storage is unavailable",
            );
        };
        // A configured bearer and its authenticated browser sessions share one
        // administrator. Permissive loopback is a separate local principal.
        let scope = if state.api_key.is_some() {
            "administrator"
        } else {
            "loopback"
        };
        let mut digest = Sha256::new();
        digest.update(handle.id().as_str());
        digest.update(b"\0");
        digest.update(fingerprint);
        match replay
            .claim(format!("{scope}:{key}"), digest.finalize().to_vec())
            .await
        {
            Ok(Claim::Reserved(permit)) => Some(permit),
            Ok(Claim::Completed(policy)) => return Json(policy).into_response(),
            Ok(Claim::Mismatch) => {
                return replay_error(
                    StatusCode::CONFLICT,
                    "idempotency_request_mismatch",
                    "Idempotency-Key was already used with a different request",
                );
            }
            Ok(Claim::InProgress) => {
                return replay_error(
                    StatusCode::CONFLICT,
                    "idempotency_in_progress",
                    "The original request has not recorded a response yet",
                );
            }
            Ok(Claim::Unknown) => {
                return replay_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "idempotency_outcome_unknown",
                    "The original request has no recorded response and its outcome is unknown",
                );
            }
            Err(error) => {
                tracing::warn!(%error, "outbound idempotency reservation failed");
                return replay_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "idempotency_unavailable",
                    "Idempotency storage is unavailable",
                );
            }
        }
    } else {
        None
    };
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            if let Some(permit) = permit
                && let Err(storage_error) = permit.finish(None).await
            {
                tracing::warn!(%storage_error, "outbound idempotency retry could not be recorded");
            }
            return error_from_boxlite(&error);
        }
    };
    match handle.network().update_outbound(config.clone()).await {
        Ok(()) => {
            if let Some(permit) = permit
                && let Err(error) = permit.finish(Some(config.clone())).await
            {
                tracing::warn!(%error, "outbound idempotency response could not be recorded");
            }
            Json(config).into_response()
        }
        Err(error) => {
            if matches!(&error, boxlite::BoxliteError::InvalidState(message) if message == OUTBOUND_REQUIRES_RUNNING)
                && let Some(permit) = permit
                && let Err(storage_error) = permit.finish(None).await
            {
                tracing::warn!(%storage_error, "outbound idempotency retry could not be recorded");
            }
            error_from_boxlite(&error)
        }
    }
}

fn replay_error(status: StatusCode, code: &str, message: &str) -> Response {
    error_response(status, message, "IdempotencyError", code)
}

pub(in crate::commands::serve) async fn published_ports(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
) -> Response {
    let handle = match get_or_fetch_box(&state, &box_id).await {
        Ok(handle) => handle,
        Err(error) => return error,
    };
    match handle.network().published_ports().await {
        Ok(ports) => Json(ports).into_response(),
        Err(error) => error_from_boxlite(&error),
    }
}
