use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use boxlite::{BoxByteStream, BoxliteError, BoxliteResult, CopyOptions, LiteBox};
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use pyo3::{buffer::PyBuffer, exceptions::PyStopAsyncIteration, prelude::*, types::PyBytes};
use pyo3_async_runtimes::tokio::future_into_py;
use tokio::select;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::AbortHandle;

use crate::util::map_err;

const MAX_CHUNK_BYTES: usize = 1024 * 1024;
const ABORT_GRACE_PERIOD: Duration = Duration::from_secs(2);

enum State {
    Open(mpsc::Sender<io::Result<Vec<u8>>>),
    Closing,
    Failing,
    Closed,
    Aborted,
    Failed,
}

#[derive(Clone, Copy)]
enum FinishMode {
    Close,
    Abort,
    CloseIfOpen,
}

struct Inner {
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
    result: Arc<std::sync::Mutex<Option<BoxliteResult<()>>>>,
    abort_handle: AbortHandle,
    poisoned: AtomicBool,
    state: Mutex<State>,
    abort_grace: Duration,
}

impl Drop for Inner {
    fn drop(&mut self) {
        match self.state.get_mut() {
            State::Open(_) => {
                self.cancel.send_replace(true);
            }
            State::Closing | State::Failing => {
                self.cancel.send_replace(true);
                self.abort_handle.abort();
            }
            State::Closed | State::Aborted | State::Failed => {}
        }
    }
}

struct AbortHandleOnDrop(Option<AbortHandle>);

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
    abort_handle: &'a AbortHandle,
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

#[pyclass(name = "CopyInWriter")]
pub struct PyCopyInWriter(Arc<Inner>);

fn inv(msg: &str) -> BoxliteError {
    BoxliteError::InvalidState(msg.into())
}
fn int_err(err: impl ToString) -> BoxliteError {
    BoxliteError::Internal(err.to_string())
}
fn pipe_err() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "copy-in aborted")
}

impl PyCopyInWriter {
    pub(crate) fn open(handle: Arc<LiteBox>, dest: String, opts: CopyOptions) -> Self {
        Self::from_runner(move |stream| handle.copy_in_stream(stream, &dest, opts))
    }

