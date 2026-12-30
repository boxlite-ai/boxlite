//! Observe one RESP2 connection through API shutdown. Every command, including
//! client setup and pipelined reads, occupies one slot before the upstream write.
use super::{Test, Uuid, require};
use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, duplex},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
};

const PIPELINE: usize = 8 * 256 + 8;

#[path = "proxy_tests.rs"]
mod tests;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Ticket {
    connection: Uuid,
    sequence: usize,
}

pub(super) struct Mark {
    forwarded: oneshot::Sender<Ticket>,
    replied: oneshot::Sender<(Ticket, redis::Value)>,
}

pub(super) struct Receipt {
    forwarded: oneshot::Receiver<Ticket>,
    replied: oneshot::Receiver<(Ticket, redis::Value)>,
}

pub(super) fn receipt() -> (Mark, Receipt) {
    let (forwarded, sent) = oneshot::channel();
    let (replied, reply) = oneshot::channel();
    (
        Mark { forwarded, replied },
        Receipt {
            forwarded: sent,
            replied: reply,
        },
    )
}

pub(super) fn outcome(result: redis::Value, code: &[u8]) -> Test {
    require(
        matches!(result, redis::Value::BulkString(ref bytes) if bytes == code),
        "unexpected first script result",
    )
}

impl Receipt {
    pub(super) async fn verify(self, ticket: Ticket, code: &[u8]) -> Test {
        let sent = async {
            let seen = self
                .forwarded
                .await
                .map_err(|_| "missing forwarding notice")?;
            require(seen == ticket, "wrong forwarded ticket")
        };
        let reply = async {
            let (seen, result) = self.replied.await.map_err(|_| "missing script reply")?;
            require(seen == ticket, "wrong script ticket")?;
            outcome(result, code)
        };
        tokio::try_join!(sent, reply)?;
        Ok(())
    }
}

// The decoder can read ahead. Keep the unconsumed wire bytes so a partial
// final command cannot disappear when the API announces shutdown.
struct Wire<R> {
    input: R,
    pending: Vec<u8>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Wire<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let start = buf.filled().len();
        ready!(Pin::new(&mut self.input).poll_read(cx, buf))?;
        self.pending.extend_from_slice(&buf.filled()[start..]);
        Poll::Ready(Ok(()))
    }
}

type Slot = (Ticket, Option<oneshot::Sender<(Ticket, redis::Value)>>);

async fn requests(
    input: impl AsyncRead + Unpin,
    mut commands: impl AsyncWrite + Unpin,
    mut inspect: impl AsyncFnMut(Ticket, &[Vec<u8>]) -> Test<Option<Mark>>,
    slots: mpsc::Sender<Slot>,
    mut drain: oneshot::Receiver<()>,
    last: oneshot::Sender<usize>,
    connection: Uuid,
) -> Test<usize> {
    let mut api = Wire {
        input,
        pending: Vec::new(),
    };
    let mut decoder = Default::default();
    let mut count = 0;
    loop {
        let frame = tokio::select! {
            biased;
            result = redis::parse_redis_value_async(&mut decoder, &mut api) =>
                result.map_err(|_| "invalid request or early API EOF")?,
            signal = &mut drain => {
                signal?;
                require(api.pending.is_empty(), "partial command at drain")?;
                last.send(count).map_err(|_| "lost reply observer")?;
                return Ok(count);
            }
        };
        let args: Vec<Vec<u8>> = redis::from_redis_value(&frame).map_err(|_| "invalid command")?;
        let verb = std::str::from_utf8(args.first().ok_or("empty command")?)?;
        let packed = redis::cmd(verb).arg(&args[1..]).get_packed_command();
        let size = api.pending.len() - decoder.buffer().len();
        require(api.pending[..size] == packed, "noncanonical command")?;
        api.pending.drain(..size);
        let ticket = Ticket {
            connection,
            sequence: count + 1,
        };
        let (forwarded, reply) = match inspect(ticket, &args).await? {
            Some(mark) => (Some(mark.forwarded), Some(mark.replied)),
            None => (None, None),
        };
        slots
            .try_send((ticket, reply))
            .map_err(|_| "reply FIFO full or closed")?;
        commands.write_all(&packed).await?;
        count += 1;
        if let Some(sent) = forwarded {
            sent.send(ticket).map_err(|_| "lost forwarding observer")?;
        }
    }
}

