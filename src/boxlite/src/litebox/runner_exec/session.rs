//! Raw I/O for one guest launch. Only the Runner owns this reader and
//! input stream. Reconnecting clients must not take another guest stdin.
use super::*;
use crate::{ExecutionInfo, portal::interfaces::ExecutionInterface};
use boxlite_shared::{AttachRequest, ExecOutput, ExecStdin};
use futures::{
    StreamExt,
    future::{BoxFuture, Either},
    stream::BoxStream,
};
use tokio::sync::{mpsc, oneshot};

pub enum RunEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    InputError,
    Exit(i32),
}

pub trait RunControl: Send + Sync {
    fn signal(&self, sig: i32) -> BoxFuture<'_, BoxliteResult<()>>;
    fn resize(&self, rows: u32, cols: u32) -> BoxFuture<'_, BoxliteResult<()>>;
    /// Start forwarding a rediscovered command's output on the first attach.
    fn open_output(&self) -> BoxFuture<'_, BoxliteResult<()>>;
}

pub struct RunSession {
    pub info: ExecutionInfo,
    pub control: Arc<dyn RunControl>,
    /// None sends EOF. Dropping a WebSocket leaves this channel open.
    pub input: mpsc::Sender<Option<Vec<u8>>>,
    pub events: BoxStream<'static, BoxliteResult<RunEvent>>,
}

type Output = oneshot::Sender<tonic::Streaming<ExecOutput>>;

struct Control {
    link: Arc<Pinned>,
    id: String,
    output: tokio::sync::Mutex<Option<Output>>,
}

impl RunControl for Control {
    fn signal(&self, sig: i32) -> BoxFuture<'_, BoxliteResult<()>> {
        Box::pin(async move {
            ExecutionInterface::new(self.link.channel.clone())
                .signal(&self.id, sig)
                .await
        })
    }
    fn resize(&self, rows: u32, cols: u32) -> BoxFuture<'_, BoxliteResult<()>> {
        Box::pin(async move {
            ExecutionInterface::new(self.link.channel.clone())
                .resize_tty(&self.id, rows, cols, 0, 0)
                .await
        })
    }
    fn open_output(&self) -> BoxFuture<'_, BoxliteResult<()>> {
        Box::pin(async move {
            let mut pending = self.output.lock().await;
            let Some(sender) = &*pending else {
                return Ok(());
            };
            if sender.is_closed() {
                return Ok(());
            }
            let stream = ExecutionClient::new(self.link.channel.clone())
                .attach(AttachRequest {
                    execution_id: self.id.clone(),
                })
                .await
                .map_err(|status| match status.code() {
                    tonic::Code::AlreadyExists => {
                        BoxliteError::AlreadyExists("execution attached".into())
                    }
                    tonic::Code::NotFound => BoxliteError::NotFound("execution".into()),
                    _ => status.into(),
                })?;
            // Consume the sender only after a successful guest acknowledgement.
            // The waiter may already have observed exit while attach was in flight.
            let _ = pending.take().unwrap().send(stream.into_inner());
            Ok(())
        })
    }
}

impl LiteBox {
    /// Discover live sessions without reviving a stopped Box or claiming I/O.
    pub async fn sessions_for_epoch(&self, epoch: u64) -> BoxliteResult<Vec<ExecutionInfo>> {
        inventory(&self.pinned_guest(epoch).await?).await
    }

    /// Resolve either the main alias or an ID. A control-only caller can wait
    /// for exit without taking the guest's output reader or its stdin writer.
    pub async fn recover_for_epoch(&self, epoch: u64, id: &str) -> BoxliteResult<RunSession> {
        let link = self.pinned_guest(epoch).await?;
        let info = lookup(&link, id).await?;
        let mut client = ExecutionClient::new(link.channel.clone());
        let execution_id = info.execution_id.clone();
        let (sender, output) = oneshot::channel::<tonic::Streaming<ExecOutput>>();
        let events = async_stream::try_stream! {
            let wait = client.wait(WaitRequest { execution_id });
            tokio::pin!(wait);
            let first = tokio::select! {
                biased;
                stream = output => Either::Left(stream),
                result = &mut wait => Either::Right(result),
            };
            let mut output = match first {
                Either::Left(stream) => stream.map_err(|_| BoxliteError::Rpc("output unavailable".into()))?,
                Either::Right(result) => {
                    yield status(result?.into_inner());
                    return;
                }
            };
            let mut exit = None;
            let mut drain = None;
            loop {
                let next = tokio::select! {
                    result = &mut wait, if exit.is_none() => {
                        exit = Some(result);
                        drain = Some(Instant::now() + Duration::from_secs(2));
                        continue;
                    }
                    next = output.message() => next,
                    _ = async { tokio::time::sleep_until(drain.unwrap()).await }, if drain.is_some() => break,
                };
                let Some(chunk) = next? else { break };
                if let Some(event) = data(chunk) { yield event; }
            }
            let result = match exit { Some(result) => result, None => wait.await };
            yield status(result?.into_inner());
        };
        Ok(session(link, info, events.boxed(), Some(sender)))
    }
}

