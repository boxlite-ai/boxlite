use super::*;
use std::{
    io,
    time::{Duration, Instant},
};
use tarpc::{ClientMessage, Request, RequestName, Response, ServerError, context};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
impl RequestName for RunnerRequest {
    fn name(&self) -> &str {
        use runner_request::Msg::*;
        match self.msg {
            Some(Submit(_)) => "Submit",
            Some(PollRunner(_)) => "PollRunner",
            Some(QueryOperationProgress(_)) => "QueryOperationProgress",
            Some(ConfirmResult(_)) => "ConfirmResult",
            Some(ConfirmResults(_)) => "ConfirmResults",
            Some(CloseAttempt(_)) => "CloseAttempt",
            Some(ListInstances(_)) => "ListInstances",
            Some(ListUnconfirmedResults(_)) => "ListUnconfirmedResults",
            Some(Exec(_)) => "Exec",
            None => "Unknown",
        }
    }
}
impl RequestName for ControlPlaneRequest {
    fn name(&self) -> &str {
        use control_plane_request::Msg::*;
        match self.msg {
            Some(RegisterRunner(_)) => "RegisterRunner",
            Some(ReportCapacityEvents(_)) => "ReportCapacityEvents",
            Some(ReportImageDigest(_)) => "ReportImageDigest",
            None => "Unknown",
        }
    }
}

/// Each connection has one fixed direction. Reject frames containing both
/// directions, including cancellations carrying an embedded request.
pub trait Dispatch: RequestName + Send + Unpin + Sized + 'static {
    fn exec_limit(&self) -> Option<u32>;
    fn exec_reply(reply: &Self::Reply) -> bool;
    type Reply: Send + Unpin + 'static;
    fn wrap(self) -> WireRequest;
    fn extract(frame: WireRequest) -> io::Result<Self>;
    fn reply(message: Self::Reply) -> WireResponse;
    fn response(frame: WireResponse) -> io::Result<Self::Reply>;

    fn encode(msg: ClientMessage<Self>) -> io::Result<Vec<u8>> {
        let frame = match msg {
            ClientMessage::Request(Request {
                context,
                id,
                message,
            }) => WireRequest {
                request_id: id,
                trace: Some(context.trace_context.into()),
                timeout_ms: context
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .try_into()
                    .map_err(|_| invalid())?,
                ..message.wrap()
            },
            ClientMessage::Cancel {
                request_id,
                trace_context,
            } => WireRequest {
                request_id,
                cancel: true,
                trace: Some(trace_context.into()),
                ..Default::default()
            },
            _ => return Err(invalid()),
        };
        Ok(frame.encode_to_vec())
    }
    fn decode(bytes: &[u8]) -> io::Result<ClientMessage<Self>> {
        let mut f = WireRequest::decode(bytes)?;
        let mut ctx = context::current();
        if let Some(t) = f.trace.take() {
            ctx.trace_context = crate::rpc::Trace {
                trace_id: t.trace_id,
                span_id: t.span_id,
                sampled: t.sampled,
            }
            .try_into()?;
        }
        if f.cancel {
            if f.runner.is_some() || f.control_plane.is_some() {
                return Err(invalid());
            }
            return Ok(ClientMessage::Cancel {
                request_id: f.request_id,
                trace_context: ctx.trace_context,
            });
        }
        ctx.deadline = Instant::now()
            .checked_add(Duration::from_millis(f.timeout_ms))
            .ok_or_else(invalid)?;
        Ok(ClientMessage::Request(Request {
            context: ctx,
            id: f.request_id,
            message: Self::extract(f)?,
        }))
    }
    fn encode_response(r: Response<Self::Reply>) -> io::Result<Vec<u8>> {
        let mut f = match r.message {
            Ok(msg) => Self::reply(msg),
            Err(e) => WireResponse {
                server_error: match e.kind {
                    io::ErrorKind::WouldBlock => 1,
                    io::ErrorKind::TimedOut => 2,
                    io::ErrorKind::InvalidInput => 3,
                    _ => 4,
                },
                ..Default::default()
            },
        };
        f.request_id = r.request_id;
        Ok(f.encode_to_vec())
    }
    fn decode_response(bytes: &[u8]) -> io::Result<Response<Self::Reply>> {
        let f = WireResponse::decode(bytes)?;
        let request_id = f.request_id;
        let message = if f.server_error == 0 && f.error.is_empty() {
            Ok(Self::response(f)?)
        } else {
            Err(ServerError::new(
                match f.server_error {
                    1 => io::ErrorKind::WouldBlock,
                    2 => io::ErrorKind::TimedOut,
                    3 => io::ErrorKind::InvalidInput,
                    _ => io::ErrorKind::Other,
                },
                "remote dispatch failure".into(),
            ))
        };
        Ok(Response {
            request_id,
            message,
        })
    }
}
impl From<tarpc::trace::Context> for Trace {
    fn from(t: tarpc::trace::Context) -> Self {
        let t = crate::rpc::Trace::from(t);
        Self {
            trace_id: t.trace_id,
            span_id: t.span_id,
            sampled: t.sampled,
        }
    }
}
macro_rules! direction {
    ($req:ty,$resp:ty,$field:ident,$other:ident,$limit:expr,$large:expr) => {
        impl Dispatch for $req {
            fn exec_limit(&self) -> Option<u32> {
                ($limit)(self)
            }
            fn exec_reply(reply: &Self::Reply) -> bool {
                ($large)(reply)
            }
            type Reply = $resp;
            fn wrap(self) -> WireRequest {
                WireRequest {
                    $field: Some(self),
                    ..Default::default()
                }
            }
            fn extract(f: WireRequest) -> io::Result<Self> {
                f.$field.filter(|_| f.$other.is_none()).ok_or_else(invalid)
            }
            fn reply(msg: Self::Reply) -> WireResponse {
                WireResponse {
                    $field: Some(msg),
                    ..Default::default()
                }
            }
            fn response(f: WireResponse) -> io::Result<Self::Reply> {
                f.$field.filter(|_| f.$other.is_none()).ok_or_else(invalid)
            }
        }
    };
}
direction!(
    RunnerRequest,
    RunnerResponse,
    runner,
    control_plane,
    |req: &RunnerRequest| match &req.msg {
        Some(runner_request::Msg::Exec(r)) =>
            Some(r.command.as_ref().map_or(0, |c| c.max_output_bytes)),
        _ => None,
    },
    |r: &RunnerResponse| matches!(r.msg, Some(runner_response::Msg::Exec(_)))
);
direction!(
    ControlPlaneRequest,
    ControlPlaneResponse,
    control_plane,
    runner,
    |_| None,
    |_| false
);
