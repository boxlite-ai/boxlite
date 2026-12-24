//! Length-prefixed protobuf for both sides of a tarpc channel.
use std::io;

use bytes::BytesMut;
use cp_contracts::dispatch::Dispatch;
use cp_contracts::rpc::{Call, Reply, decode_call, decode_reply, encode_call, encode_reply};
use tarpc::{ClientMessage, Response};
use tokio_util::codec::{Decoder, Encoder, LengthDelimitedCodec};

pub(crate) struct Codec<R, W> {
    frames: LengthDelimitedCodec,
    decode: fn(&[u8]) -> io::Result<R>,
    encode: fn(W) -> io::Result<Vec<u8>>,
}

fn frames(max: usize) -> LengthDelimitedCodec {
    LengthDelimitedCodec::builder()
        .max_frame_length(max)
        .new_codec()
}

pub(crate) fn client(max: usize) -> Codec<Response<Reply>, ClientMessage<Call>> {
    Codec {
        frames: frames(max),
        decode: decode_reply,
        encode: encode_call,
    }
}

pub(crate) fn dispatch_client<D: Dispatch>(
    max: usize,
) -> Codec<Response<D::Reply>, ClientMessage<D>> {
    Codec {
        frames: frames(max),
        encode: D::encode,
        decode: D::decode_response,
    }
}
pub(crate) fn dispatch_server<D: Dispatch>(
    max: usize,
) -> Codec<ClientMessage<D>, Response<D::Reply>> {
    Codec {
        frames: frames(max),
        decode: D::decode,
        encode: D::encode_response,
    }
}

pub(crate) fn server(max: usize) -> Codec<ClientMessage<Call>, Response<Reply>> {
    Codec {
        frames: frames(max),
        decode: decode_call,
        encode: encode_reply,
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
        self.frames.encode((self.encode)(message)?.into(), dst)
    }
}
