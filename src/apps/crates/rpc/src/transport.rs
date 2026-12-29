//! Length-prefixed protobuf for both sides of a tarpc channel.
use std::io;

use bytes::BytesMut;
use cp_contracts::dispatch::{Dispatch, EXEC_REPLY_BYTES, RunnerRequest, RunnerResponse};
use cp_contracts::rpc::{Call, Reply, decode_call, decode_reply, encode_call, encode_reply};
use tarpc::{ClientMessage, Response};
use tokio_util::codec::{Decoder, Encoder, LengthDelimitedCodec};

pub(crate) struct Codec<R, W> {
    frames: LengthDelimitedCodec,
    write_limit: usize,
    decode: fn(&[u8]) -> io::Result<R>,
    encode: fn(W) -> io::Result<Vec<u8>>,
    exec_reply: fn(&W) -> bool,
}

fn frames(max: usize) -> LengthDelimitedCodec {
    LengthDelimitedCodec::builder()
        .max_frame_length(max)
        .new_codec()
}

pub(crate) fn client(max: usize) -> Codec<Response<Reply>, ClientMessage<Call>> {
    Codec {
        frames: frames(max),
        write_limit: max,
        decode: decode_reply,
        encode: encode_call,
        exec_reply: |_| false,
    }
}

pub(crate) fn dispatch_client<D: Dispatch>(
    max: usize,
) -> Codec<Response<D::Reply>, ClientMessage<D>> {
    Codec {
        frames: frames(max),
        write_limit: max,
        encode: D::encode,
        decode: D::decode_response,
        exec_reply: |_| false,
    }
}

/// Only the private execution client may read a large response. Its outbound
/// frame limit remains identical to the ordinary dispatch client's limit.
pub(crate) fn exec_client(
    max: usize,
) -> Codec<Response<RunnerResponse>, ClientMessage<RunnerRequest>> {
    let mut codec = dispatch_client::<RunnerRequest>(max);
    codec.frames = frames(EXEC_REPLY_BYTES);
    codec
}
pub(crate) fn dispatch_server<D: Dispatch>(
    max: usize,
) -> Codec<ClientMessage<D>, Response<D::Reply>> {
    Codec {
        frames: frames(max),
        write_limit: max,
        decode: D::decode,
        encode: D::encode_response,
        exec_reply: |r| r.message.as_ref().is_ok_and(D::exec_reply),
    }
}

pub(crate) fn server(max: usize) -> Codec<ClientMessage<Call>, Response<Reply>> {
    Codec {
        frames: frames(max),
        write_limit: max,
        decode: decode_call,
        encode: encode_reply,
        exec_reply: |_| false,
    }
}

impl<R, W> Decoder for Codec<R, W> {
    type Item = R;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> io::Result<Option<R>> {
        self.frames
            .decode(src)?
            .map(|frame| (self.decode)(&frame))
            .transpose()
    }
}

impl<R, W> Encoder<W> for Codec<R, W> {
    type Error = io::Error;

    fn encode(&mut self, message: W, dst: &mut BytesMut) -> io::Result<()> {
        let limit = if (self.exec_reply)(&message) {
            EXEC_REPLY_BYTES
        } else {
            self.write_limit
        };
        if limit == self.frames.max_frame_length() {
            self.frames.encode((self.encode)(message)?.into(), dst)
        } else {
            frames(limit).encode((self.encode)(message)?.into(), dst)
        }
    }
}
