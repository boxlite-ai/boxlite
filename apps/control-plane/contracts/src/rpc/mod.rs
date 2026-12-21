//! Each length-delimited frame contains one Call or Reply. No secondary serializer.
mod messages;
pub use messages::*;
use prost::Message;
use std::{
    io::{self, ErrorKind},
    time::{Duration, Instant},
};
use tarpc::{ClientMessage, Request, Response, ServerError, context, trace};

impl tarpc::RequestName for Call {
    fn name(&self) -> &str {
        match self.method() {
            Method::Unspecified => "Unspecified",
            Method::Submit => "Submit",
            Method::Events => "Events",
            Method::GetResults => "GetResults",
            Method::ReportCapacity => "ReportCapacity",
            Method::Control => "Control",
            Method::Exec => "Exec",
            Method::Stop => "Stop",
            Method::Register => "Register",
            Method::ListInventory => "ListInventory",
        }
    }
}
fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid control-plane frame")
}
impl From<trace::Context> for Trace {
    fn from(c: trace::Context) -> Self {
        Self {
            trace_id: u128::from(c.trace_id).to_be_bytes().to_vec(),
            span_id: c.span_id.into(),
            sampled: c.sampling_decision == trace::SamplingDecision::Sampled,
        }
    }
}
impl TryFrom<Trace> for trace::Context {
    type Error = io::Error;
    fn try_from(t: Trace) -> io::Result<Self> {
        Ok(Self {
            trace_id: u128::from_be_bytes(t.trace_id.try_into().map_err(|_| invalid())?).into(),
            span_id: t.span_id.into(),
            sampling_decision: if t.sampled {
                trace::SamplingDecision::Sampled
            } else {
                trace::SamplingDecision::Unsampled
            },
        })
    }
}
fn validate(call: &Call) -> io::Result<()> {
    if call.method() == Method::Unspecified {
        return Err(invalid());
    }
    Ok(())
}
pub fn encode_call(msg: ClientMessage<Call>) -> io::Result<Vec<u8>> {
    let frame = match msg {
        ClientMessage::Request(Request {
            context,
            id,
            mut message,
        }) => {
            validate(&message)?;
            message.request_id = id;
            message.timeout_ms = context
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .try_into()
                .map_err(|_| invalid())?;
            message.trace = Some(context.trace_context.into());
            message.cancel = false;
            message
        }
        ClientMessage::Cancel {
            trace_context,
            request_id,
        } => Call {
            cancel: true,
            trace: Some(trace_context.into()),
            request_id,
            ..Default::default()
        },
        _ => return Err(invalid()),
    };
    Ok(frame.encode_to_vec())
}
pub fn decode_call(bytes: &[u8]) -> io::Result<ClientMessage<Call>> {
    let mut message = Call::decode(bytes)?;
    let mut context = context::current();
    context.trace_context = message
        .trace
        .take()
        .map(TryInto::try_into)
        .transpose()?
        .unwrap_or_default();
    let id = std::mem::take(&mut message.request_id);
    if message.cancel {
        if message.method != 0 || !message.items.is_empty() {
            return Err(invalid());
        }
        return Ok(ClientMessage::Cancel {
            trace_context: context.trace_context,
            request_id: id,
        });
    }
    validate(&message)?;
    context.deadline = Instant::now()
        .checked_add(Duration::from_millis(std::mem::take(
            &mut message.timeout_ms,
        )))
        .ok_or_else(invalid)?;
    Ok(ClientMessage::Request(Request {
        context,
        id,
        message,
    }))
}
pub fn encode_reply(response: Response<Reply>) -> io::Result<Vec<u8>> {
    let mut reply = match response.message {
        Ok(mut r) => {
            r.server_error = 0;
            r
        }
        Err(err) => Reply {
            server_error: match err.kind {
                ErrorKind::WouldBlock => 1,
                ErrorKind::TimedOut => 2,
                ErrorKind::InvalidInput => 3,
                _ => 4,
            },
            ..Default::default()
        },
    };
    reply.request_id = response.request_id;
    Ok(reply.encode_to_vec())
}
pub fn decode_reply(bytes: &[u8]) -> io::Result<Response<Reply>> {
    let mut r = Reply::decode(bytes)?;
    let request_id = std::mem::take(&mut r.request_id);
    let message = if r.server_error == 0 {
        Ok(r)
    } else {
        Err(ServerError::new(
            match r.server_error {
                1 => ErrorKind::WouldBlock,
                2 => ErrorKind::TimedOut,
                3 => ErrorKind::InvalidInput,
                _ => ErrorKind::Other,
            },
            "remote RPC failure".into(),
        ))
    };
    Ok(Response {
        request_id,
        message,
    })
}
impl Item {
    pub fn supported_by(&self, capabilities: &[String]) -> bool {
        self.required_caps
            .iter()
            .all(|c| !c.is_empty() && capabilities.contains(c))
    }
}
