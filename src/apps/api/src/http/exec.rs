use super::*;
use crate::{
    Boxes,
    app::boxes::exec::{self, Failure, Origin, Payload},
    audit::{Audit, RequestAudit},
};
use cp_contracts::dispatch::{SessionAction, SessionRequest};
use http::{HeaderMap, header::AUTHORIZATION};
use http_body_util::Either;
use hyper::body::Frame;
use std::{
    convert::Infallible,
    io::{self, Read},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::OwnedSemaphorePermit,
    time::{Instant, Sleep, timeout_at},
};
use uuid::Uuid;

const MAX_BODY: usize = 100 * 1024;
const UNAUTHORIZED: ApiError = ApiError::new(401, "unauthenticated");
const MEDIA: ApiError = ApiError::new(415, "unsupported");
const TOO_BIG: ApiError = ApiError::new(413, "invalid_argument");
const BUSY: ApiError = ApiError::new(429, "resource_exhausted");
const TIMEOUT: ApiError = ApiError::new(504, "timeout");

pub(crate) struct Target {
    name: String,
    prefix: Option<String>,
    route: Route,
    id: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Get,
    Exec,
    Attach,
    List,
    Status,
    Signal,
    Resize,
    Kill,
}

impl Route {
    fn action(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Exec => "exec",
            Self::Attach => "attach",
            Self::List => "list_executions",
            Self::Status => "get_execution",
            Self::Signal => "signal_execution",
            Self::Resize => "resize_execution",
            Self::Kill => "kill_execution",
        }
    }
    fn session(self, query: &str, body: &Value) -> Result<SessionAction, ApiError> {
        Ok(match self {
            Self::Attach => SessionAction::Attach(match query {
                "" | "stdin=1" | "stdin=true" => true,
                "stdin=0" | "stdin=false" => false,
                _ => return Err(BAD_REQUEST),
            }),
            Self::Signal => SessionAction::Signal(
                body["signal"]
                    .as_i64()
                    .and_then(|n| n.try_into().ok())
                    .ok_or(BAD_REQUEST)?,
            ),
            Self::Resize => SessionAction::Resize(
                serde::Deserialize::deserialize(body).map_err(|_| BAD_REQUEST)?,
            ),
            Self::List => SessionAction::List(()),
            Self::Status => SessionAction::Status(()),
            Self::Kill => SessionAction::Kill(()),
            _ => return Err(BAD_REQUEST),
        })
    }
}

pub(crate) fn target(req: &Request<Incoming>) -> Option<Target> {
    let path = req.uri().path();
    let mut fields = path
        .strip_prefix("/api/")
        .or_else(|| path.strip_prefix('/'))?
        .strip_prefix("v1/")?
        .split('/');
    let prefix = match fields.next()? {
        "boxes" => None,
        org if fields.next() == Some("boxes") => Some(org),
        _ => return None,
    };
    let name = fields.next()?;
    let (route, id) = match (req.method().as_str(), fields.next(), fields.next()) {
        ("POST", Some("exec"), None) => (Route::Exec, None),
        ("GET", None, None) => (Route::Get, None),
        ("GET", Some("attach"), None) => (Route::Attach, None),
        ("GET", Some("executions"), None) => (Route::List, None),
        (method, Some("executions"), Some(id)) => {
            let route = match (method, fields.next(), fields.next()) {
                ("GET", None, None) => Route::Status,
                ("DELETE", None, None) => Route::Kill,
                ("GET", Some("attach"), None) => Route::Attach,
                ("POST", Some("signal"), None) => Route::Signal,
                ("POST", Some("resize"), None) => Route::Resize,
                _ => return None,
            };
            (route, Some(id.to_owned()))
        }
        _ => return None,
    };
    Some(Target {
        name: name.into(),
        prefix: prefix.map(str::to_owned),
        route,
        id,
    })
}

fn single<'a>(headers: &'a HeaderMap, key: &str) -> Result<Option<&'a str>, ApiError> {
    let mut values = headers.get_all(key).iter();
    let first = values
        .next()
        .map(|v| v.to_str().map_err(|_| BAD_REQUEST))
        .transpose()?;
    if values.next().is_some() {
        return Err(BAD_REQUEST);
    }
    Ok(first)
}

fn decode(input: &str) -> Result<String, ApiError> {
    let value = percent_encoding::percent_decode_str(input)
        .decode_utf8()
        .map_err(|_| BAD_REQUEST)?;
    if value.is_empty()
        || value.len() > 128
        || matches!(value.as_ref(), "." | "..")
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err(BAD_REQUEST);
    }
    Ok(value.into_owned())
}

