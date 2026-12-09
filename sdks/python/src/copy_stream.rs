use std::io;
use std::sync::Arc;

use boxlite::{BoxByteStream, BoxliteError, BoxliteResult, CopyOptions, LiteBox};
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use pyo3::{buffer::PyBuffer, exceptions::PyStopAsyncIteration, prelude::*, types::PyBytes};
use pyo3_async_runtimes::tokio::future_into_py;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::{select, task::JoinHandle};

use crate::util::map_err;

const MAX_CHUNK_BYTES: usize = 1024 * 1024;

enum State {
    Open(
        mpsc::Sender<io::Result<Vec<u8>>>,
        JoinHandle<BoxliteResult<()>>,
    ),
    Closing(JoinHandle<BoxliteResult<()>>),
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
    state: Mutex<State>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        match self.state.get_mut() {
            State::Open(..) => {
                let _ = self.cancel.send(true);
            }
            State::Closing(task) => {
                let _ = self.cancel.send(true);
                task.abort();
            }
            State::Closed | State::Aborted | State::Failed => {}
        }
    }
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
fn finish_failed(
    guard: &mut State,
    res: Result<BoxliteResult<()>, tokio::task::JoinError>,
    early_msg: &str,
) -> BoxliteError {
    *guard = State::Failed;
    match res.map_err(int_err) {
        Ok(Err(err)) | Err(err) => err,
        Ok(Ok(())) => int_err(early_msg),
    }
}
async fn fail_open_task(guard: &mut State, early_msg: &str) -> BoxliteError {
    let State::Open(_, task) = std::mem::replace(guard, State::Failed) else {
        unreachable!()
    };
    finish_failed(guard, task.await, early_msg)
}

impl PyCopyInWriter {
    pub(crate) fn open(handle: Arc<LiteBox>, dest: String, opts: CopyOptions) -> Self {
        Self::from_runner(move |stream| handle.copy_in_stream(stream, &dest, opts))
    }

    fn from_runner<F>(runner: F) -> Self
    where
        F: FnOnce(BoxStream<'static, io::Result<Vec<u8>>>) -> BoxFuture<'static, BoxliteResult<()>>,
    {
        let (tx, rx) = mpsc::channel(4);
        let (cancel, cancel_rx) = watch::channel(false);
        let stream = futures::stream::unfold(
            (rx, cancel_rx, false),
            |(mut rx, mut cancel_rx, done)| async move {
                if done || *cancel_rx.borrow() {
                    return (!done).then(|| (Err(pipe_err()), (rx, cancel_rx, true)));
                }
                select! {
                    biased;
                    Ok(()) = cancel_rx.changed() => Some((Err(pipe_err()), (rx, cancel_rx, true))),
                    item = rx.recv() => item.map(|chunk| (chunk, (rx, cancel_rx, false))),
                }
            },
        );
        let task = tokio::spawn(runner(Box::pin(stream)));
        Self(Arc::new(Inner {
            cancel,
            state: Mutex::new(State::Open(tx, task)),
        }))
    }
}

impl Inner {
    async fn write(&self, bytes: Vec<u8>) -> BoxliteResult<()> {
        let mut cancel_rx = self.cancel.subscribe();
        let mut guard = self.state.lock().await;
        if *cancel_rx.borrow() {
            return Err(inv("copy-in aborted"));
        }
        let State::Open(tx, task) = &mut *guard else {
            return Err(inv("copy-in writer is not open"));
        };
        if bytes.is_empty() {
            return if task.is_finished() {
                Err(fail_open_task(&mut guard, "upload exited early").await)
            } else {
                Ok(())
            };
        }
        let tx = tx.clone();
        let (mut single, buf) = if bytes.len() <= MAX_CHUNK_BYTES {
            (Some(bytes), Vec::new())
        } else {
            (None, bytes)
        };
        let mut offset = 0;
        while single.is_some() || offset < buf.len() {
            let chunk = single.take().unwrap_or_else(|| {
                let end = (offset + MAX_CHUNK_BYTES).min(buf.len());
                let slice = buf[offset..end].to_vec();
                offset = end;
                slice
            });
            let State::Open(_, task) = &mut *guard else {
                unreachable!()
            };
            select! {
                biased;
                _ = cancel_rx.changed() => return Err(inv("copy-in aborted")),
                res = task => return Err(finish_failed(&mut guard, res, "upload exited early")),
                res = tx.reserve() => match res {
                    Ok(permit) => permit.send(Ok(chunk)),
                    Err(_) => return Err(fail_open_task(&mut guard, "upload stream closed").await),
                },
            }
        }
        Ok(())
    }

