use std::io;
use std::sync::Arc;
use std::time::Duration;

use boxlite::BoxliteError;
use boxlite_shared::BoxByteStream;
use futures::StreamExt;
use napi::bindgen_prelude::Buffer;
use tokio::sync::{Barrier, Notify, oneshot};

use super::{COPY_IN_CHANNEL_CAPACITY, JsCopyInWriter, JsCopyOutStream};

#[tokio::test]
async fn copy_in_writer_streams_chunks_and_closes_cleanly() {
    let (done_tx, done_rx) = oneshot::channel();
    let writer = JsCopyInWriter::from_consumer(move |mut stream| async move {
        let mut received = Vec::new();
        while let Some(item) = stream.next().await {
            received.extend_from_slice(&item.unwrap());
        }
        done_tx.send(received).unwrap();
        Ok(())
    });

    writer
        .write(Buffer::from(b"hello ".to_vec()))
        .await
        .unwrap();
    writer.write(Buffer::from(Vec::new())).await.unwrap();
    writer.write(Buffer::from(b"world".to_vec())).await.unwrap();
    writer.close().await.unwrap();
    // Repeated close is idempotent.
    writer.close().await.unwrap();

    assert_eq!(done_rx.await.unwrap(), b"hello world");
    let err = writer
        .write(Buffer::from(b"late".to_vec()))
        .await
        .unwrap_err();
    assert!(err.reason.contains("invalid state"));
}

#[tokio::test]
async fn copy_in_writer_enforces_backpressure_and_aborts_unblocking_write() {
    let release = Arc::new(Notify::new());
    let release_clone = Arc::clone(&release);
    let (err_tx, err_rx) = oneshot::channel();

    let writer = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            release_clone.notified().await;
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    let _ = err_tx.send(err.kind());
                    return Err(BoxliteError::Internal(err.to_string()));
                }
            }
            Ok(())
        },
    ));

    for i in 0..COPY_IN_CHANNEL_CAPACITY {
        writer.write(Buffer::from(vec![i as u8])).await.unwrap();
    }

    let writer_for_write = Arc::clone(&writer);
    let blocked_write =
        tokio::spawn(async move { writer_for_write.write(Buffer::from(vec![99])).await });

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !blocked_write.is_finished(),
        "write past bounded capacity should block under backpressure"
    );

    release.notify_one();
    writer.abort().await.unwrap();
    // Repeated abort is idempotent.
    writer.abort().await.unwrap();

    let write_err = blocked_write.await.unwrap().unwrap_err();
    assert!(write_err.reason.contains("invalid state"));
    assert_eq!(err_rx.await.unwrap(), io::ErrorKind::BrokenPipe);

    let close_err = writer.close().await.unwrap_err();
    assert!(close_err.reason.contains("invalid state"));
}

#[tokio::test]
async fn copy_in_writer_surfaces_early_consumer_error_on_write_and_close() {
    let writer = JsCopyInWriter::from_consumer(|stream| async move {
        drop(stream);
        Err(BoxliteError::InvalidArgument(
            "overwrite=false rejected".into(),
        ))
    });

    tokio::task::yield_now().await;
    let err = writer
        .write(Buffer::from(b"payload".to_vec()))
        .await
        .unwrap_err();
    assert!(err.reason.contains("overwrite=false rejected"));

    let close_err = writer.close().await.unwrap_err();
    assert!(close_err.reason.contains("invalid state"));
    writer.abort().await.unwrap();
}

#[tokio::test]
async fn copy_in_writer_surfaces_consumer_error_on_close() {
    let writer = JsCopyInWriter::from_consumer(|mut stream| async move {
        while stream.next().await.is_some() {}
        Err(BoxliteError::Storage("corrupt tar archive".into()))
    });

    writer
        .write(Buffer::from(b"bad-tar".to_vec()))
        .await
        .unwrap();
    let err = writer.close().await.unwrap_err();
    assert!(err.reason.contains("corrupt tar archive"));

    let second = writer.close().await.unwrap_err();
    assert!(second.reason.contains("invalid state"));
}