async fn parse_body(headers: &HeaderMap, incoming: Incoming) -> Result<Value, ApiError> {
    let mut mime = single(headers, CONTENT_TYPE.as_str())?
        .unwrap_or("")
        .split(';');
    if !mime
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return Err(BAD_REQUEST);
    }
    for param in mime {
        if let Some((key, value)) = param.trim().split_once('=')
            && key.eq_ignore_ascii_case("charset")
            && !value.trim_matches('"').eq_ignore_ascii_case("utf-8")
        {
            return Err(MEDIA);
        }
    }
    let encoding = single(headers, CONTENT_ENCODING.as_str())?.unwrap_or("identity");
    let bytes = Limited::new(incoming, MAX_BODY + 1024)
        .collect()
        .await
        .map_err(|_| TOO_BIG)?
        .to_bytes();
    let mut output = Vec::new();
    let decoded = match encoding.to_ascii_lowercase().as_str() {
        "identity" => &bytes[..],
        "gzip" | "deflate" => {
            let decoder: Box<dyn Read + Send + '_> = if encoding.eq_ignore_ascii_case("gzip") {
                Box::new(flate2::read::MultiGzDecoder::new(&bytes[..]))
            } else {
                Box::new(flate2::read::ZlibDecoder::new(&bytes[..]))
            };
            decoder
                .take(MAX_BODY as u64 + 1)
                .read_to_end(&mut output)
                .map_err(|_| BAD_REQUEST)?;
            &output[..]
        }
        _ => return Err(MEDIA),
    };
    if decoded.len() > MAX_BODY {
        return Err(TOO_BIG);
    }
    serde_json::from_slice(decoded.strip_prefix(b"\xef\xbb\xbf").unwrap_or(decoded))
        .map_err(|_| BAD_REQUEST)
}

pub(crate) async fn serve<B: Backend>(
    boxes: &Boxes,
    state: &State<B>,
    mut request: Request<Incoming>,
    target: Target,
    audit: &mut RequestAudit,
) -> Output {
    let start = Instant::now();
    let path = request.uri().path().to_string();
    let route = target.route;
    audit.action = route.action();
    let mut traceparent = String::new();
    if route != Route::Get {
        let details = audit.execution.get_or_insert_default();
        details.stage = "admission";
        if let Ok(Some(header)) = single(request.headers(), "traceparent")
            && let Some(id) = cp_common::telemetry::trace_id(header)
        {
            details.trace_id = Some(id);
            traceparent = header.to_owned();
        }
    }
    let work = async {
        if state.stop.is_cancelled() {
            return Err(Failure::from(ApiError::new(503, "upstream_unavailable")));
        }
        let _slot = state.slots.try_acquire().map_err(|_| BUSY)?;
        let permit = if route == Route::Exec {
            Some(
                state
                    .exec_slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| BUSY)?,
            )
        } else {
            None
        };
        let upgrade = if route == Route::Attach {
            let response =
                create_response_with_body(&request, || Either::Left(Full::<Bytes>::default()))
                    .map_err(|_| BAD_REQUEST)?;
            Some((response, hyper::upgrade::on(&mut request)))
        } else {
            None
        };
        let (parts, incoming) = request.into_parts();
        let headers = &parts.headers;
        let payload = if route == Route::Exec {
            timeout_at(
                start + Duration::from_secs(5),
                parse_body(headers, incoming),
            )
            .await
            .map_err(|_| TIMEOUT)??
        } else if upgrade.is_some() {
            Value::Null
        } else {
            if parts.uri.query().is_some_and(|q| !q.is_empty()) {
                return Err(BAD_REQUEST.into());
            }
            body(
                Request::from_parts(parts.clone(), incoming),
                state.limits.bytes,
                true,
            )
            .await?
        };
        let token = single(headers, AUTHORIZATION.as_str())
            .ok()
            .flatten()
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))
            .ok_or(UNAUTHORIZED)?;
        let prefix = target.prefix.as_deref().map(decode).transpose()?;
        let org = prefix
            .filter(|s| s != "default")
            .map(|s| Uuid::parse_str(&s).map_err(|_| ApiError::new(403, "permission_denied")))
            .transpose()?;
        let name = decode(&target.name)?;
        let key = single(headers, "idempotency-key").and_then(|v| {
            v.map(|k| {
                if k.len() != 36 || Uuid::parse_str(k).is_err() {
                    return Err(BAD_REQUEST);
                }
                Ok(k.to_string())
            })
            .transpose()
        });
        if !matches!(route, Route::Get | Route::Exec) {
            let main = target.id.is_none();
            let session = SessionRequest {
                execution_id: target
                    .id
                    .as_deref()
                    .map(decode)
                    .transpose()?
                    .unwrap_or_default(),
                action: Some(route.session(parts.uri.query().unwrap_or_default(), &payload)?),
            };
            let permit = upgrade
                .as_ref()
                .map(|_| {
                    state
                        .upgrades
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| ApiError::new(429, "attach_limit"))
                })
                .transpose()?;
            let req = exec::Request {
                name,
                org,
                token: token.into(),
                body: payload,
                key,
                start,
                traceparent,
                query: String::new(),
            };
            let (id, link) = match boxes.session(req, session, audit).await? {
                exec::SessionReply::Data(value) => return Ok(json_response(200, value)),
                exec::SessionReply::Empty => {
                    return Ok(http::Response::builder()
                        .status(204)
                        .body(Either::Left(Full::default()))
                        .unwrap());
                }
                exec::SessionReply::Attach(id, link) => (id, link),
            };
            let (mut response, upgraded) = upgrade.ok_or(BAD_REQUEST)?;
            if main {
                response.headers_mut().insert(
                    "x-boxlite-execution-id",
                    id.parse().map_err(|_| BAD_REQUEST)?,
                );
            }
            let stop = state.stop.clone();
            state.tunnels.spawn(async move {
                let _permit = permit;
                tokio::select! {
                    _ = stop.cancelled() => {},
                    _ = async move {
                        if let Ok(client) = upgraded.await { link.relay(TokioIo::new(client)).await; }
                    } => {},
                }
            });
            audit.execution.get_or_insert_default().stage = "attached";
            return Ok(response);
        }
        let Some(permit) = permit else {
            key?;
            if payload != json!({}) {
                return Err(BAD_REQUEST.into());
            }
            let result = boxes.get_target(token, org, &name, audit).await?;
            return Ok(json_response(200, result));
        };
        let req = exec::Request {
            name,
            org,
            token: token.into(),
            body: payload,
            key,
            start,
            traceparent,
            query: parts.uri.query().unwrap_or_default().into(),
        };
        let response = boxes.execute(req, audit).await?;
        let status = match &response.payload {
            Payload::Json { status, .. } => *status,
            Payload::Output(_) => 200,
        };
        Ok(http::Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Either::Right(Body::new(response, permit, status)))
            .unwrap())
    };
    let result = timeout_at(
        start
            + if route == Route::Exec {
                Duration::from_secs(325)
            } else {
                state.limits.timeout
            },
        work,
    )
    .await;
    if let Some(details) = &mut audit.execution {
        details.elapsed_ms = start.elapsed().as_millis() as u64;
    }
    match result {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => failure(error, &path, audit),
        Err(_) => failure(TIMEOUT.into(), &path, audit),
    }
}

