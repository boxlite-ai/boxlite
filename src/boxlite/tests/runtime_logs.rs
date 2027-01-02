//! Real VM coverage for the independent output observer.
mod common;

use boxlite::litebox::logs::{LogEvent, LogOutput, LogRecord, RuntimeLogs};
use boxlite::{AttachOptions, BoxCommand, BoxOptions, LiteBox};
use std::time::Duration;
use tokio::time::timeout;
use tokio_stream::StreamExt;

struct Fixture {
    handle: LiteBox,
    runtime: common::TestRuntime,
    _home: common::home::PerTestBoxHome,
}

impl Fixture {
    async fn new(script: Option<&str>, tty: bool) -> Self {
        let home = common::home::PerTestBoxHome::new();
        let runtime = common::TestRuntime::new(boxlite::runtime::options::BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: common::test_registries(),
            ..Default::default()
        })
        .unwrap();
        let options = BoxOptions {
            cmd: script.map(|s| vec!["sh".into(), "-c".into(), s.into()]),
            tty,
            ..common::alpine_opts()
        };
        let handle = runtime.create(options, None).await.unwrap();
        Self {
            handle,
            runtime,
            _home: home,
        }
    }

    async fn logs(&self) -> RuntimeLogs {
        self.handle
            .configure_runtime_logs(true)
            .await
            .unwrap()
            .unwrap()
    }

    async fn teardown(self) {
        let _ = self.handle.stop().await;
        self.runtime
            .shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT))
            .await
            .unwrap();
    }
}

async fn next(logs: &mut RuntimeLogs) -> LogEvent {
    timeout(Duration::from_secs(15), logs.recv())
        .await
        .unwrap()
        .expect("log ended early")
        .unwrap()
}

async fn collect(
    logs: &mut RuntimeLogs,
    main: bool,
    id: Option<&str>,
    code: i32,
) -> (Vec<u8>, Vec<u8>) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut ended = [false; 2];
    loop {
        let frame = next(logs).await;
        if let Some(id) = id {
            assert_eq!(frame.execution_id, id);
        }
        assert_eq!(frame.main, main);
        let (buf, stream, bytes, offset, total) = match frame.event.unwrap() {
            LogRecord::Output(o) => match o.event.unwrap() {
                LogOutput::Stdout(p) => (&mut out, 0, p.data, p.offset, p.total_bytes),
                LogOutput::Stderr(p) => (&mut err, 1, p.data, p.offset, p.total_bytes),
            },
            LogRecord::Exit(exit) => {
                assert_eq!(ended, [true, true]);
                assert!(!exit.output_failed);
                assert_eq!(exit.exit_code, code);
                return (out, err);
            }
            other => panic!("unexpected log event {other:?}"),
        };
        assert!(!ended[stream]);
        if let Some(total) = total {
            assert_eq!(total, buf.len() as u64);
            ended[stream] = true;
        } else {
            assert_eq!(offset, Some(buf.len() as u64));
            buf.extend(bytes);
        }
    }
}

