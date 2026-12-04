//! Directory declarations use the same handle as embedded clients. The runtime
//! owns source authorization and delivery, including each subsequent start.
//! Requests accept an explicit `type` with `source` and `target`, or the legacy
//! host `source` / local `managed_volume` fields. Responses retain `MountInfo`.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use boxlite::experimental::{ExperimentalFeature, ExperimentalFeatures};
use boxlite::runtime::options::{MountSpec, MountType};
use boxlite::{BoxliteError, MountHandle, MountOptions};
use percent_encoding::percent_decode_str;
use serde::Deserialize;

use super::super::types::ListMountsResponse;
use super::super::{AppState, error_from_boxlite, get_or_fetch_box};

fn invalid_request(message: &str) -> Response {
    error_from_boxlite(&BoxliteError::InvalidArgument(message.into()))
}

#[derive(Deserialize)]
pub(in crate::commands::serve) struct AddMountRequest {
    #[serde(rename = "type")]
    mount_type: Option<String>,
    #[serde(default)]
    source: String,
    target: String,
    #[serde(default)]
    read_only: bool,
    managed_volume: Option<String>,
    sub_path: Option<String>,
}

impl AddMountRequest {
    fn into_options(self) -> Result<MountOptions, BoxliteError> {
        let Some(mount_type) = self.mount_type else {
            return Ok(MountOptions {
                source: self.source.into(),
                target: self.target.into(),
                read_only: self.read_only,
                managed_volume: self.managed_volume,
                sub_path: self.sub_path,
            });
        };
        let mount_type = mount_type.parse::<MountType>()?;
        if self.managed_volume.is_some() {
            return Err(BoxliteError::InvalidArgument(
                "explicit mount type conflicts with managed_volume".into(),
            ));
        }
        let spec = MountSpec {
            mount_type,
            source: Some(self.source),
            target: self.target,
            read_only: self.read_only,
            sub_path: self.sub_path,
        };
        spec.validate()?;
        Ok(MountOptions::from(spec))
    }
}

/// A target identifies a mount, so it must arrive exactly once and as valid
/// UTF-8. axum's `Query` would replace invalid UTF-8 with U+FFFD, which could
/// then name a different mount.
fn target(query: Option<&str>) -> Result<String, &'static str> {
    let mut values = query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.strip_prefix("target="));
    let value = match (values.next(), values.next()) {
        (Some(value), None) if !value.is_empty() => value,
        _ => return Err("expected one nonempty 'target' query parameter"),
    };
    percent_decode_str(&value.replace('+', " "))
        .decode_utf8()
        .map(Cow::into_owned)
        .map_err(|_| "mount target must be valid UTF-8")
}

async fn with_mounts<T: IntoResponse>(
    state: &AppState,
    box_id: &str,
    operation: impl AsyncFnOnce(MountHandle) -> Result<T, BoxliteError>,
) -> Response {
    let handle = match get_or_fetch_box(state, box_id).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };
    match operation(handle.mount()).await {
        Ok(value) => value.into_response(),
        Err(error) => error_from_boxlite(&error),
    }
}

pub(in crate::commands::serve) async fn add(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
    body: Result<Json<AddMountRequest>, JsonRejection>,
) -> Response {
    let request = match body {
        Ok(Json(request)) => request,
        Err(error) => return error_from_boxlite(&BoxliteError::InvalidArgument(error.body_text())),
    };
    let request = match request.into_options() {
        Ok(options) => options,
        Err(error) => return error_from_boxlite(&error),
    };
    with_mounts(&state, &box_id, async move |mount| {
        Ok((StatusCode::CREATED, Json(mount.add(request).await?)))
    })
    .await
}

pub(in crate::commands::serve) async fn list(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
) -> Response {
    with_mounts(&state, &box_id, async |mount| {
        Ok(Json(ListMountsResponse {
            mounts: mount.list().await?,
        }))
    })
    .await
}

pub(in crate::commands::serve) async fn get(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
    query: RawQuery,
) -> Response {
    let target = match target(query.0.as_deref()) {
        Ok(target) => target,
        Err(message) => return invalid_request(message),
    };
    with_mounts(&state, &box_id, async move |mount| {
        mount.get(target).await.map(Json)
    })
    .await
}

pub(in crate::commands::serve) async fn remove(
    State(state): State<Arc<AppState>>,
    Path(box_id): Path<String>,
    query: RawQuery,
) -> Response {
    let target = match target(query.0.as_deref()) {
        Ok(target) => target,
        Err(message) => return invalid_request(message),
    };
    with_mounts(&state, &box_id, async move |mount| {
        mount.remove(target).await?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub(super) fn enabled(features: &ExperimentalFeatures) -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && features.is_enabled(ExperimentalFeature::NativeVmm)
}

pub(in crate::commands::serve) async fn require_enabled(request: Request, next: Next) -> Response {
    if request
        .extensions()
        .get::<ExperimentalFeatures>()
        .is_some_and(enabled)
    {
        return next.run(request).await;
    }
    error_from_boxlite(&BoxliteError::Unsupported(
        "runtime directory mounts require BOXLITE_EXPERIMENTAL=native-vmm on a Linux x86_64 server"
            .into(),
    ))
}
