use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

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
const MAX_CHUNK_BYTES: usize = 1024 * 1024;
const ABORT_GRACE_PERIOD: Duration = Duration::from_secs(2);

enum State {
    Open(mpsc::Sender<std::io::Result<Vec<u8>>>),
    Closing,
    Failing,
    Closed,
    Terminated(&'static str),
}

struct AbortHandleOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortHandleOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct PartialWriteGuard<'a> {
    poisoned: &'a AtomicBool,
    cancel: &'a watch::Sender<bool>,
    abort_handle: &'a tokio::task::AbortHandle,
    armed: bool,
}

impl Drop for PartialWriteGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.poisoned.store(true, Ordering::Release);
            self.cancel.send_replace(true);
            self.abort_handle.abort();
        }
    }
}

async fn wait_done(done_rx: &mut watch::Receiver<bool>) -> bool {
    if *done_rx.borrow() {
        return true;
    }
    while done_rx.changed().await.is_ok() {
        if *done_rx.borrow() {
            return true;
        }
    }
    *done_rx.borrow()
}

fn invalid_state(msg: &str) -> Error {
    map_err(BoxliteError::InvalidState(msg.into()))
}

type StoredResult = std::result::Result<(), (Status, String)>;

/// Push-based tar writer with bounded channel (`capacity = 4`), `1 MiB` chunking, and bounded `abort()`.
#[napi]
pub struct JsCopyInWriter {
    state: StdMutex<State>,
    write_lock: AsyncMutex<()>,
    poisoned: AtomicBool,
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
    done_result: Arc<StdMutex<Option<StoredResult>>>,
    abort_handle: tokio::task::AbortHandle,
    abort_grace: Duration,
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
        Self::from_consumer_with_grace(consumer, ABORT_GRACE_PERIOD)
    }

    fn from_consumer_with_grace<F, Fut>(consumer: F, abort_grace: Duration) -> Self
    where
        F: FnOnce(BoxByteStream) -> Fut + Send + 'static,
        Fut: Future<Output = BoxliteResult<()>> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(COPY_IN_CHANNEL_CAPACITY);
        let (cancel, cancel_rx) = watch::channel(false);
        let (done_tx, done) = watch::channel(false);
        let done_result: Arc<StdMutex<Option<StoredResult>>> = Arc::new(StdMutex::new(None));
        let result_slot = Arc::clone(&done_result);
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
        let task = tokio::spawn(async move {
            let res = consumer(stream).await.map_err(|err| {
                let ne = map_err(err);
                (ne.status, ne.reason)
            });
            *result_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            done_tx.send_replace(true);
        });
        let abort_handle = task.abort_handle();
        Self {
            state: StdMutex::new(State::Open(tx)),
            write_lock: AsyncMutex::new(()),
            poisoned: AtomicBool::new(false),
            cancel,
            done,
            done_result,
            abort_handle,
            abort_grace,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn transition_open_to_failing(&self) -> bool {
        let mut state = self.lock();
        if matches!(*state, State::Open(_)) {
            *state = State::Failing;
            true
        } else {
            false
        }
    }

    fn read_done_result(&self) -> Option<Result<()>> {
        self.done_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|res| match res {
                Ok(()) => Ok(()),
                Err((status, reason)) => Err(Error::new(*status, reason.clone())),
            })
    }

    fn mark_failed(&self) {
        let mut state = self.lock();
        if !matches!(*state, State::Terminated(_)) {
            *state = State::Terminated("copy-in writer failed");
        }
    }
}

impl Drop for JsCopyInWriter {
    fn drop(&mut self) {
        let mut state = self.lock();
        match *state {
            State::Open(_) => {
                self.cancel.send_replace(true);
                *state = State::Terminated("copy-in writer is aborted");
            }
            State::Closing | State::Failing => {
                self.cancel.send_replace(true);
                *state = State::Terminated("copy-in writer is aborted");
                self.abort_handle.abort();
            }
            State::Closed | State::Terminated(_) => {}
        }
    }
}

