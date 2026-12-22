use bytes::Bytes;
use http::{HeaderValue, Request, Response, header::AUTHORIZATION};
use http_body_util::Full;
use hyper::body::Incoming;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc};
use tokio::{sync::Semaphore, time::timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::{ServiceBuilder, ServiceExt, service_fn};
use uuid::Uuid;

use crate::{ApiError, Backend, Limits, http::route};

pub(crate) type Output = Response<Full<Bytes>>;

pub(crate) fn json_response(status: u16, body: Value) -> Output {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("valid JSON response metadata")
}

fn error(err: ApiError) -> Output {
    let status = if (400..600).contains(&err.status) {
        err.status
    } else {
        500
    };
    json_response(status, json!({"code":err.code,"message":err.code}))
}

#[derive(Clone)]
pub(crate) struct State<B> {
    pub backend: B,
    pub limits: Limits,
    pub slots: Arc<Semaphore>,
    pub stop: CancellationToken,
    pub tunnels: TaskTracker,
    pub upgrades: Arc<Semaphore>,
}

pub(crate) async fn serve<B: Backend>(
    state: State<B>,
    request: Request<Incoming>,
) -> Result<Output, Infallible> {
    let id = HeaderValue::from_str(&Uuid::new_v4().to_string()).expect("UUID header");
    let service = ServiceBuilder::new()
        .map_response(move |mut response: Output| {
            response.headers_mut().insert("x-request-id", id.clone());
            response
        })
        .service(service_fn(move |request| {
            let state = state.clone();
            async move {
                let Ok(_permit) = state.slots.clone().try_acquire_owned() else {
                    return Ok(error(ApiError::new(429, "resource_exhausted")));
                };
                let response = timeout(state.limits.timeout, dispatch(state, request)).await;
                Ok(match response {
                    Ok(Ok(response)) => response,
                    Ok(Err(err)) => error(err),
                    Err(_) => error(ApiError::new(504, "deadline_exceeded")),
                })
            }
        }));
    service.oneshot(request).await
}

async fn dispatch<B: Backend>(
    state: State<B>,
    request: Request<Incoming>,
) -> Result<Output, ApiError> {
    if state.stop.is_cancelled() {
        return Err(ApiError::new(503, "draining"));
    }
    if request.method() == "GET" && matches!(request.uri().path(), "/healthz" | "/readyz") {
        return Ok(json_response(200, json!({"ready":true})));
    }
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let token = headers
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty() && !v.contains(char::is_whitespace) && headers.next().is_none())
        .ok_or(ApiError::new(401, "unauthorized"))?;
    let who = state.backend.authenticate(token.to_owned()).await?;
    if who.org_id.is_empty() || who.caller_id.is_empty() {
        return Err(ApiError::new(403, "forbidden"));
    }
    route(state, request, who).await
}