fn failure(mut err: Failure, path: &str, audit: &mut RequestAudit) -> Output {
    if err.status == 401 {
        err = UNAUTHORIZED.into();
    }
    if err.status == 403 && err.code == "forbidden" {
        err.code = "permission_denied";
    }
    let get = audit.execution.is_none();
    if let Some(details) = &mut audit.execution {
        details.error_code = Some(err.code);
    } else if err.code != "invalid_state" {
        err.message = err.code.into();
    }
    let title = http::StatusCode::from_u16(err.status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Error");
    let mut value = json!({"error":title,"message":err.message,"code":err.code});
    if (get || matches!(err.origin, Origin::Readiness | Origin::Transition))
        && let Some(id) = &audit.box_id
    {
        value["boxId"] = id.clone().into();
    }
    if err.origin == Origin::Readiness {
        value["recoverable"] = false.into();
    }
    if err.origin != Origin::Runner {
        value["path"] = path.into();
        value["statusCode"] = err.status.into();
        let now = chrono::Utc::now();
        value["timestamp"] = if get {
            now.to_rfc3339()
        } else {
            now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }
        .into();
    }
    let mut response = json_response(err.status, value);
    if audit.action == "attach" {
        response.headers_mut().insert(
            "x-boxlite-error-code",
            http::HeaderValue::from_static(err.code),
        );
    }
    if err.status == 401 {
        response
            .headers_mut()
            .insert("www-authenticate", "Bearer".parse().unwrap());
    }
    if err.status == 503
        && (get
            || matches!(
                err.code,
                "upstream_unavailable"
                    | "engine_unavailable"
                    | "database_error"
                    | "idempotency_storage_unavailable"
            ))
    {
        response
            .headers_mut()
            .insert("retry-after", "5".parse().unwrap());
    }
    response
}

struct Window {
    timer: Pin<Box<Sleep>>,
    status: u16,
    _permits: [OwnedSemaphorePermit; 3],
    audit: Option<(Audit, RequestAudit)>,
}

impl Window {
    fn record(&mut self, write: &'static str) {
        if let Some((sink, mut request)) = self.audit.take() {
            if let Some(exec) = &mut request.execution {
                exec.response_write = Some(write);
            }
            // A partial response can already have sent its success header.
            sink.record(request, self.status);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.record("incomplete");
    }
}

/// HTTP/1 serializes replies. Retain the budget through the final socket
/// flush, including when hyper stops polling a body because the peer stalls.
#[derive(Default)]
pub(super) struct WriteState {
    window: Mutex<Option<Window>>,
    last: AtomicBool,
    active: AtomicBool,
}

impl WriteState {
    pub(super) fn expired(&self, cx: &mut Context<'_>) -> bool {
        self.active.load(Ordering::Acquire)
            && self
                .window
                .lock()
                .unwrap()
                .as_mut()
                .is_some_and(|w| w.timer.as_mut().poll(cx).is_ready())
    }
}

pub(super) struct Socket<S>(pub S, pub Arc<WriteState>);
impl<S: AsyncRead + Unpin> AsyncRead for Socket<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Socket<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.0).poll_flush(cx);
        if result.is_ready() && self.1.last.swap(false, Ordering::AcqRel) {
            let window = self.1.window.lock().unwrap().take();
            self.1.active.store(false, Ordering::Release);
            if let Some(mut window) = window
                && matches!(result, Poll::Ready(Ok(())))
            {
                window.record("flushed");
            }
        }
        result
    }
}