    fn from_runner<F>(runner: F) -> Self
    where
        F: FnOnce(BoxStream<'static, io::Result<Vec<u8>>>) -> BoxFuture<'static, BoxliteResult<()>>,
    {
        Self::from_runner_with_grace(runner, ABORT_GRACE_PERIOD)
    }

    fn from_runner_with_grace<F>(runner: F, abort_grace: Duration) -> Self
    where
        F: FnOnce(BoxStream<'static, io::Result<Vec<u8>>>) -> BoxFuture<'static, BoxliteResult<()>>,
    {
        let (tx, rx) = mpsc::channel(4);
        let (cancel, cancel_rx) = watch::channel(false);
        let (done_tx, done) = watch::channel(false);
        let result: Arc<std::sync::Mutex<Option<BoxliteResult<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let result_slot = Arc::clone(&result);
        let stream = futures::stream::unfold(
            (rx, cancel_rx, false),
            |(mut rx, mut cancel_rx, done)| async move {
                if done || *cancel_rx.borrow() {
                    return (!done).then(|| (Err(pipe_err()), (rx, cancel_rx, true)));
                }
                select! {
                    biased;
                    Ok(()) = cancel_rx.changed() => Some((Err(pipe_err()), (rx, cancel_rx, true))),
                    item = rx.recv() => {
                        if *cancel_rx.borrow() {
                            Some((Err(pipe_err()), (rx, cancel_rx, true)))
                        } else {
                            item.map(|chunk| (chunk, (rx, cancel_rx, false)))
                        }
                    }
                }
            },
        );
        let fut = runner(Box::pin(stream));
        let task = tokio::spawn(async move {
            let res = fut.await;
            *result_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
            done_tx.send_replace(true);
        });
        let abort_handle = task.abort_handle();
        Self(Arc::new(Inner {
            cancel,
            done,
            result,
            abort_handle,
            poisoned: AtomicBool::new(false),
            state: Mutex::new(State::Open(tx)),
            abort_grace,
        }))
    }
}

impl Inner {
    fn take_result(&self) -> Option<BoxliteResult<()>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    async fn fail_open_task_unlocked(&self, early_msg: &str) -> BoxliteError {
        let mut cancel_rx = self.cancel.subscribe();
        let mut done_rx = self.done.clone();
        let mut abort_guard = AbortHandleOnDrop(Some(self.abort_handle.clone()));
        if *cancel_rx.borrow() {
            abort_guard.0 = None;
            return inv("copy-in aborted");
        }
        let aborted = select! {
            biased;
            _ = cancel_rx.changed() => true,
            _ = wait_done(&mut done_rx) => false,
        };
        abort_guard.0 = None;
        if aborted {
            return inv("copy-in aborted");
        }
        let mut guard = self.state.lock().await;
        let err = match self.take_result() {
            Some(Err(err)) => err,
            Some(Ok(())) => int_err(early_msg),
            None => int_err("copy-in task aborted or failed"),
        };
        if matches!(*guard, State::Failing) {
            *guard = State::Failed;
        }
        err
    }

    async fn write(&self, bytes: Vec<u8>) -> BoxliteResult<()> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(inv("copy-in stream was interrupted mid-write"));
        }
        let mut cancel_rx = self.cancel.subscribe();
        let mut done_rx = self.done.clone();
        let mut guard = self.state.lock().await;
        if self.poisoned.load(Ordering::Acquire) {
            return Err(inv("copy-in stream was interrupted mid-write"));
        }
        if *cancel_rx.borrow() {
            return Err(inv("copy-in aborted"));
        }
        let tx = match &*guard {
            State::Open(tx) => tx.clone(),
            _ => return Err(inv("copy-in writer is not open")),
        };
        if bytes.is_empty() {
            return if *done_rx.borrow() {
                *guard = State::Failing;
                drop(guard);
                Err(self.fail_open_task_unlocked("upload exited early").await)
            } else {
                Ok(())
            };
        }
        let (mut single, buf) = if bytes.len() <= MAX_CHUNK_BYTES {
            (Some(bytes), Vec::new())
        } else {
            (None, bytes)
        };
        let mut offset = 0;
        let mut partial = PartialWriteGuard {
            poisoned: &self.poisoned,
            cancel: &self.cancel,
            abort_handle: &self.abort_handle,
            armed: false,
        };
        while single.is_some() || offset < buf.len() {
            let chunk = single.take().unwrap_or_else(|| {
                let end = (offset + MAX_CHUNK_BYTES).min(buf.len());
                let slice = buf[offset..end].to_vec();
                offset = end;
                slice
            });
            let has_more = offset < buf.len();
            select! {
                biased;
                _ = cancel_rx.changed() => {
                    partial.armed = false;
                    return Err(inv("copy-in aborted"));
                }
                _ = wait_done(&mut done_rx) => {
                    partial.armed = false;
                    *guard = State::Failing;
                    drop(guard);
                    return Err(self.fail_open_task_unlocked("upload exited early").await);
                }
                res = tx.reserve() => match res {
                    Ok(permit) => {
                        permit.send(Ok(chunk));
                        partial.armed = has_more;
                    }
                    Err(_) => {
                        partial.armed = false;
                        *guard = State::Failing;
                        drop(guard);
                        return Err(self.fail_open_task_unlocked("upload stream closed").await);
                    }
                },
            }
        }
        partial.armed = false;
        Ok(())
    }

