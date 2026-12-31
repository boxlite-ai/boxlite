use crate::audit::{Audit, RequestAudit};
use bytes::Bytes;
use cp_common::telemetry::{Outcome, Span, Telemetry};
use http::{HeaderValue, Request, Response, header::AUTHORIZATION};
use http_body_util::Full;
use hyper::body::Incoming;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc};
use tokio::{sync::Semaphore, time::timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::{ServiceBuilder, ServiceExt, service_fn};

use crate::{
    ApiError, Backend, Limits, ResultOf,
    http::{exec, route},
};

pub(crate) type Output = Response<http_body_util::Either<Full<Bytes>, exec::Body>>;

pub(crate) fn json_response(status: u16, body: Value) -> Output {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(http_body_util::Either::Left(Full::new(Bytes::from(
            body.to_string(),
        ))))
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
    pub https: bool,
    pub backend: B,
    pub audit: Audit,
    pub telemetry: Option<Telemetry>,
    pub limits: Limits,
    pub slots: Arc<Semaphore>,
    pub exec_slots: Arc<Semaphore>,
    pub stop: CancellationToken,
    pub tunnels: TaskTracker,
    pub upgrades: Arc<Semaphore>,
}

tokio::task_local! {
    static CREATE: Option<Span>;
    static SCHEDULE_STEP: (ScheduleStep, Span);
}

pub(crate) fn create_stage(name: &'static str) -> Option<Span> {
    CREATE
        .try_with(|parent| parent.as_ref()?.child(name))
        .ok()
        .flatten()
}

pub(crate) fn finish_stage<T>(span: Option<Span>, result: ResultOf<T>) -> ResultOf<T> {
    if let Some(span) = span {
        span.finish(if result.is_ok() {
            Outcome::Ok
        } else {
            Outcome::Error
        });
    }
    result
}

pub(crate) async fn trace_stage<T>(
    name: &'static str,
    work: impl Future<Output = ResultOf<T>>,
) -> ResultOf<T> {
    let Some(span) = create_stage(name) else {
        return work.await;
    };
    let mut scoped = std::pin::pin!(CREATE.scope(Some(span), work));
    let result = scoped.as_mut().await;
    finish_stage(scoped.take_value().flatten(), result)
}

// The same store calls also run during settlement, cleanup and reconciliation.
// Only attach their timings to the matching scheduling attempt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScheduleStep {
    Quota,
    BindRunner,
}

impl ScheduleStep {
    pub(crate) async fn trace<T>(self, work: impl Future<Output = ResultOf<T>>) -> ResultOf<T> {
        let name = match self {
            Self::Quota => "api.quota",
            Self::BindRunner => "api.bind_runner",
        };
        let Some(span) = create_stage(name) else {
            return work.await;
        };
        let mut scoped = std::pin::pin!(SCHEDULE_STEP.scope((self, span), work));
        let result = scoped.as_mut().await;
        CreateIo(scoped.take_value().map(|(_, span)| span)).finish(result)
    }

    pub(crate) fn child(self, name: &'static str) -> CreateIo {
        CreateIo(
            SCHEDULE_STEP
                .try_with(|(step, parent)| {
                    if *step == self {
                        parent.child(name)
                    } else {
                        None
                    }
                })
                .ok()
                .flatten(),
        )
    }

    #[cfg(test)]
    pub(crate) async fn trace_for_test<T>(
        self,
        telemetry: &Telemetry,
        work: impl Future<Output = ResultOf<T>>,
    ) -> ResultOf<T> {
        let schedule = Span::trace(Some(telemetry), "api.schedule", None);
        CREATE.scope(Some(schedule), self.trace(work)).await
    }
}

// Keep the I/O future in its caller. Wrapping it in another async function
// grows the shared lifecycle request stack even when tracing is off.
pub(crate) struct CreateIo(Option<Span>);

impl CreateIo {
    pub(crate) fn start(name: &'static str) -> Self {
        Self(create_stage(name))
    }

    pub(crate) fn finish<T>(self, result: ResultOf<T>) -> ResultOf<T> {
        self.finish_with(result, |e| e.status)
    }

    pub(crate) fn finish_with<T, E>(
        self,
        result: Result<T, E>,
        status: impl FnOnce(&E) -> u16,
    ) -> Result<T, E> {
        if let Some(span) = self.0 {
            span.finish(
                result
                    .as_ref()
                    .map_or_else(|e| http_outcome(status(e)), |_| Outcome::Ok),
            );
        }
        result
    }

    pub(crate) fn ok(self) {
        if let Some(span) = self.0 {
            span.finish(Outcome::Ok);
        }
    }
}

fn http_outcome(status: u16) -> Outcome {
    match status {
        200..=299 => Outcome::Ok,
        504 => Outcome::Timeout,
        400..=499 => Outcome::Rejected,
        _ => Outcome::Error,
    }
}