#[tokio::test]
async fn copy_in_writer_drop_without_close_delivers_abort_error() {
    let (err_tx, err_rx) = oneshot::channel();
    let writer = JsCopyInWriter::from_consumer(move |mut stream| async move {
        while let Some(item) = stream.next().await {
            if let Err(err) = item {
                let _ = err_tx.send(err.kind());
                return Err(BoxliteError::Internal(err.to_string()));
            }
        }
        Ok(())
    });

    writer
        .write(Buffer::from(b"partial".to_vec()))
        .await
        .unwrap();
    drop(writer);

    assert_eq!(err_rx.await.unwrap(), io::ErrorKind::BrokenPipe);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_in_writer_abort_and_drop_never_signal_clean_eof_on_empty_channel() {
    for use_drop in [false, true] {
        for _ in 0..50 {
            let (ready_tx, ready_rx) = oneshot::channel();
            let (outcome_tx, outcome_rx) = oneshot::channel();
            let writer = JsCopyInWriter::from_consumer(move |mut stream| async move {
                let _ = ready_tx.send(());
                let outcome = match stream.next().await {
                    Some(Err(err)) => Ok(err.kind()),
                    Some(Ok(_)) => Err("unexpected data chunk"),
                    None => Err("unexpected clean EOF"),
                };
                let _ = outcome_tx.send(outcome);
                Ok(())
            });
            ready_rx.await.unwrap();
            if use_drop {
                drop(writer);
            } else {
                writer.abort().await.unwrap();
            }
            assert_eq!(outcome_rx.await.unwrap(), Ok(io::ErrorKind::BrokenPipe));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_in_writer_cancel_before_close_and_poll_race_never_produce_clean_eof() {
    // 1. Cancel before consumer polls (and before close()): must yield BrokenPipe, never clean EOF.
    for prefill in [false, true] {
        let release = Arc::new(Notify::new());
        let release_clone = Arc::clone(&release);
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let writer = Arc::new(JsCopyInWriter::from_consumer(
            move |mut stream| async move {
                release_clone.notified().await;
                let mut saw_abort = None;
                while let Some(item) = stream.next().await {
                    if let Err(err) = item {
                        saw_abort = Some(err.kind());
                    }
                }
                let _ = outcome_tx.send(saw_abort);
                Ok(())
            },
        ));

        if prefill {
            writer
                .write(Buffer::from(b"buffered".to_vec()))
                .await
                .unwrap();
        }

        let abort_writer = Arc::clone(&writer);
        let abort_task = tokio::spawn(async move { abort_writer.abort().await });
        // Wait until terminate_open transitions state to Terminated before releasing consumer or calling close().
        while writer.write(Buffer::from(Vec::new())).await.is_ok() {
            tokio::task::yield_now().await;
        }
        let close_err = writer.close().await.unwrap_err();
        assert!(
            close_err.reason.contains("invalid state"),
            "unexpected close error after abort: {close_err}"
        );
        release.notify_one();
        abort_task.await.unwrap().unwrap();

        assert_eq!(
            outcome_rx.await.unwrap(),
            Some(io::ErrorKind::BrokenPipe),
            "cancelled copy-in stream (prefill={prefill}) must not terminate as clean EOF"
        );
    }

    // 2. Concurrent poll/abort race right after reading a chunk (empty channel re-entry into select!).
    for _ in 0..2000 {
        let barrier = Arc::new(Barrier::new(2));
        let barrier_c = Arc::clone(&barrier);
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let writer = JsCopyInWriter::from_consumer(move |mut stream| async move {
            let first = stream
                .next()
                .await
                .expect("expected initial chunk")
                .unwrap();
            assert_eq!(first, b"chunk");
            barrier_c.wait().await;
            let mut saw_abort = None;
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    saw_abort = Some(err.kind());
                }
            }
            let _ = outcome_tx.send(saw_abort);
            Ok(())
        });

        writer.write(Buffer::from(b"chunk".to_vec())).await.unwrap();
        barrier.wait().await;
        writer.abort().await.unwrap();

        assert_eq!(
            outcome_rx.await.unwrap(),
            Some(io::ErrorKind::BrokenPipe),
            "raced abort must yield BrokenPipe instead of clean EOF"
        );
    }
}

#[tokio::test]
async fn copy_in_writer_concurrent_close_never_returns_ok_on_consumer_failure() {
    let gate = Arc::new(Notify::new());
    let gate_clone = Arc::clone(&gate);
    let writer = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            while stream.next().await.is_some() {}
            gate_clone.notified().await;
            Err(BoxliteError::Storage("extract failed".into()))
        },
    ));

    let w1 = Arc::clone(&writer);
    let w2 = Arc::clone(&writer);
    let t1 = tokio::spawn(async move { w1.close().await });
    let t2 = tokio::spawn(async move { w2.close().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    gate.notify_one();

    let r1 = t1.await.unwrap();
    let r2 = t2.await.unwrap();
    assert!(r1.is_err(), "first close must fail on consumer error");
    assert!(
        r2.is_err(),
        "concurrent close must not report Ok on consumer error"
    );
}

#[tokio::test]
async fn copy_out_stream_reads_chunks_skips_empty_and_handles_eof() {
    let items: Vec<io::Result<Vec<u8>>> = vec![
        Ok(Vec::new()),
        Ok(b"chunk-1".to_vec()),
        Ok(Vec::new()),
        Ok(b"chunk-2".to_vec()),
    ];
    let stream = JsCopyOutStream::new(Box::pin(futures::stream::iter(items)));

    assert_eq!(
        stream.next().await.unwrap().as_deref(),
        Some(&b"chunk-1"[..])
    );
    assert_eq!(
        stream.next().await.unwrap().as_deref(),
        Some(&b"chunk-2"[..])
    );
    assert!(stream.next().await.unwrap().is_none());
    assert!(stream.next().await.unwrap().is_none());
    stream.close().await.unwrap();
}

#[tokio::test]
async fn copy_out_stream_error_is_terminal() {
    let items: Vec<io::Result<Vec<u8>>> = vec![
        Ok(b"first".to_vec()),
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated")),
        Ok(b"unreachable".to_vec()),
    ];
    let stream = JsCopyOutStream::new(Box::pin(futures::stream::iter(items)));

    assert_eq!(stream.next().await.unwrap().as_deref(), Some(&b"first"[..]));
    let err = stream.next().await.err().expect("expected stream error");
    assert!(err.reason.contains("truncated"));
    assert!(stream.next().await.unwrap().is_none());
}

#[tokio::test]
async fn copy_out_stream_close_interrupts_pending_next_and_is_idempotent() {
    let pending: BoxByteStream = Box::pin(futures::stream::pending());
    let stream = Arc::new(JsCopyOutStream::new(pending));

    let reader = Arc::clone(&stream);
    let next_task = tokio::spawn(async move { reader.next().await });

    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!next_task.is_finished());

    stream.close().await.unwrap();
    stream.close().await.unwrap();

    assert!(next_task.await.unwrap().unwrap().is_none());
    assert!(stream.next().await.unwrap().is_none());
}

