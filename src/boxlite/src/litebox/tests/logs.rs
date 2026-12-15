use super::*;
use boxlite_shared::{ExecOutput, Stdout};

fn stdout_chunk(offset: u64, byte: u8) -> LogEvent {
    LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stdout(Stdout {
                data: vec![byte],
                offset: Some(offset),
                total_bytes: None,
            })),
        })),
    }
}

#[tokio::test]
async fn drop_oldest_queue_preserves_tail_and_terminal_events_without_blocking() {
    let (tx, mut rx) = channel();
    for i in 0..100u64 {
        assert!(tx.push(Ok(stdout_chunk(i, (i % 251) as u8))));
    }
    assert!(tx.push(Ok(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Output(ExecOutput {
            event: Some(LogOutput::Stdout(Stdout {
                data: Vec::new(),
                offset: None,
                total_bytes: Some(100),
            })),
        })),
    })));
    assert!(tx.push(Ok(LogEvent {
        execution_id: "exec-1".into(),
        main: true,
        event: Some(LogRecord::Exit(LogExit {
            exit_code: 0,
            duration_ms: 5,
            output_failed: false,
        })),
    })));
    drop(tx);

    let mut first_offset = None;
    let mut last_offset = None;
    let mut saw_total = None;
    let mut saw_exit = false;
    while let Some(item) = rx.recv().await {
        let frame = item.unwrap();
        match frame.event.unwrap() {
            LogRecord::Output(o) => {
                if let Some(LogOutput::Stdout(s)) = o.event {
                    if let Some(off) = s.offset {
                        first_offset.get_or_insert(off);
                        last_offset = Some(off);
                    }
                    if let Some(total) = s.total_bytes {
                        saw_total = Some(total);
                    }
                }
            }
            LogRecord::Exit(e) => {
                assert_eq!(e.exit_code, 0);
                saw_exit = true;
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        first_offset.unwrap() > 0,
        "oldest data frames must be evicted"
    );
    assert_eq!(last_offset, Some(99), "tail data frames must be preserved");
    assert_eq!(saw_total, Some(100), "stream end marker must be preserved");
    assert!(saw_exit, "exit event must be preserved");
}

#[tokio::test]
async fn drop_oldest_queue_notifies_sender_when_receiver_drops() {
    let (tx, rx) = channel();
    let closed = tokio::spawn(async move {
        tx.closed().await;
        assert!(!tx.push(Ok(stdout_chunk(0, b'x'))));
    });
    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), closed)
        .await
        .expect("sender must observe receiver drop promptly")
        .unwrap();
}
