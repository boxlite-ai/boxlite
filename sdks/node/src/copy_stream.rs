use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use boxlite::{BoxliteError, BoxliteResult, CopyOptions, LiteBox};
use boxlite_shared::BoxByteStream;
use futures::StreamExt;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::util::map_err;

#[cfg(test)]
#[path = "../tests/unit/copy_stream.rs"]
mod tests;

const COPY_IN_CHANNEL_CAPACITY: usize = 4;

enum State {
    Open(mpsc::Sender<std::io::Result<Vec<u8>>>),
    Closed,
    Terminated(&'static str),
}

fn invalid_state(msg: &str) -> Error {
    map_err(BoxliteError::InvalidState(msg.into()))
}

/// Push-based tar writer with bounded channel (`capacity = 4`) and `watch` cancellation.
#[napi]
pub struct JsCopyInWriter {
    state: StdMutex<State>,
    cancel: watch::Sender<bool>,
    task: AsyncMutex<Option<tokio::task::JoinHandle<BoxliteResult<()>>>>,
}

impl JsCopyInWriter {
    pub(crate) fn open(handle: Arc<LiteBox>, dst: String, opts: CopyOptions) -> Self {
        Self::from_consumer(move |s| async move { handle.copy_in_stream(s, &dst, opts).await })
    }

    pub(crate) fn from_consumer<F, Fut>(consumer: F) -> Self
    where
        F: FnOnce(BoxByteStream) -> Fut + Send + 'static,
        Fut: Future<Output = BoxliteResult<()>> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(COPY_IN_CHANNEL_CAPACITY);
        let (cancel, cancel_rx) = watch::channel(false);
        let abort_err =
            || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "copy-in stream aborted");
        let stream: BoxByteStream = Box::pin(futures::stream::unfold(
            (rx, cancel_rx, false),
            move |(mut rx, mut cancel_rx, done)| async move {
                if done {
                    return None;
                }
                if *cancel_rx.borrow() {
                    return Some((Err(abort_err()), (rx, cancel_rx, true)));
                }
                tokio::select! {
                    biased;
                    Ok(()) = cancel_rx.changed() => Some((Err(abort_err()), (rx, cancel_rx, true))),
                    item = rx.recv() => match item {
                        Some(chunk) => Some((chunk, (rx, cancel_rx, false))),
                        None if *cancel_rx.borrow() => Some((Err(abort_err()), (rx, cancel_rx, true))),
                        None => None,
                    },
                }
            },
        ));
        Self {
            state: StdMutex::new(State::Open(tx)),
            cancel,
            task: AsyncMutex::new(Some(tokio::spawn(consumer(stream)))),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn terminate_open(&self, msg: &'static str, cancel: bool) {
        let mut state = self.lock();
        if matches!(*state, State::Open(_)) {
            if cancel {
                self.cancel.send_replace(true);
            }
            *state = State::Terminated(msg);
        }
    }

    async fn join_task(&self) -> Option<BoxliteResult<()>> {
        let mut guard = self.task.lock().await;
        let err = |e| Err(BoxliteError::Internal(format!("copy-in task failed: {e}")));
        let res = guard.take()?.await.unwrap_or_else(err);
        if res.is_err() {
            let mut state = self.lock();
            if !matches!(*state, State::Terminated(_)) {
                *state = State::Terminated("copy-in writer failed");
            }
        }
        Some(res)
    }
}

impl Drop for JsCopyInWriter {
    fn drop(&mut self) {
        self.terminate_open("copy-in writer is aborted", true);
    }
}

#[napi]
impl JsCopyInWriter {
    #[napi]
    pub async fn write(&self, chunk: Buffer) -> Result<()> {
        let (tx, mut cancel_rx) = match &*self.lock() {
            State::Open(tx) => (tx.clone(), self.cancel.subscribe()),
            State::Terminated(msg) => return Err(invalid_state(msg)),
            State::Closed => return Err(invalid_state("copy-in writer is closed")),
        };
        if !chunk.is_empty() {
            tokio::select! {
                biased;
                Ok(()) = cancel_rx.changed() => return Err(invalid_state("copy-in writer is aborted")),
                res = tx.send(Ok(chunk.to_vec())) => if res.is_ok() { return Ok(()); },
            }
        } else if !tx.is_closed() {
            return Ok(());
        }
        drop(tx);
        self.terminate_open("copy-in writer failed", false);
        match self.join_task().await {
            Some(Err(err)) => Err(map_err(err)),
            Some(Ok(())) => Err(map_err(BoxliteError::Internal(
                "copy-in closed early".into(),
            ))),
            None => Err(invalid_state("copy-in writer failed")),
        }
    }

    #[napi]
    pub async fn close(&self) -> Result<()> {
        {
            let mut state = self.lock();
            match *state {
                State::Open(_) => *state = State::Closed,
                State::Closed => {}
                State::Terminated(msg) => return Err(invalid_state(msg)),
            }
        }
        if let Some(res) = self.join_task().await {
            return res.map_err(map_err);
        }
        match *self.lock() {
            State::Terminated(msg) => Err(invalid_state(msg)),
            _ => Ok(()),
        }
    }

    #[napi]
    pub async fn abort(&self) -> Result<()> {
        self.terminate_open("copy-in writer is aborted", true);
        let _ = self.join_task().await;
        Ok(())
    }
}

/// Pull-based tar reader for streaming files out of a container.
#[napi]
pub struct JsCopyOutStream {
    stream: AsyncMutex<Option<BoxByteStream>>,
    closed: watch::Sender<bool>,
}

impl JsCopyOutStream {
    pub(crate) fn new(stream: BoxByteStream) -> Self {
        let closed = watch::channel(false).0;
        Self {
            stream: AsyncMutex::new(Some(stream)),
            closed,
        }
    }
}

impl Drop for JsCopyOutStream {
    fn drop(&mut self) {
        self.closed.send_replace(true);
    }
}

#[napi]
impl JsCopyOutStream {
    #[napi]
    pub async fn next(&self) -> Result<Option<Buffer>> {
        let mut closed = self.closed.subscribe();
        let mut guard = self.stream.lock().await;
        let Some(stream) = (!*closed.borrow()).then(|| guard.as_mut()).flatten() else {
            *guard = None;
            return Ok(None);
        };
        loop {
            tokio::select! {
                biased;
                Ok(()) = closed.changed() => { *guard = None; return Ok(None); }
                item = stream.next() => match item {
                    Some(Ok(b)) if b.is_empty() => continue,
                    Some(Ok(b)) => return Ok(Some(Buffer::from(b))),
                    Some(Err(e)) => {
                        *guard = None;
                        return Err(map_err(BoxliteError::Internal(format!(
                            "copy-out stream error: {e}"
                        ))));
                    }
                    None => { *guard = None; return Ok(None); }
                }
            }
        }
    }

    #[napi]
    pub async fn close(&self) -> Result<()> {
        self.closed.send_replace(true);
        *self.stream.lock().await = None;
        Ok(())
    }
}