#[napi]
impl JsCopyInWriter {
    #[napi]
    pub async fn write(&self, chunk: Buffer) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(invalid_state("copy-in stream was interrupted mid-write"));
        }
        let mut cancel_rx = self.cancel.subscribe();
        let write_guard = tokio::select! {
            biased;
            Ok(()) = cancel_rx.changed() => return Err(invalid_state("copy-in writer is aborted")),
            guard = self.write_lock.lock() => guard,
        };
        if self.poisoned.load(Ordering::Acquire) {
            return Err(invalid_state("copy-in stream was interrupted mid-write"));
        }
        let tx = match &*self.lock() {
            State::Open(tx) => tx.clone(),
            State::Terminated(msg) => return Err(invalid_state(msg)),
            State::Failing => return Err(invalid_state("copy-in writer failed")),
            State::Closing | State::Closed => {
                return Err(invalid_state("copy-in writer is closed"));
            }
        };
        let mut failed = false;
        if !chunk.is_empty() {
            let total_chunks = chunk.chunks(MAX_CHUNK_BYTES).len();
            let mut partial = PartialWriteGuard {
                poisoned: &self.poisoned,
                cancel: &self.cancel,
                abort_handle: &self.abort_handle,
                armed: false,
            };
            for (idx, slice) in chunk.chunks(MAX_CHUNK_BYTES).enumerate() {
                tokio::select! {
                    biased;
                    Ok(()) = cancel_rx.changed() => {
                        partial.armed = false;
                        return Err(invalid_state("copy-in writer is aborted"));
                    }
                    res = tx.send(Ok(slice.to_vec())) => match res {
                        Ok(()) => {
                            partial.armed = idx + 1 < total_chunks;
                        }
                        Err(_) => {
                            partial.armed = false;
                            failed = true;
                            break;
                        }
                    },
                }
            }
            if !failed {
                partial.armed = false;
                return Ok(());
            }
        } else if !tx.is_closed() {
            return Ok(());
        }
        drop(tx);
        drop(write_guard);
        if !self.transition_open_to_failing() {
            return Err(match *self.lock() {
                State::Terminated(msg) => invalid_state(msg),
                _ => invalid_state("copy-in writer failed"),
            });
        }
        let mut done_rx = self.done.clone();
        let mut abort_guard = AbortHandleOnDrop(Some(self.abort_handle.clone()));
        if *cancel_rx.borrow() {
            abort_guard.0 = None;
            return Err(invalid_state("copy-in writer is aborted"));
        }
        let aborted = tokio::select! {
            biased;
            Ok(()) = cancel_rx.changed() => true,
            _ = wait_done(&mut done_rx) => false,
        };
        abort_guard.0 = None;
        if aborted {
            return Err(invalid_state("copy-in writer is aborted"));
        }
        match self.read_done_result() {
            Some(Err(err)) => {
                self.mark_failed();
                Err(err)
            }
            Some(Ok(())) => {
                self.mark_failed();
                Err(map_err(BoxliteError::Internal(
                    "copy-in closed early".into(),
                )))
            }
            None => {
                self.mark_failed();
                Err(invalid_state("copy-in writer failed"))
            }
        }
    }

    #[napi]
    pub async fn close(&self) -> Result<()> {
        {
            let mut state = self.lock();
            if self.poisoned.load(Ordering::Acquire) {
                self.cancel.send_replace(true);
                *state = State::Terminated("copy-in stream was interrupted mid-write");
                self.abort_handle.abort();
                return Err(invalid_state("copy-in stream was interrupted mid-write"));
            }
            match *state {
                State::Open(_) => *state = State::Closing,
                State::Closing | State::Closed => {}
                State::Failing => return Err(invalid_state("copy-in writer failed")),
                State::Terminated(msg) => return Err(invalid_state(msg)),
            }
        }
        let mut cancel_rx = self.cancel.subscribe();
        let mut done_rx = self.done.clone();
        if *cancel_rx.borrow() {
            return Err(invalid_state("copy-in writer is aborted"));
        }
        tokio::select! {
            biased;
            Ok(()) = cancel_rx.changed() => return Err(invalid_state("copy-in writer is aborted")),
            _ = wait_done(&mut done_rx) => {}
        }
        match self.read_done_result() {
            Some(Ok(())) => {
                let mut state = self.lock();
                if self.poisoned.load(Ordering::Acquire) {
                    return Err(invalid_state("copy-in stream was interrupted mid-write"));
                }
                match *state {
                    State::Terminated(msg) => Err(invalid_state(msg)),
                    _ => {
                        *state = State::Closed;
                        Ok(())
                    }
                }
            }
            Some(Err(err)) => {
                self.mark_failed();
                Err(err)
            }
            None => {
                self.mark_failed();
                Err(map_err(BoxliteError::Internal(
                    "copy-in task panicked or was aborted".into(),
                )))
            }
        }
    }

    #[napi]
    pub async fn abort(&self) -> Result<()> {
        let allow_grace = {
            let mut state = self.lock();
            match *state {
                State::Open(_) | State::Failing => {
                    self.cancel.send_replace(true);
                    *state = State::Terminated("copy-in writer is aborted");
                    Some(true)
                }
                State::Closing => {
                    self.cancel.send_replace(true);
                    *state = State::Terminated("copy-in writer is aborted");
                    Some(false)
                }
                State::Closed | State::Terminated(_) => None,
            }
        };
        if let Some(allow_grace) = allow_grace {
            let mut done_rx = self.done.clone();
            let mut abort_guard = AbortHandleOnDrop(Some(self.abort_handle.clone()));
            if allow_grace
                && tokio::time::timeout(self.abort_grace, wait_done(&mut done_rx))
                    .await
                    .is_ok()
            {
                abort_guard.0 = None;
                return Ok(());
            }
            self.abort_handle.abort();
            abort_guard.0 = None;
            let _ = wait_done(&mut done_rx).await;
        }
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