pub(crate) struct Body {
    payload: Payload,
    phase: u8,
    offset: usize,
    window: Option<Window>,
    state: Option<Arc<WriteState>>,
}
impl Body {
    fn new(response: exec::Response, slot: OwnedSemaphorePermit, status: u16) -> Self {
        let [connection, memory] = response.permits;
        let window = Window {
            status,
            timer: Box::pin(tokio::time::sleep_until(response.deadline)),
            _permits: [slot, connection, memory],
            audit: None,
        };
        Self {
            payload: response.payload,
            phase: 0,
            offset: 0,
            window: Some(window),
            state: None,
        }
    }
    pub(crate) fn audit_on_write(&mut self, sink: Audit, request: RequestAudit) {
        self.window.as_mut().expect("body not armed").audit = Some((sink, request));
    }

    pub(super) fn arm(&mut self, state: Arc<WriteState>) {
        *state.window.lock().unwrap() = self.window.take();
        state.last.store(false, Ordering::Release);
        state.active.store(true, Ordering::Release);
        self.state = Some(state);
    }
    fn chunk(&mut self) -> Option<Bytes> {
        if self.phase == 4 {
            return None;
        }
        let Payload::Output(out) = &self.payload else {
            self.phase = 4;
            let Payload::Json { body: bytes, .. } = &self.payload else {
                unreachable!()
            };
            return Some(bytes.clone());
        };
        if self.phase == 0 {
            self.phase = 1;
            return Some(format!("{{\"exit_code\":{},\"stdout\":\"", out.exit_code).into());
        }
        let text = match self.phase {
            1 => out.stdout.as_str(),
            2 => out.stderr.as_str(),
            _ => out.error_message.as_deref().unwrap_or_default(),
        };
        if self.offset < text.len() {
            let mut end = (self.offset + 8192).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let chunk = Bytes::from(serde_json::to_vec(&text[self.offset..end]).unwrap());
            self.offset = end;
            return Some(chunk.slice(1..chunk.len() - 1));
        }
        if self.phase == 1 {
            self.phase = 2;
            self.offset = 0;
            return Some(Bytes::from_static(b"\",\"stderr\":\""));
        }
        if self.phase == 3 {
            self.phase = 4;
            return Some(Bytes::from_static(b"\"}"));
        }
        let mut tail = format!(
            "\",\"stdout_truncated\":{},\"stderr_truncated\":{}",
            out.stdout_truncated, out.stderr_truncated
        );
        if out.error_message.is_some() {
            self.phase = 3;
            self.offset = 0;
            tail.push_str(",\"error_message\":\"");
        } else {
            self.phase = 4;
            tail.push('}');
        }
        Some(tail.into())
    }
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let next = self.chunk();
        if self.phase == 4
            && let Some(state) = &self.state
        {
            state.last.store(true, Ordering::Release);
        }
        Poll::Ready(next.map(|b| Ok(Frame::data(b))))
    }
    fn is_end_stream(&self) -> bool {
        self.phase == 4
    }
}