    async fn finish(&self, mode: FinishMode) -> BoxliteResult<()> {
        if matches!(mode, FinishMode::Abort) {
            self.cancel.send_replace(true);
            let allow_grace = {
                let mut guard = self.state.lock().await;
                match std::mem::replace(&mut *guard, State::Aborted) {
                    State::Open(_) | State::Failing => Some(true),
                    State::Closing => Some(false),
                    other => {
                        *guard = other;
                        None
                    }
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
            return Ok(());
        }
        {
            let mut guard = self.state.lock().await;
            if self.poisoned.load(Ordering::Acquire) {
                self.cancel.send_replace(true);
                self.abort_handle.abort();
                *guard = State::Aborted;
                return Err(inv("copy-in stream was interrupted mid-write"));
            }
            match &*guard {
                State::Open(_) => *guard = State::Closing,
                State::Closing => {}
                State::Closed => return Ok(()),
                State::Failing | State::Aborted | State::Failed
                    if matches!(mode, FinishMode::CloseIfOpen) =>
                {
                    return Ok(());
                }
                State::Failing | State::Aborted | State::Failed => {
                    return Err(inv("copy-in writer is aborted or failed"));
                }
            }
        }
        let mut cancel_rx = self.cancel.subscribe();
        let mut done_rx = self.done.clone();
        let pre_aborted = *cancel_rx.borrow();
        let aborted = if pre_aborted {
            true
        } else {
            select! {
                biased;
                _ = cancel_rx.changed() => true,
                _ = wait_done(&mut done_rx) => false,
            }
        };
        if aborted {
            self.abort_handle.abort();
            let mut guard = self.state.lock().await;
            if matches!(*guard, State::Closing) {
                *guard = State::Aborted;
            }
            return if pre_aborted && matches!(mode, FinishMode::CloseIfOpen) {
                Ok(())
            } else {
                Err(inv("copy-in aborted"))
            };
        }
        let mut guard = self.state.lock().await;
        match &*guard {
            State::Closing => match self.take_result() {
                Some(Ok(())) => {
                    *guard = State::Closed;
                    Ok(())
                }
                Some(Err(err)) => {
                    *guard = State::Failed;
                    Err(err)
                }
                None => {
                    *guard = State::Failed;
                    Err(int_err("copy-in task aborted or failed"))
                }
            },
            State::Closed => Ok(()),
            State::Failing | State::Aborted | State::Failed
                if matches!(mode, FinishMode::CloseIfOpen) =>
            {
                Ok(())
            }
            State::Failing | State::Aborted | State::Failed => {
                Err(inv("copy-in writer is aborted or failed"))
            }
            State::Open(_) => Err(inv("copy-in writer is not open")),
        }
    }
}

#[pymethods]
impl PyCopyInWriter {
    fn write<'a>(&self, py: Python<'a>, data: &Bound<'_, PyAny>) -> PyResult<Bound<'a, PyAny>> {
        let bytes = match data.cast::<PyBytes>() {
            Ok(py_bytes) => py_bytes.as_bytes().to_vec(),
            Err(_) => PyBuffer::<u8>::get(data)?.to_vec(py)?,
        };
        let inner = Arc::clone(&self.0);
        future_into_py(py, async move { inner.write(bytes).await.map_err(map_err) })
    }
    fn close<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = Arc::clone(&self.0);
        future_into_py(py, async move {
            inner.finish(FinishMode::Close).await.map_err(map_err)
        })
    }
    fn abort<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        self.0.cancel.send_replace(true);
        let inner = Arc::clone(&self.0);
        future_into_py(py, async move {
            inner.finish(FinishMode::Abort).await.map_err(map_err)
        })
    }
    fn __aenter__<'a>(slf: PyRef<'_, Self>, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let slf = Py::from(slf);
        future_into_py(py, async move { Ok(slf) })
    }
    fn __aexit__<'a>(
        slf: PyRef<'_, Self>,
        py: Python<'a>,
        exc: &Bound<'_, PyAny>,
        _val: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let close = exc.is_none();
        let mode = if close {
            FinishMode::CloseIfOpen
        } else {
            slf.0.cancel.send_replace(true);
            FinishMode::Abort
        };
        let inner = Arc::clone(&slf.0);
        future_into_py(py, async move {
            let res = inner.finish(mode).await;
            if close {
                res.map_err(map_err)?;
            }
            Ok(false)
        })
    }
}