    async fn finish(&self, mode: FinishMode) -> BoxliteResult<()> {
        if matches!(mode, FinishMode::Abort) {
            let _ = self.cancel.send(true);
            let pending = {
                let mut guard = self.state.lock().await;
                match std::mem::replace(&mut *guard, State::Aborted) {
                    State::Open(_, task) => Some(task),
                    State::Closing(task) => {
                        task.abort();
                        None
                    }
                    other => {
                        *guard = other;
                        None
                    }
                }
            };
            if let Some(task) = pending {
                let _ = task.await;
            }
            return Ok(());
        }
        let mut cancel_rx = self.cancel.subscribe();
        let mut guard = self.state.lock().await;
        if matches!(&*guard, State::Open(..)) {
            if let State::Open(_, task) = std::mem::replace(&mut *guard, State::Failed) {
                *guard = State::Closing(task);
            }
        }
        match &mut *guard {
            State::Closing(task) => {
                let pre_aborted = *cancel_rx.borrow();
                let outcome = if pre_aborted {
                    None
                } else {
                    select! {
                        biased;
                        _ = cancel_rx.changed() => None,
                        res = &mut *task => Some(res),
                    }
                };
                match outcome {
                    None => {
                        task.abort();
                        *guard = State::Aborted;
                        if pre_aborted && matches!(mode, FinishMode::CloseIfOpen) {
                            Ok(())
                        } else {
                            Err(inv("copy-in aborted"))
                        }
                    }
                    Some(res) => match res.map_err(int_err) {
                        Ok(Ok(())) => {
                            *guard = State::Closed;
                            Ok(())
                        }
                        Ok(Err(err)) | Err(err) => {
                            *guard = State::Failed;
                            Err(err)
                        }
                    },
                }
            }
            State::Closed => Ok(()),
            State::Aborted | State::Failed if matches!(mode, FinishMode::CloseIfOpen) => Ok(()),
            State::Aborted | State::Failed => Err(inv("copy-in writer is aborted or failed")),
            State::Open(..) => unreachable!(),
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
        let _ = self.0.cancel.send(true);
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
            let _ = slf.0.cancel.send(true);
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

#[pyclass(name = "CopyOutStream")]
pub struct PyCopyOutStream(Arc<Mutex<Option<BoxByteStream>>>);

impl PyCopyOutStream {
    pub(crate) fn new(stream: BoxByteStream) -> Self {
        Self(Arc::new(Mutex::new(Some(stream))))
    }
}

async fn next_chunk(stream: &Mutex<Option<BoxByteStream>>) -> BoxliteResult<Option<Vec<u8>>> {
    let mut guard = stream.lock().await;
    loop {
        let Some(inner) = guard.as_mut() else {
            return Ok(None);
        };
        match inner.next().await {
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
        }
    }
}

#[pymethods]
impl PyCopyOutStream {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __anext__<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let stream = Arc::clone(&self.0);
        future_into_py(py, async move {
            match next_chunk(&stream).await.map_err(map_err)? {
                Some(chunk) => Python::attach(|py| Ok(PyBytes::new(py, &chunk).unbind())),
                None => Err(PyStopAsyncIteration::new_err("")),
            }
        })
    }
    fn close<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let stream = Arc::clone(&self.0);
        future_into_py(py, async move {
            *stream.lock().await = None;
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
            struct OnDrop(Option<oneshot::Sender<()>>);
            impl Drop for OnDrop {
                fn drop(&mut self) {
                    let _ = self.0.take().map(|tx| tx.send(()));
                }
            }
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
            assert_eq!(next_chunk(&out.0).await.unwrap(), Some(b"ab".to_vec()));
            assert_eq!(next_chunk(&out.0).await.unwrap(), None);
            assert_eq!(next_chunk(&out.0).await.unwrap(), None);
            let err_out = PyCopyOutStream::new(Box::pin(stream::iter(vec![
                Err(io::Error::other("io fail")),
                Ok(b"late".into()),
            ])));
            assert!(matches!(next_chunk(&err_out.0).await, Err(BoxliteError::Internal(m)) if m.contains("io fail")));
            assert_eq!(next_chunk(&err_out.0).await.unwrap(), None);
        });
    }
}