async fn lookup(link: &Arc<Pinned>, id: &str) -> BoxliteResult<ExecutionInfo> {
    inventory(link)
        .await?
        .into_iter()
        .find(|info| {
            if id.is_empty() {
                info.is_main_session
            } else {
                info.execution_id == id
            }
        })
        .ok_or_else(|| BoxliteError::NotFound("execution".into()))
}

async fn inventory(link: &Arc<Pinned>) -> BoxliteResult<Vec<ExecutionInfo>> {
    let result = ExecutionInterface::new(link.channel.clone())
        .list_executions()
        .await;
    if result.is_err() {
        link.broken.store(true, Ordering::Release);
    }
    let mut items = result?;
    // Temporary synchronous records have no public command metadata.
    items.retain(|item| item.is_main_session || !item.argv.is_empty());
    Ok(items)
}

fn data(chunk: ExecOutput) -> Option<RunEvent> {
    match chunk.event? {
        exec_output::Event::Stdout(c) if !c.data.is_empty() => Some(RunEvent::Stdout(c.data)),
        exec_output::Event::Stderr(c) if !c.data.is_empty() => Some(RunEvent::Stderr(c.data)),
        _ => None,
    }
}

fn status(exit: WaitResponse) -> RunEvent {
    RunEvent::Exit(if exit.signal == 0 {
        exit.exit_code
    } else {
        -exit.signal
    })
}

pub(super) fn started(
    link: Arc<Pinned>,
    execution_id: String,
    tty: bool,
    started_at: u64,
    mut stream: tonic::Streaming<boxlite_shared::ExecStreamResponse>,
) -> RunSession {
    let info = ExecutionInfo {
        execution_id,
        tty,
        started_at,
        is_main_session: false,
        argv: vec![],
    };
    let events = async_stream::try_stream! {
        let mut exited = None;
        // Descendants may hold a pipe open after the command has exited.
        loop {
            let next = match &exited {
                Some((by, _)) => match timeout_at(*by, stream.message()).await {
                    Ok(next) => next,
                    Err(_) => break,
                },
                None => stream.message().await,
            };
            match next?.and_then(|m|m.event) {
                Some(Event::Output(chunk)) => if let Some(event) = data(chunk) { yield event; },
                Some(Event::ProcessExited(exit)) => exited = Some((Instant::now() + Duration::from_secs(2), exit)),
                Some(Event::Exit(exit)) => { yield status(exit); return; }
                Some(Event::OutputFinished(_)) => {}
                _ => break,
            }
        }
        let (_, exit) = exited.ok_or_else(|| BoxliteError::Rpc("missing execution exit".into()))?;
        yield status(exit);
    };
    session(link, info, events.boxed(), None)
}

fn session(
    link: Arc<Pinned>,
    info: ExecutionInfo,
    mut events: BoxStream<'static, BoxliteResult<RunEvent>>,
    output: Option<Output>,
) -> RunSession {
    let control = Arc::new(Control {
        link: link.clone(),
        id: info.execution_id.clone(),
        output: tokio::sync::Mutex::new(output),
    });
    let (input, mut rx) = mpsc::channel::<Option<Vec<u8>>>(4);
    let execution_id = info.execution_id.clone();
    let events = async_stream::stream! {
        let send = async {
            // A read-only attach must not take the guest's single stdin writer.
            let Some(first) = rx.recv().await else { return Ok(()); };
            let messages = async_stream::stream! {
                let mut next = Some(first);
                while let Some(chunk) = next {
                    let close = chunk.is_none();
                    yield ExecStdin { execution_id: execution_id.clone(), data: chunk.unwrap_or_default(), close };
                    if close { break; }
                    next = rx.recv().await;
                }
            };
            ExecutionClient::new(link.channel.clone()).send_input(messages).await.map(|_| ())
        };
        tokio::pin!(send);
        let mut closed = false;
        loop {
            tokio::select! {
                result = &mut send, if !closed => {
                    closed = true;
                    if result.is_err() { yield Ok(RunEvent::InputError); }
                }
                item = events.next() => {
                    let Some(event) = item else { break };
                    if event.is_err() { link.broken.store(true, Ordering::Release); }
                    yield event;
                }
            }
        }
    };
    RunSession {
        info,
        control,
        input,
        events: events.boxed(),
    }
}
