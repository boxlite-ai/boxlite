use super::*;
use futures::SinkExt;
use serde_json::json;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};

type Socket = WebSocketStream<Box<dyn cp_rpc::tls::Stream>>;
const WRITE: Duration = Duration::from_secs(20);
const PING: Duration = Duration::from_secs(15);

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Input {
    #[serde(skip)]
    Bytes(Vec<u8>),
    Resize {
        rows: u32,
        cols: u32,
    },
    Signal {
        sig: i32,
    },
    StdinEof,
}

impl Input {
    fn parse(message: Message) -> ResultOf<Self> {
        match message {
            Message::Binary(bytes) => Ok(Self::Bytes(bytes)),
            Message::Text(text) => serde_json::from_str(&text).map_err(|_| "invalid control frame"),
            _ => Err("unsupported message"),
        }
    }

    fn control_index(&self) -> Option<usize> {
        match self {
            Self::Resize { .. } => Some(0),
            Self::Signal { .. } => Some(1),
            Self::StdinEof => Some(2),
            Self::Bytes(_) => None,
        }
    }
}

impl Process {
    async fn input(&self, input: Input) -> ResultOf<()> {
        match input {
            Input::Resize { rows, cols } => {
                return self
                    .control(SessionAction::Resize(TerminalSize { rows, cols }))
                    .await
                    .map(|_| ());
            }
            Input::Signal { sig } => {
                return self.control(SessionAction::Signal(sig)).await.map(|_| ());
            }
            _ => {}
        }
        if self.history.lock().unwrap().eof {
            return Err("stdin closed");
        }
        let Input::Bytes(bytes) = input else {
            self.input.send(None).await.map_err(|_| "stdin closed")?;
            self.history.lock().unwrap().eof = true;
            return Ok(());
        };
        // Avoid keeping four full 1 MiB client frames on every blocked stdin.
        if bytes.len() <= 16384 {
            return self
                .input
                .send(Some(bytes))
                .await
                .map_err(|_| "stdin closed");
        }
        for chunk in bytes.chunks(16384) {
            self.input
                .send(Some(chunk.to_vec()))
                .await
                .map_err(|_| "stdin closed")?;
        }
        Ok(())
    }
}

enum Output {
    Bytes(Vec<u8>),
    Exit(i32),
    InputError,
}

fn error(message: &str) -> Message {
    Message::Text(json!({"type":"error","message":message}).to_string())
}

impl Reader {
    async fn read(&mut self) -> ResultOf<Output> {
        loop {
            {
                let mut history = self.process.history.lock().unwrap();
                if std::mem::take(&mut history.input_error) {
                    history.eof = true;
                    return Ok(Output::InputError);
                }
                for _ in 0..2 {
                    let i = self.next;
                    self.next ^= 1;
                    if let Some(bytes) =
                        history.streams[i].read(&mut self.cursors[i], i as u8 + 1)?
                    {
                        return Ok(Output::Bytes(bytes));
                    }
                }
                if history.lost {
                    return Err("guest stream lost");
                }
                if let Some(code) = history.exit {
                    return Ok(Output::Exit(code));
                }
            }
            self.process.changed.notified().await;
        }
    }

    pub(super) async fn serve(&mut self, stream: Box<dyn cp_rpc::tls::Stream>, write: bool) {
        let config = WebSocketConfig {
            max_message_size: Some(1 << 20),
            max_frame_size: Some(1 << 20),
            ..Default::default()
        };
        let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, Some(config)).await;
        let mut ping = tokio::time::interval_at(Instant::now() + PING, PING);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = Instant::now();
        let mut refused = [false; 3];
        loop {
            let message = tokio::select! {
                _ = ping.tick() => {
                    if last.elapsed() >= PING * 3 { return; }
                    Message::Ping(vec![])
                }
                next = self.read() => match next {
                    Ok(Output::Bytes(bytes)) => Message::Binary(bytes),
                    Ok(Output::InputError) => error("stdin write failed"),
                    Ok(Output::Exit(code)) => {
                        let exit = json!({"type":"exit","exit_code":code});
                        if send(&mut socket, Message::Text(exit.to_string())).await {
                            close(&mut socket, CloseCode::Normal).await;
                        }
                        return;
                    }
                    Err(_) => {
                        close(&mut socket, CloseCode::Error).await;
                        return;
                    }
                },
                incoming = socket.next() => {
                    last = Instant::now();
                    match incoming {
                        Some(Ok(Message::Close(_))) => {
                            let _ = timeout(WRITE, socket.flush()).await;
                            return;
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(msg)) => match Input::parse(msg) {
                            Err(reason) => error(reason),
                            Ok(input) if !write => {
                                let kind = input.control_index();
                                if kind.is_some_and(|k| std::mem::replace(&mut refused[k], true)) { continue; }
                                let refusal = json!({"type":"error","code":"read_only_attach","message":"read-only attach rejected a write"});
                                if !send(&mut socket, Message::Text(refusal.to_string())).await { return; }
                                if kind.is_none() {
                                    close(&mut socket, CloseCode::Policy).await;
                                    return;
                                }
                                continue;
                            }
                            Ok(input) => match timeout(WRITE, self.process.input(input)).await {
                                Ok(Ok(())) => continue,
                                Ok(Err(reason)) => error(reason),
                                Err(_) => error("input timeout"),
                            }
                        },
                        _ => return,
                    }
                }
            };
            if !send(&mut socket, message).await {
                return;
            }
        }
    }
}

async fn send(socket: &mut Socket, msg: Message) -> bool {
    matches!(timeout(WRITE, socket.send(msg)).await, Ok(Ok(())))
}

async fn close(socket: &mut Socket, code: CloseCode) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    if send(socket, Message::Close(Some(frame))).await {
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(Ok(msg)) = socket.next().await {
                if msg.is_close() {
                    break;
                }
            }
        })
        .await;
    }
}
