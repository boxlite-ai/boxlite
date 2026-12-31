pub(crate) mod exec;
pub(crate) mod replay;
mod server;

use bytes::Bytes;
use http::{
    Request,
    header::{CONTENT_ENCODING, CONTENT_TYPE},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
pub use server::HttpServer;
use tokio_tungstenite::tungstenite::handshake::server::create_response_with_body;

use crate::{
    Action, ApiError, Backend, Create, Exec, Identity, Lifecycle,
    middleware::{Output, State, json_response},
};
const BAD_REQUEST: ApiError = ApiError::new(400, "invalid_argument");

fn segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

pub(crate) fn runner_operation(path: &str) -> Option<&'static str> {
    // Resolve the exact private path before the Box router accepts aliases.
    const ACTIONS: [&str; 11] = [
        "drain/stop",
        "drain/inspect",
        "drain/resume",
        "drain/retire",
        "drain/removed",
        "release/inventory",
        "release/capacity",
        "release/stop",
        "release/probe",
        "release/resume",
        "release/verify-image",
    ];
    let operation = path.strip_prefix("/internal/runner/")?;
    ACTIONS.into_iter().find(|name| *name == operation)
}

pub(crate) async fn runner_body(
    request: Request<Incoming>,
    limit: usize,
) -> Result<Bytes, ApiError> {
    if request.method() != "POST"
        || request.uri().query().is_some()
        || request
            .headers()
            .get_all(CONTENT_TYPE)
            .iter()
            .nth(1)
            .is_some()
    {
        return Err(BAD_REQUEST);
    }
    json_bytes(request, limit, false).await
}

async fn json_bytes(
    request: Request<Incoming>,
    limit: usize,
    optional: bool,
) -> Result<Bytes, ApiError> {
    let json = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        });
    if request.headers().contains_key(CONTENT_ENCODING) {
        return Err(ApiError::new(415, "unsupported_encoding"));
    }
    let bytes = Limited::new(request.into_body(), limit)
        .collect()
        .await
        .map_err(|_| ApiError::new(413, "request_too_large"))?
        .to_bytes();
    if optional && bytes.is_empty() {
        return Ok(Bytes::from_static(b"{}"));
    }
    if !json {
        return Err(ApiError::new(415, "expected_json"));
    }
    Ok(bytes)
}

async fn body(request: Request<Incoming>, limit: usize, optional: bool) -> Result<Value, ApiError> {
    let bytes = json_bytes(request, limit, optional).await?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| BAD_REQUEST)?;
    if !body.is_object() {
        return Err(BAD_REQUEST);
    }
    Ok(body)
}