struct OutInner {
    closed: watch::Sender<bool>,
    stream: Mutex<Option<BoxByteStream>>,
}

impl OutInner {
    fn new(stream: BoxByteStream) -> Self {
        let (closed, _) = watch::channel(false);
        Self {
            closed,
            stream: Mutex::new(Some(stream)),
        }
    }

    async fn next_chunk(&self) -> BoxliteResult<Option<Vec<u8>>> {
        let mut closed_rx = self.closed.subscribe();
        if *closed_rx.borrow() {
            return Ok(None);
        }
        let mut guard = select! {
            biased;
            _ = closed_rx.changed() => return Ok(None),
            guard = self.stream.lock() => guard,
        };
        if *closed_rx.borrow() {
            *guard = None;
            return Ok(None);
        }
        loop {
            let Some(inner) = guard.as_mut() else {
                return Ok(None);
            };
            select! {
                biased;
                _ = closed_rx.changed() => {
                    *guard = None;
                    return Ok(None);
                }
                item = inner.next() => match item {
                    _ if *closed_rx.borrow() => {
                        *guard = None;
                        return Ok(None);
                    }
                    Some(Ok(chunk)) if chunk.is_empty() => continue,
                    Some(Ok(chunk)) => return Ok(Some(chunk)),
                    Some(Err(err)) => {
                        *guard = None;
                        return Err(int_err(err));
                    }
                    None => {
                        *guard = None;
                        return Ok(None);
                    }
                },
            }
        }
    }

    async fn close(&self) {
        self.closed.send_replace(true);
        *self.stream.lock().await = None;
    }
}

#[pyclass(name = "CopyOutStream")]
pub struct PyCopyOutStream(Arc<OutInner>);

impl PyCopyOutStream {
    pub(crate) fn new(stream: BoxByteStream) -> Self {
        Self(Arc::new(OutInner::new(stream)))
    }
}