#[tokio::test]
async fn runtime_logs_immediate_exit() {
    let f = Fixture::new(Some("printf first; printf last >&2; exit 7"), false).await;
    let mut logs = f.logs().await;
    assert!(f.handle.configure_runtime_logs(true).await.is_err());
    f.handle.start().await.unwrap();
    let (out, err) = collect(&mut logs, true, None, 7).await;
    assert_eq!(out, b"first");
    assert_eq!(err, b"last");
    assert!(
        timeout(Duration::from_secs(5), logs.recv())
            .await
            .unwrap()
            .is_none()
    );
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_main_attach_and_sigterm() {
    let f = Fixture::new(
        Some("trap 'echo tail >&2; exit 0' TERM; echo ready; while :; do sleep 0.1; done"),
        false,
    )
    .await;
    let mut logs = f.logs().await;
    f.handle.start().await.unwrap();
    let mut attached = f.handle.attach(AttachOptions::main()).await.unwrap();
    let mut stdout = attached.stdout().unwrap();
    assert!(
        timeout(Duration::from_secs(5), stdout.next())
            .await
            .unwrap()
            .unwrap()
            .contains("ready")
    );
    f.handle.stop().await.unwrap();
    let (out, err) = collect(&mut logs, true, None, 0).await;
    assert_eq!(out, b"ready\n");
    assert_eq!(err, b"tail\n");
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_implicit_start_and_exec() {
    let f = Fixture::new(None, false).await;
    let mut logs = f.logs().await;
    let mut exec = f
        .handle
        .exec(BoxCommand::new("sh").args(["-c", "echo normal; printf '\\377' >&2"]))
        .await
        .unwrap();
    assert!(
        exec.stdout()
            .unwrap()
            .next()
            .await
            .unwrap()
            .contains("normal")
    );
    assert_eq!(exec.wait().await.unwrap().exit_code, 0);
    let (out, err) = collect(&mut logs, false, Some(exec.id().as_str()), 0).await;
    assert_eq!(out, b"normal\n");
    assert_eq!(err, [255]);
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_exclude_ttys() {
    let f = Fixture::new(Some("echo hidden; sleep 60"), true).await;
    let mut logs = f.logs().await;
    f.handle.start().await.unwrap();
    let tty = f
        .handle
        .exec(BoxCommand::new("echo").arg("hidden").tty(true))
        .await
        .unwrap();
    assert_eq!(tty.wait().await.unwrap().exit_code, 0);
    let visible = f
        .handle
        .exec(BoxCommand::new("echo").arg("visible"))
        .await
        .unwrap();
    let (out, _) = collect(&mut logs, false, Some(visible.id().as_str()), 0).await;
    assert_eq!(out, b"visible\n");
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_disabled() {
    let f = Fixture::new(None, false).await;
    let mut pending = f.logs().await;
    assert!(
        f.handle
            .configure_runtime_logs(false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pending.recv().await.is_none());
    let mut exec = f
        .handle
        .exec(BoxCommand::new("echo").arg("normal"))
        .await
        .unwrap();
    assert!(
        exec.stdout()
            .unwrap()
            .next()
            .await
            .unwrap()
            .contains("normal")
    );
    assert!(f.handle.configure_runtime_logs(true).await.is_err());
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_slow_reader_observes_loss_without_blocking_exec() {
    let f = Fixture::new(None, false).await;
    let mut logs = f.logs().await;
    let writer = f
        .handle
        .exec(BoxCommand::new("sh").args(["-c", "head -c 16777216 /dev/zero; echo tail"]))
        .await
        .unwrap();
    let result = timeout(Duration::from_secs(15), writer.wait())
        .await
        .expect("unread logs must not stall the writer")
        .unwrap();
    assert_eq!(result.exit_code, 0);
    let mut position = 0;
    let mut lost = 0;
    let mut tail = Vec::new();
    let mut saw_total = false;
    loop {
        let frame = next(&mut logs).await;
        if frame.execution_id != *writer.id() {
            continue;
        }
        match frame.event.unwrap() {
            LogRecord::Output(event) => {
                if let Some(LogOutput::Stdout(bytes)) = event.event {
                    if let Some(total) = bytes.total_bytes {
                        assert!(!saw_total, "stdout end marker must appear once");
                        assert_eq!(total, 16_777_216 + 5);
                        assert_eq!(position, total);
                        saw_total = true;
                    } else if let Some(offset) = bytes.offset {
                        lost += offset.checked_sub(position).expect("monotone offsets");
                        position = offset + bytes.data.len() as u64;
                        tail.extend(bytes.data);
                        if tail.len() > 5 {
                            tail.drain(..tail.len() - 5);
                        }
                    }
                }
            }
            LogRecord::Exit(exit) => {
                assert_eq!(exit.exit_code, 0);
                assert!(!exit.output_failed);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_total, "stdout end marker must arrive");
    assert!(lost > 0, "lag must be observable through stream offsets");
    assert_eq!(tail, b"tail\n");
    f.teardown().await;
}

async fn verify_exec(handle: &LiteBox, logs: &mut RuntimeLogs, text: &str) {
    let exec = handle
        .exec(BoxCommand::new("echo").arg(text))
        .await
        .unwrap();
    let (out, _) = collect(logs, false, Some(exec.id().as_str()), 0).await;
    assert_eq!(out, format!("{text}\n").as_bytes());
}

#[tokio::test]
async fn runtime_logs_source_continues_across_clone_and_restore_is_fresh() {
    let f = Fixture::new(None, false).await;
    let mut source = f.logs().await;
    verify_exec(&f.handle, &mut source, "before").await;
    f.handle
        .snapshots()
        .create(Default::default(), "saved")
        .await
        .unwrap();
    let clone = f.handle.clone_box(Default::default(), None).await.unwrap();
    let mut cloned = clone.configure_runtime_logs(true).await.unwrap().unwrap();
    verify_exec(&clone, &mut cloned, "clone").await;
    verify_exec(&f.handle, &mut source, "after").await;
    clone.stop().await.unwrap();
    f.handle.stop().await.unwrap();
    let restored = f
        .runtime
        .get(f.handle.id().as_str())
        .await
        .unwrap()
        .unwrap();
    restored.snapshots().restore("saved").await.unwrap();
    let mut fresh = restored
        .configure_runtime_logs(true)
        .await
        .unwrap()
        .unwrap();
    verify_exec(&restored, &mut fresh, "restored").await;
    restored.stop().await.unwrap();
    f.teardown().await;
}

#[tokio::test]
async fn runtime_logs_disconnect_preserves_execution_and_attach() {
    let f = Fixture::new(Some("echo ready; sleep 60"), false).await;
    let mut logs = f.logs().await;
    f.handle.start().await.unwrap();
    assert!(next(&mut logs).await.main);
    drop(logs);

    let mut attached = f.handle.attach(AttachOptions::main()).await.unwrap();
    let mut stdout = attached.stdout().unwrap();
    assert!(
        timeout(Duration::from_secs(5), stdout.next())
            .await
            .unwrap()
            .unwrap()
            .contains("ready")
    );
    let exec = f.handle.exec(BoxCommand::new("true")).await.unwrap();
    assert_eq!(exec.wait().await.unwrap().exit_code, 0);
    f.teardown().await;
}