pub(crate) async fn route<B: Backend>(
    state: State<B>,
    mut request: Request<Incoming>,
    who: Identity,
    audit: &mut crate::audit::RequestAudit,
) -> Result<Output, ApiError> {
    let path = request.uri().path().to_owned();
    let uri = path
        .strip_prefix("/api/")
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or(&path);
    let fields: Vec<_> = uri.split('/').collect();
    let fields = match fields.as_slice() {
        ["v1", "boxes", tail @ ..] => tail,
        ["v1", prefix, "boxes", tail @ ..] if *prefix == who.org_id => tail,
        ["v1", "config"] if request.method() == "GET" => {
            return Ok(json_response(
                200,
                json!({"capabilities":{"sync_exec_enabled":B::SYNC_EXEC}}),
            ));
        }
        _ => return Err(ApiError::new(404, "not_found")),
    };
    let mut keys = request.headers().get_all("idempotency-key").iter();
    let key = keys
        .next()
        .map(|v| v.to_str().map_err(|_| BAD_REQUEST))
        .transpose()?;
    if keys.next().is_some()
        || key.is_some_and(|k| k.len() != 36 || uuid::Uuid::parse_str(k).is_err())
    {
        return Err(BAD_REQUEST);
    }
    let traceparent = request
        .headers()
        .get("traceparent")
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let limit = state.limits.bytes;
    match (request.method().as_str(), fields) {
        ("POST", []) => {
            audit.action = "create";
            let keyed = key.is_some();
            let operation_id =
                cp_contracts::scheduling::operation_id(&who.org_id, &who.caller_id, key)
                    .map_err(|_| BAD_REQUEST)?;
            audit.operation_id = Some(operation_id.clone());
            let query = request.uri().query().unwrap_or("").to_owned();
            let body = body(request, limit, false).await?;
            let request_hash = replay::fingerprint(&query, &body)?;
            let created = state
                .backend
                .create(
                    who,
                    Create {
                        operation_id,
                        keyed,
                        request_hash,
                        body,
                        traceparent,
                    },
                )
                .await?;
            audit.box_id = created["box_id"]
                .as_str()
                .filter(|id| segment(id))
                .map(str::to_owned);
            Ok(json_response(201, created))
        }
        ("POST", [id, "exec"]) if segment(id) => {
            audit.action = "exec";
            audit.box_id = Some((*id).to_owned());
            let body = body(request, limit, false).await?;
            if !body["command"].as_str().is_some_and(|c| !c.is_empty()) {
                return Err(BAD_REQUEST);
            }
            let sync = body["sync"] == true;
            if sync && body["tty"] == true {
                return Err(BAD_REQUEST);
            }
            let output = state
                .backend
                .exec(who, id.to_string(), Exec { body, traceparent })
                .await?;
            Ok(json_response(if sync { 200 } else { 201 }, output))
        }
        ("POST", [id, "stop" | "start"]) | ("GET" | "DELETE", [id]) if segment(id) => {
            let (action, name) = match (request.method().as_str(), fields) {
                ("GET", _) => (Action::Get, "get"),
                ("DELETE", _) => (Action::Delete, "delete"),
                (_, [_, "start"]) => (Action::Start, "start"),
                _ => (Action::Stop, "stop"),
            };
            audit.action = name;
            audit.box_id = Some((*id).to_owned());
            let force = match (action, request.uri().query()) {
                (_, None | Some("")) | (Action::Delete, Some("force=false")) => false,
                (Action::Delete, Some("force=true")) => true,
                _ => return Err(BAD_REQUEST),
            };
            let operation_id = replay::operation_id(&who, name, key)?;
            if action != Action::Get {
                audit.operation_id = Some(operation_id.clone());
            }
            if body(request, limit, true).await? != json!({}) {
                return Err(BAD_REQUEST);
            }
            let change = Lifecycle {
                action,
                force,
                operation_id,
                traceparent,
                request_hash: replay::fingerprint("", &json!([name, id, force]))?,
            };
            let result = state.backend.lifecycle(who, id.to_string(), change).await?;
            if action == Action::Delete {
                let mut response =
                    http::Response::new(http_body_util::Either::Left(Full::<Bytes>::default()));
                *response.status_mut() = http::StatusCode::NO_CONTENT;
                return Ok(response);
            }
            Ok(json_response(200, result))
        }
        ("GET", [id, "executions", exec, "attach"]) if segment(id) && segment(exec) => {
            audit.action = "attach";
            audit.box_id = Some((*id).to_owned());
            if key.is_some() {
                return Err(BAD_REQUEST);
            }
            let permit = state
                .upgrades
                .try_acquire_owned()
                .map_err(|_| ApiError::new(429, "attach_limit"))?;
            let response = create_response_with_body(&request, || {
                http_body_util::Either::Left(Full::<Bytes>::default())
            })
            .map_err(|_| BAD_REQUEST)?;
            let mut upstream = state
                .backend
                .attach(who, id.to_string(), exec.to_string())
                .await?;
            let upgrade = hyper::upgrade::on(&mut request);
            state.tunnels.spawn(async move{
                let _permit=permit;
                tokio::select! {
                    _=state.stop.cancelled()=>{},
                    _=async move{
                        if let Ok(client)=upgrade.await {
                            let _=tokio::io::copy_bidirectional(&mut TokioIo::new(client),&mut upstream).await;
                        }
                    }=>{},
                }
            });
            Ok(response)
        }
        _ => Err(ApiError::new(404, "not_found")),
    }
}