#[tokio::test]
async fn copy_in_writer_splits_large_buffer_into_1mib_chunks() {
    const ONE_MIB: usize = 1024 * 1024;
    let payload: Vec<u8> = (0..(4 * ONE_MIB + 512 * 1024))
        .map(|i| (i % 251) as u8)
        .collect();
    let expected = payload.clone();
    let (done_tx, done_rx) = oneshot::channel();

    let writer = JsCopyInWriter::from_consumer(move |mut stream| async move {
        let mut sizes = Vec::new();
        let mut received = Vec::new();
        while let Some(item) = stream.next().await {
            let chunk = item.unwrap();
            sizes.push(chunk.len());
            received.extend_from_slice(&chunk);
        }
        done_tx.send((sizes, received)).unwrap();
        Ok(())
    });

    writer.write(Buffer::from(payload)).await.unwrap();
    writer.close().await.unwrap();

    let (sizes, received) = done_rx.await.unwrap();
    assert!(
        sizes.iter().all(|&len| len > 0 && len <= ONE_MIB),
        "expected every chunk <= 1 MiB, got {sizes:?}"
    );
    assert_eq!(received, expected);
}

#[tokio::test]
async fn copy_in_writer_abort_bounds_stalled_consumer_and_interrupts_closing() {
    struct OnDrop(Option<oneshot::Sender<()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    // (a) Stalled upload in Open state: abort() must return in bounded time and terminate the task.
    let (seen_tx, seen_rx) = oneshot::channel();
    let (dropped_tx, mut dropped_rx) = oneshot::channel();
    let stalled = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            let _guard = OnDrop(Some(dropped_tx));
            let _ = stream.next().await;
            let _ = seen_tx.send(());
            std::future::pending::<()>().await;
            Ok(())
        },
    ));
    let abort_res = tokio::time::timeout(Duration::from_secs(3), stalled.abort()).await;
    assert!(
        abort_res.is_ok(),
        "abort() hung on stalled upload task in Open state"
    );
    abort_res.unwrap().unwrap();
    seen_rx.await.unwrap();
    assert!(
        dropped_rx.try_recv().is_ok(),
        "stalled upload task should be aborted before abort() returns"
    );

    // (b) Concurrent abort() while close() is waiting on a stalled upload must unblock both promptly.
    let (eof_tx, eof_rx) = oneshot::channel();
    let (dropped2_tx, mut dropped2_rx) = oneshot::channel();
    let closing = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            let _guard = OnDrop(Some(dropped2_tx));
            while stream.next().await.is_some() {}
            let _ = eof_tx.send(());
            std::future::pending::<()>().await;
            Ok(())
        },
    ));
    let close_writer = Arc::clone(&closing);
    let close_task = tokio::spawn(async move { close_writer.close().await });
    eof_rx.await.unwrap();

    let abort2_res = tokio::time::timeout(Duration::from_secs(3), closing.abort()).await;
    assert!(
        abort2_res.is_ok(),
        "abort() hung while close() waited on a stalled upload task"
    );
    abort2_res.unwrap().unwrap();
    assert!(
        dropped2_rx.try_recv().is_ok(),
        "stalled upload task should be aborted during close()"
    );
    let close_res = tokio::time::timeout(Duration::from_secs(1), close_task).await;
    assert!(
        close_res.is_ok(),
        "close() did not unblock after concurrent abort()"
    );
    assert!(close_res.unwrap().unwrap().is_err());
}