#[pymethods]
impl PyCopyOutStream {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __anext__<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = Arc::clone(&self.0);
        future_into_py(py, async move {
            match inner.next_chunk().await.map_err(map_err)? {
                Some(chunk) => Python::attach(|py| Ok(PyBytes::new(py, &chunk).unbind())),
                None => Err(PyStopAsyncIteration::new_err("")),
            }
        })
    }
    fn close<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        self.0.closed.send_replace(true);
        let inner = Arc::clone(&self.0);
        future_into_py(py, async move {
            inner.close().await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use tokio::sync::oneshot;

    fn test_writer<F, Fut>(runner: F) -> PyCopyInWriter
    where
        F: FnOnce(BoxStream<'static, io::Result<Vec<u8>>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = BoxliteResult<()>> + Send + 'static,
    {
        PyCopyInWriter::from_runner(move |stream| Box::pin(runner(stream)))
    }
    async fn collect_chunks(mut stream: BoxStream<'static, io::Result<Vec<u8>>>) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        while let Some(item) = stream.next().await {
            chunks.push(item.unwrap());
        }
        chunks
    }
    async fn collect_errs(
        mut stream: BoxStream<'static, io::Result<Vec<u8>>>,
    ) -> Vec<io::ErrorKind> {
        let mut kinds = Vec::new();
        while let Some(item) = stream.next().await {
            if let Err(err) = item {
                kinds.push(err.kind());
            }
        }
        kinds
    }

    #[test]
    fn copy_stream_contracts() {
        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            // Write + immediate drop(writer) before close() runs must not race BrokenPipe.
            let (tx1, rx1) = oneshot::channel();
            let writer = test_writer(move |s| async move {
                let _ = tx1.send(collect_chunks(s).await);
                Ok(())
            });
            writer.0.write(b"hi".into()).await.unwrap();
            let close_inner = Arc::clone(&writer.0);
            drop(writer);
            close_inner.finish(FinishMode::Close).await.unwrap();
            assert_eq!(rx1.await.unwrap(), vec![b"hi".to_vec()]);

            // >1 MiB chunk splits into <=1 MiB chunks.
            let (tx2, rx2) = oneshot::channel();
            let big = test_writer(move |s| async move {
                let _ = tx2.send(collect_chunks(s).await.into_iter().map(|c| c.len()).collect::<Vec<_>>());
                Ok(())
            });
            big.0.write(vec![7u8; MAX_CHUNK_BYTES * 2 + 5]).await.unwrap();
            big.0.finish(FinishMode::Close).await.unwrap();
            assert_eq!(rx2.await.unwrap(), vec![MAX_CHUNK_BYTES, MAX_CHUNK_BYTES, 5]);

            // 4-slot backpressure full + abort() unblocks write and sends BrokenPipe.
            let (rel_tx, rel_rx) = oneshot::channel();
            let (bp_tx, bp_rx) = oneshot::channel();
            let bp = test_writer(move |s| async move {
                let _ = rel_rx.await;
                let _ = bp_tx.send(collect_errs(s).await);
                Ok(())
            });
            for _ in 0..4 {
                bp.0.write(vec![1]).await.unwrap();
            }
            let write_fut = bp.0.write(vec![2]);
            let abort_fut = async {
                tokio::task::yield_now().await;
                let _ = rel_tx.send(());
                let _ = bp.0.finish(FinishMode::Abort).await;
            };
            assert!(matches!(tokio::join!(write_fut, abort_fut).0, Err(BoxliteError::InvalidState(_))));
            assert_eq!(bp_rx.await.unwrap(), vec![io::ErrorKind::BrokenPipe]);

            // Concurrent close() on failing upload never returns Ok; retry returns InvalidState.
            let (eof_tx, eof_rx) = oneshot::channel();
            let (gate_tx, gate_rx) = oneshot::channel();
            let fail_close = test_writer(move |mut s| async move {
                while s.next().await.is_some() {}
                let _ = eof_tx.send(());
                let _ = gate_rx.await;
                Err(int_err("unpack failed"))
            });
            let c1 = fail_close.0.finish(FinishMode::Close);
            let c2 = async {
                let _ = eof_rx.await;
                let _ = gate_tx.send(());
                fail_close.0.finish(FinishMode::Close).await
            };
            let (r1, r2) = tokio::join!(c1, c2);
            assert!(matches!(r1, Err(BoxliteError::Internal(m)) if m == "unpack failed"));
            assert!(matches!(r2, Err(BoxliteError::InvalidState(_))));

            // Cancelled close() preserves Closing(task); subsequent abort() aborts the task.
            let (started_tx, started_rx) = oneshot::channel();
            let (aborted_tx, aborted_rx) = oneshot::channel();
            let cancel_close = test_writer(move |mut s| async move {
                let _guard = OnDrop(Some(aborted_tx));
                while s.next().await.is_some() {}
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
                Ok(())
            });
            let inner = Arc::clone(&cancel_close.0);
            let handle = tokio::spawn(async move { inner.finish(FinishMode::Close).await });
            started_rx.await.unwrap();
            handle.abort();
            let _ = handle.await;
            cancel_close.0.finish(FinishMode::Abort).await.unwrap();
            aborted_rx.await.unwrap();

            // Early runner exit (error and empty-chunk Ok) transitions to Failed.
            let early_err = test_writer(|_| async { Err(int_err("boom")) });
            let early_ok = test_writer(|_| async { Ok(()) });
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert!(matches!(early_err.0.write(vec![1]).await, Err(BoxliteError::Internal(m)) if m == "boom"));
            assert!(matches!(early_ok.0.write(vec![]).await, Err(BoxliteError::Internal(m)) if m == "upload exited early"));
            assert!(matches!(early_ok.0.finish(FinishMode::Close).await, Err(BoxliteError::InvalidState(_))));

            // Dropping unclosed writer delivers BrokenPipe.
            let (drop_tx, drop_rx) = oneshot::channel();
            let unclosed = test_writer(move |s| async move {
                let _ = drop_tx.send(collect_errs(s).await);
                Ok(())
            });
            unclosed.0.write(vec![9]).await.unwrap();
            drop(unclosed);
            assert_eq!(drop_rx.await.unwrap(), vec![io::ErrorKind::BrokenPipe]);

            // CopyOutStream skips empty chunks, errors once, and stays sticky at EOF.
            let out = PyCopyOutStream::new(Box::pin(stream::iter(vec![
                Ok(vec![]),
                Ok(b"ab".into()),
                Ok(vec![]),
            ])));
            assert_eq!(out.0.next_chunk().await.unwrap(), Some(b"ab".to_vec()));
            assert_eq!(out.0.next_chunk().await.unwrap(), None);
            assert_eq!(out.0.next_chunk().await.unwrap(), None);
            let err_out = PyCopyOutStream::new(Box::pin(stream::iter(vec![
                Err(io::Error::other("io fail")),
                Ok(b"late".into()),
            ])));
            assert!(matches!(err_out.0.next_chunk().await, Err(BoxliteError::Internal(m)) if m.contains("io fail")));
            assert_eq!(err_out.0.next_chunk().await.unwrap(), None);
        });
    }

    struct OnDrop(Option<oneshot::Sender<()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            let _ = self.0.take().map(|tx| tx.send(()));
        }
    }

    fn test_writer_with_grace<F, Fut>(runner: F, grace: Duration) -> PyCopyInWriter
    where
        F: FnOnce(BoxStream<'static, io::Result<Vec<u8>>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = BoxliteResult<()>> + Send + 'static,
    {
        PyCopyInWriter::from_runner_with_grace(move |stream| Box::pin(runner(stream)), grace)
    }

    #[test]
    fn abort_bounds_stalled_upload_and_cancels_on_drop() {
        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            // Stalled upload after receiving BrokenPipe must still finish within grace + drain.
            let (err_tx, err_rx) = oneshot::channel();
            let (dropped_tx, mut dropped_rx) = oneshot::channel();
            let stalled = test_writer_with_grace(
                move |mut s| async move {
                    let _guard = OnDrop(Some(dropped_tx));
                    let first = s.next().await;
                    let _ = err_tx.send(first.map(|r| r.map_err(|e| e.kind())));
                    std::future::pending::<()>().await;
                    Ok(())
                },
                Duration::from_millis(50),
            );
            let res = tokio::time::timeout(
                Duration::from_millis(300),
                stalled.0.finish(FinishMode::Abort),
            )
            .await;
            assert!(res.is_ok(), "abort() hung on stalled upload task");
            res.unwrap().unwrap();
            assert_eq!(err_rx.await.unwrap(), Some(Err(io::ErrorKind::BrokenPipe)));
            assert!(
                dropped_rx.try_recv().is_ok(),
                "upload task should be aborted and drained before abort() returns"
            );

            // Cooperative cleanup completing within the grace window is not forcibly aborted.
            let (done_tx, mut done_rx) = oneshot::channel();
            let cooperative = test_writer_with_grace(
                move |s| async move {
                    let errs = collect_errs(s).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = done_tx.send(errs);
                    Ok(())
                },
                Duration::from_millis(300),
            );
            cooperative.0.finish(FinishMode::Abort).await.unwrap();
            assert_eq!(done_rx.try_recv().unwrap(), vec![io::ErrorKind::BrokenPipe]);

            // Cancelling the abort() future during grace wait must still abort the upload task.
            let (seen_tx, seen_rx) = oneshot::channel();
            let (cancel_drop_tx, cancel_drop_rx) = oneshot::channel();
            let stalled2 = test_writer_with_grace(
                move |mut s| async move {
                    let _guard = OnDrop(Some(cancel_drop_tx));
                    let _ = s.next().await;
                    let _ = seen_tx.send(());
                    std::future::pending::<()>().await;
                    Ok(())
                },
                Duration::from_secs(10),
            );
            let inner = Arc::clone(&stalled2.0);
            let abort_handle = tokio::spawn(async move { inner.finish(FinishMode::Abort).await });
            seen_rx.await.unwrap();
            while !matches!(*stalled2.0.state.lock().await, State::Aborted) {
                tokio::task::yield_now().await;
            }
            abort_handle.abort();
            let _ = abort_handle.await;
            assert!(
                tokio::time::timeout(Duration::from_millis(300), cancel_drop_rx)
                    .await
                    .is_ok(),
                "cancelling abort() future leaked upload task"
            );
        });
    }

    #[test]
    fn copy_in_abort_race_never_reports_clean_eof() {
        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            for _ in 0..200 {
                let (res_tx, res_rx) = oneshot::channel();
                let writer = test_writer_with_grace(
                    move |s| async move {
                        let _ = res_tx.send(collect_errs(s).await);
                        Ok(())
                    },
                    Duration::from_millis(200),
                );
                writer.0.finish(FinishMode::Abort).await.unwrap();
                assert_eq!(res_rx.await.unwrap(), vec![io::ErrorKind::BrokenPipe]);
            }
        });
    }

    #[test]
    fn copy_out_close_interrupts_stalled_read() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct StalledStream {
            polled: Option<oneshot::Sender<()>>,
            _on_drop: OnDrop,
        }
        impl futures::Stream for StalledStream {
            type Item = io::Result<Vec<u8>>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                if let Some(tx) = self.polled.take() {
                    let _ = tx.send(());
                }
                Poll::Pending
            }
        }

        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            // Concurrent close() interrupts a stalled read and releases the underlying stream.
            let (polled_tx, polled_rx) = oneshot::channel();
            let (dropped_tx, mut dropped_rx) = oneshot::channel();
            let out = PyCopyOutStream::new(Box::pin(StalledStream {
                polled: Some(polled_tx),
                _on_drop: OnDrop(Some(dropped_tx)),
            }));
            let reader1 = Arc::clone(&out.0);
            let read_handle1 = tokio::spawn(async move { reader1.next_chunk().await });
            polled_rx.await.unwrap();
            let reader2 = Arc::clone(&out.0);
            let read_handle2 = tokio::spawn(async move { reader2.next_chunk().await });
            tokio::task::yield_now().await;

            let close_res = tokio::time::timeout(Duration::from_millis(300), out.0.close()).await;
            assert!(close_res.is_ok(), "close() blocked on stalled next_chunk()");
            assert!(
                dropped_rx.try_recv().is_ok(),
                "underlying stream should be dropped before close() returns"
            );
            assert_eq!(read_handle1.await.unwrap().unwrap(), None);
            assert_eq!(read_handle2.await.unwrap().unwrap(), None);
            // Idempotent close and sticky EOF after close.
            out.0.close().await;
            assert_eq!(out.0.next_chunk().await.unwrap(), None);

            // Idempotent close when no read is pending still releases stream immediately.
            let (idle_drop_tx, mut idle_drop_rx) = oneshot::channel();
            let idle = PyCopyOutStream::new(Box::pin(StalledStream {
                polled: None,
                _on_drop: OnDrop(Some(idle_drop_tx)),
            }));
            idle.0.close().await;
            assert!(idle_drop_rx.try_recv().is_ok());
            idle.0.close().await;
            assert_eq!(idle.0.next_chunk().await.unwrap(), None);
        });
    }

    #[test]
    fn abort_interrupts_stalled_fail_open_task_within_grace() {
        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            let (in_fail_wait_tx, in_fail_wait_rx) = oneshot::channel();
            let (dropped_tx, mut dropped_rx) = oneshot::channel();
            let writer = test_writer_with_grace(
                move |stream| async move {
                    let _guard = OnDrop(Some(dropped_tx));
                    // Drop stream so write() sees channel closed and enters fail_open_task().
                    drop(stream);
                    let _ = in_fail_wait_tx.send(());
                    std::future::pending::<()>().await;
                    Ok(())
                },
                Duration::from_millis(50),
            );

            in_fail_wait_rx.await.unwrap();
            let write_inner = Arc::clone(&writer.0);
            let write_task = tokio::spawn(async move { write_inner.write(vec![1]).await });
            // Give write() a moment to enter fail_open_task() waiting on the stalled task.
            tokio::time::sleep(Duration::from_millis(20)).await;

            let abort_res = tokio::time::timeout(
                Duration::from_millis(300),
                writer.0.finish(FinishMode::Abort),
            )
            .await;
            assert!(
                abort_res.is_ok(),
                "abort() blocked on state lock held by fail_open_task()"
            );
            abort_res.unwrap().unwrap();
            assert!(
                dropped_rx.try_recv().is_ok(),
                "stalled upload task should be aborted before abort() returns"
            );
            let write_res = tokio::time::timeout(Duration::from_millis(300), write_task).await;
            assert!(write_res.is_ok(), "write() did not wake up on abort()");
            assert!(write_res.unwrap().unwrap().is_err());

            // Cancelling write() while waiting in fail_open_task() must not leak the task.
            let (in_fail2_tx, in_fail2_rx) = oneshot::channel();
            let (dropped2_tx, dropped2_rx) = oneshot::channel();
            let writer2 = test_writer_with_grace(
                move |stream| async move {
                    let _guard = OnDrop(Some(dropped2_tx));
                    drop(stream);
                    let _ = in_fail2_tx.send(());
                    std::future::pending::<()>().await;
                    Ok(())
                },
                Duration::from_secs(10),
            );
            in_fail2_rx.await.unwrap();
            let w2 = Arc::clone(&writer2.0);
            let wt2 = tokio::spawn(async move { w2.write(vec![2]).await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            wt2.abort();
            let _ = wt2.await;
            assert!(
                tokio::time::timeout(Duration::from_millis(300), dropped2_rx)
                    .await
                    .is_ok(),
                "cancelling write() during fail_open_task() leaked upload task"
            );
        });
    }

    #[test]
    fn cancelled_partial_write_poisons_close_and_aborts_task() {
        pyo3_async_runtimes::tokio::get_runtime().block_on(async {
            let release = Arc::new(tokio::sync::Notify::new());
            let release_clone = Arc::clone(&release);
            let (aborted_tx, aborted_rx) = oneshot::channel();
            let writer = test_writer(move |mut s| async move {
                let _guard = OnDrop(Some(aborted_tx));
                release_clone.notified().await;
                while let Some(item) = s.next().await {
                    if item.is_err() {
                        return Err(int_err("aborted"));
                    }
                }
                Ok(())
            });

            let wi = Arc::clone(&writer.0);
            let write_task =
                tokio::spawn(async move { wi.write(vec![0xCC; 6 * MAX_CHUNK_BYTES]).await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !write_task.is_finished(),
                "6 MiB write should block under 4-slot backpressure"
            );

            write_task.abort();
            let _ = write_task.await;
            release.notify_one();

            let close_res =
                tokio::time::timeout(Duration::from_millis(300), writer.0.finish(FinishMode::Close))
                    .await;
            assert!(close_res.is_ok(), "close() hung after cancelled partial write");
            assert!(
                close_res.unwrap().is_err(),
                "close() must fail after cancelled partial write instead of committing truncated tar"
            );
            assert!(
                writer.0.finish(FinishMode::CloseIfOpen).await.is_err(),
                "CloseIfOpen must fail after cancelled partial write"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(300), aborted_rx)
                    .await
                    .is_ok(),
                "backend upload task must be aborted after cancelled partial write"
            );
            writer.0.finish(FinishMode::Abort).await.unwrap();
        });
    }
}