// Set the parent before admission so rejected requests also have a trace ID.
// The existing Create dispatch path carries this header to the Runner.
fn create_span<T>(request: &mut Request<T>, telemetry: Option<&Telemetry>) -> Option<Span> {
    if request.method() != "POST" {
        return None;
    }
    let path = request.uri().path();
    let path = path
        .strip_prefix("/api/")
        .or_else(|| path.strip_prefix('/'))?;
    let mut parts = path.split('/');
    if parts.next() != Some("v1")
        || !matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some("boxes"), None, None) | (Some(_), Some("boxes"), None)
        )
    {
        return None;
    }
    let mut headers = request.headers().get_all("traceparent").iter();
    let parent = headers
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|_| headers.next().is_none());
    let span = Span::trace(telemetry, "api.create", parent);
    request.headers_mut().insert(
        "traceparent",
        HeaderValue::from_str(&span.traceparent()).expect("W3C traceparent"),
    );
    Some(span)
}

pub(crate) async fn serve<B: Backend>(
    state: State<B>,
    request: Request<Incoming>,
) -> Result<Output, Infallible> {
    let service =
        ServiceBuilder::new().service(service_fn(move |mut request: Request<Incoming>| {
            let state = state.clone();
            async move {
                let probe = request.method() == "GET"
                    && matches!(request.uri().path(), "/healthz" | "/readyz");
                let mut audit = RequestAudit::new();
                let native = state.backend.native();
                let mut span =
                    native.and_then(|_| create_span(&mut request, state.telemetry.as_ref()));
                let target = native.and_then(|_| exec::target(&request));
                let mut output = if let (Some(boxes), Some(target)) = (native, target) {
                    exec::serve(boxes, &state, request, target, &mut audit).await
                } else if let Ok(_permit) = state.slots.clone().try_acquire_owned() {
                    let work = timeout(
                        state.limits.timeout,
                        dispatch(state.clone(), request, &mut audit),
                    );
                    let mut scoped = std::pin::pin!(CREATE.scope(span, work));
                    let response = scoped.as_mut().await;
                    span = scoped.take_value().flatten();
                    match response {
                        Ok(Ok(response)) => response,
                        Ok(Err(err)) => error(err),
                        Err(_) => error(ApiError::new(504, "deadline_exceeded")),
                    }
                } else {
                    error(ApiError::new(429, "resource_exhausted"))
                };
                let id = HeaderValue::from_str(&audit.id.to_string()).expect("UUID header");
                output.headers_mut().insert("x-request-id", id);
                let trace_id = span.map(|span| {
                    let id = span.trace_id().to_owned();
                    output.headers_mut().insert(
                        "x-trace-id",
                        HeaderValue::from_str(&id).expect("hex trace ID"),
                    );
                    span.finish(http_outcome(output.status().as_u16()));
                    id
                });
                if let http_body_util::Either::Right(body) = output.body_mut() {
                    body.audit_on_write(state.audit, audit);
                } else if !probe {
                    state
                        .audit
                        .record_with_trace(audit, output.status().as_u16(), trace_id);
                }
                Ok(output)
            }
        }));
    service.oneshot(request).await
}

async fn dispatch<B: Backend>(
    state: State<B>,
    request: Request<Incoming>,
    audit: &mut RequestAudit,
) -> Result<Output, ApiError> {
    if state.stop.is_cancelled() {
        return Err(ApiError::new(503, "draining"));
    }
    if request.method() == "GET" && matches!(request.uri().path(), "/healthz" | "/readyz") {
        return Ok(json_response(200, json!({"ready":true})));
    }
    if request.method() == "GET"
        && matches!(request.uri().path(), "/v1/config" | "/api/v1/config")
        && state.backend.native().is_some()
    {
        audit.action = "config";
        return Ok(json_response(
            200,
            json!({"capabilities":{
                "sync_exec_enabled":true,"exec_user_enabled":true,
                "idempotency_operations":["createBox","startExecution","killExecution","resizeExecution","signalExecution"],
                "idempotency_key_lifetime":"PT24H"
            }}),
        ));
    }
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let token = headers
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty() && !v.contains(char::is_whitespace) && headers.next().is_none())
        .ok_or(ApiError::new(401, "unauthorized"))?;
    if state.https
        && let Some(boxes) = state.backend.native()
        && let Some(operation) = crate::http::runner_operation(request.uri().path())
    {
        audit.action = operation;
        let bearer = token.to_owned();
        let body = crate::http::runner_body(request, state.limits.bytes).await?;
        let report = boxes
            .runner_operation(&bearer, operation, &body)
            .await
            .inspect_err(|error| {
                if matches!(error.status, 409 | 503) {
                    tracing::warn!(
                        code = error.code,
                        "Runner operation awaits verified evidence"
                    );
                }
            })?;
        return Ok(json_response(200, report));
    }
    let who = CreateIo::start("api.authenticate")
        .finish(state.backend.authenticate(token.to_owned()).await)?;
    if who.org_id.is_empty() || who.caller_id.is_empty() {
        return Err(ApiError::new(403, "forbidden"));
    }
    audit.org_id = Some(who.org_id.clone());
    route(state, request, who, audit).await
}