#[tokio::test]
async fn copy_in_writer_serializes_concurrent_writes_without_interleaving() {
    const ONE_MIB: usize = 1024 * 1024;
    let a_len = 6 * ONE_MIB;
    let b_len = 2 * ONE_MIB;
    let gate = Arc::new(Notify::new());
    let gate_clone = Arc::clone(&gate);
    let (done_tx, done_rx) = oneshot::channel();

    let writer = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            gate_clone.notified().await;
            let mut received = Vec::new();
            while let Some(item) = stream.next().await {
                received.extend_from_slice(&item.unwrap());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            done_tx.send(received).unwrap();
            Ok(())
        },
    ));

    let wa = Arc::clone(&writer);
    let ta = tokio::spawn(async move { wa.write(Buffer::from(vec![0xAA; a_len])).await });
    let wb = Arc::clone(&writer);
    let tb = tokio::spawn(async move { wb.write(Buffer::from(vec![0xBB; b_len])).await });
    // Let both tasks fill/queue against the bounded channel before releasing the consumer.
    tokio::time::sleep(Duration::from_millis(20)).await;

    gate.notify_one();
    ta.await.unwrap().unwrap();
    tb.await.unwrap().unwrap();
    writer.close().await.unwrap();

    let received = done_rx.await.unwrap();
    assert_eq!(received.len(), a_len + b_len);
    let a_then_b = received[..a_len].iter().all(|&b| b == 0xAA)
        && received[a_len..].iter().all(|&b| b == 0xBB);
    let b_then_a = received[..b_len].iter().all(|&b| b == 0xBB)
        && received[b_len..].iter().all(|&b| b == 0xAA);
    assert!(
        a_then_b || b_then_a,
        "concurrent writes interleaved bytes across chunks"
    );
}