async fn replies(
    mut upstream: impl AsyncRead + Unpin,
    mut api: impl AsyncWrite + Unpin,
    mut copy: impl AsyncWrite + Unpin,
    mut stop: oneshot::Receiver<()>,
) -> Test<usize> {
    let mut buf = [0; 8192];
    let mut bytes = 0;
    loop {
        let n = tokio::select! {
            biased;
            result = upstream.read(&mut buf) => result?,
            signal = &mut stop => {
                signal?;
                copy.shutdown().await?;
                return Ok(bytes);
            }
        };
        require(n > 0, "early upstream EOF")?;
        tokio::try_join!(api.write_all(&buf[..n]), copy.write_all(&buf[..n]))?;
        bytes += n;
    }
}

async fn observe(
    input: impl AsyncRead + Unpin,
    mut slots: mpsc::Receiver<Slot>,
    mut last: oneshot::Receiver<usize>,
    stop: oneshot::Sender<()>,
    connection: Uuid,
) -> Test<(usize, usize)> {
    let mut copy = Wire {
        input,
        pending: Vec::new(),
    };
    let mut decoder = Default::default();
    let mut end = None;
    let (mut count, mut bytes) = (0, 0);
    while end != Some(count) {
        let result = {
            let next = redis::parse_redis_value_async(&mut decoder, &mut copy);
            tokio::pin!(next);
            tokio::select! {
                biased;
                frame = &mut next => frame,
                signal = &mut last, if end.is_none() => {
                    let total = signal?;
                    require(total >= count, "excess replies")?;
                    if total == count { break; }
                    end = Some(total);
                    next.await
                }
            }
        };
        let frame = result.map_err(|_| "invalid or truncated reply")?;
        let size = copy.pending.len() - decoder.buffer().len();
        require(
            matches!(copy.pending.first(), Some(b'+' | b'-' | b':' | b'$' | b'*')),
            "unexpected response protocol",
        )?;
        bytes += size;
        copy.pending.drain(..size);
        let (ticket, reply) = slots.try_recv().map_err(|_| "unsolicited reply")?;
        count += 1;
        require(
            ticket
                == Ticket {
                    connection,
                    sequence: count,
                },
            "out-of-order ticket",
        )?;
        if let Some(target) = reply {
            target
                .send((ticket, frame))
                .map_err(|_| "lost script observer")?;
        }
    }
    require(
        slots.is_empty() && copy.pending.is_empty(),
        "undrained reply or ticket",
    )?;
    stop.send(()).map_err(|_| "reply pump exited early")?;
    require(copy.read(&mut [0]).await? == 0, "bytes beyond last reply")?;
    Ok((count, bytes))
}

async fn bridge(
    api: impl AsyncRead + AsyncWrite + Unpin,
    envoy: impl AsyncRead + AsyncWrite + Unpin,
    inspect: impl AsyncFnMut(Ticket, &[Vec<u8>]) -> Test<Option<Mark>>,
    drain: oneshot::Receiver<()>,
) -> Test {
    let connection = Uuid::new_v4();
    let (input, output) = tokio::io::split(api);
    let (upstream, commands) = tokio::io::split(envoy);
    let (slots, pending) = mpsc::channel(PIPELINE);
    let (last, total) = oneshot::channel();
    let (stop, stopped) = oneshot::channel();
    let (writer, reader) = duplex(16 * 1024);
    let (sent, returned, (parsed, consumed)) = tokio::try_join!(
        requests(input, commands, inspect, slots, drain, last, connection),
        replies(upstream, output, writer, stopped),
        observe(reader, pending, total, stop, connection),
    )?;
    require(
        sent > 0 && sent == parsed && returned == consumed,
        "incomplete drain",
    )
}

pub(super) async fn serve(
    listener: TcpListener,
    inspect: impl AsyncFnMut(Ticket, &[Vec<u8>]) -> Test<Option<Mark>>,
    drain: oneshot::Receiver<()>,
) -> Test {
    let url = url::Url::parse(&std::env::var("CP_VALKEY_URL")?)?;
    require(
        url.host_str() == Some("127.0.0.1"),
        "expected loopback Envoy",
    )?;
    let (api, _) = listener.accept().await?;
    let envoy = TcpStream::connect(url.socket_addrs(|| None)?[0]).await?;
    tokio::select! {
        biased;
        _ = listener.accept() => Err("unexpected cache reconnect".into()),
        result = bridge(api, envoy, inspect, drain) => result,
    }
}