#[tokio::test]
async fn copy_in_writer_abort_interrupts_stalled_failing_task() {
    struct OnDrop(Option<oneshot::Sender<()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let (ready_tx, ready_rx) = oneshot::channel();
    let (dropped_tx, mut dropped_rx) = oneshot::channel();
    let writer = Arc::new(JsCopyInWriter::from_consumer_with_grace(
        move |stream| async move {
            let _guard = OnDrop(Some(dropped_tx));
            drop(stream);
            let _ = ready_tx.send(());
            std::future::pending::<()>().await;
            Ok(())
        },
        Duration::from_millis(50),
    ));

    ready_rx.await.unwrap();
    let ww = Arc::clone(&writer);
    let write_task = tokio::spawn(async move { ww.write(Buffer::from(vec![1])).await });
    tokio::time::sleep(Duration::from_millis(20)).await;

    let abort_res = tokio::time::timeout(Duration::from_millis(300), writer.abort()).await;
    assert!(
        abort_res.is_ok(),
        "abort() hung while write() waited on failing task"
    );
    abort_res.unwrap().unwrap();
    assert!(
        dropped_rx.try_recv().is_ok(),
        "stalled failing task should be aborted before abort() returns"
    );
    let write_res = tokio::time::timeout(Duration::from_millis(300), write_task).await;
    assert!(write_res.is_ok(), "write() did not wake up after abort()");
    assert!(write_res.unwrap().unwrap().is_err());
}

#[tokio::test]
async fn copy_in_writer_cancelled_partial_write_poisons_close() {
    const ONE_MIB: usize = 1024 * 1024;
    let release = Arc::new(Notify::new());
    let release_clone = Arc::clone(&release);
    let (aborted_tx, aborted_rx) = oneshot::channel();

    struct OnDrop(Option<oneshot::Sender<()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let writer = Arc::new(JsCopyInWriter::from_consumer(
        move |mut stream| async move {
            let _guard = OnDrop(Some(aborted_tx));
            release_clone.notified().await;
            while let Some(item) = stream.next().await {
                if item.is_err() {
                    return Err(BoxliteError::Internal("aborted".into()));
                }
            }
            Ok(())
        },
    ));

    let ww = Arc::clone(&writer);
    let write_task =
        tokio::spawn(async move { ww.write(Buffer::from(vec![0xCC; 6 * ONE_MIB])).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !write_task.is_finished(),
        "6 MiB write should block under 4-slot backpressure"
    );

    write_task.abort();
    let _ = write_task.await;
    release.notify_one();

    let close_res = tokio::time::timeout(Duration::from_millis(300), writer.close()).await;
    assert!(
        close_res.is_ok(),
        "close() hung after cancelled partial write"
    );
    assert!(
        close_res.unwrap().is_err(),
        "close() must fail after a cancelled partial write instead of committing truncated tar"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), aborted_rx)
            .await
            .is_ok(),
        "backend upload task must be aborted after cancelled partial write"
    );
    writer.abort().await.unwrap();
}
