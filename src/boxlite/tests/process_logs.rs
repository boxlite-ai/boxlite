//! `LiteBox::stream_logs`: the box-wide log stream that follows every non-TTY
//! session's stdout/stderr without taking any session's attach slot.
//!
//! Main commands that must not race the stream wait on a gate file; the test
//! opens it with an exec once the stream is connected.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use boxlite::{
    AttachOptions, BoxCommand, BoxOptions, BoxliteError, LiteBox, LogEvent, LogOffset, LogOutput,
    LogSource, LogStream,
};
use tokio_stream::StreamExt;

const DEADLINE: Duration = Duration::from_secs(60);
const GATE: &str = "while [ ! -e /tmp/go ]; do sleep 0.1; done";

type Seen = HashMap<(String, LogSource, LogOutput), Vec<u8>>;

struct Fixture {
    runtime: common::TestRuntime,
    handle: LiteBox,
    _home: boxlite_test_utils::home::PerTestBoxHome,
}

impl Fixture {
    async fn start(script: &str, tty: bool) -> Self {
        let home = boxlite_test_utils::home::PerTestBoxHome::new();
        let runtime = common::TestRuntime::new(boxlite::runtime::options::BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: common::test_registries(),
            ..Default::default()
        })
        .expect("create runtime");
        let options = BoxOptions {
            cmd: Some(vec!["sh".into(), "-c".into(), script.into()]),
            tty,
            ..common::alpine_opts()
        };
        let handle = runtime.create(options, None).await.expect("create box");
        handle.start().await.expect("start box");
        Self {
            runtime,
            handle,
            _home: home,
        }
    }

    async fn logs(&self, resume: Vec<LogOffset>) -> LogStream {
        // A dropped stream frees the guest's single slot asynchronously.
        tokio::time::timeout(DEADLINE, async {
            loop {
                match self.handle.stream_logs(resume.clone()).await {
                    Err(BoxliteError::AlreadyExists(_)) => {
                        tokio::time::sleep(Duration::from_millis(50)).await
                    }
                    other => return other.expect("open log stream"),
                }
            }
        })
        .await
        .expect("log stream opens before deadline")
    }

    /// Run an exec to completion and return its execution id.
    async fn run(&self, args: &[&str]) -> String {
        let execution = self
            .handle
            .exec(BoxCommand::new(args[0]).args(args[1..].iter().copied()))
            .await
            .expect("exec");
        let id = execution.id().to_string();
        execution.wait().await.expect("wait exec");
        id
    }

    async fn open_gate(&self) {
        self.run(&["touch", "/tmp/go"]).await;
    }

    async fn teardown(self) {
        let _ = self.handle.stop().await;
        let _ = self.runtime.remove(self.handle.id().as_str(), true).await;
        let _ = self
            .runtime
            .shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT))
            .await;
    }
}

async fn next(logs: &mut LogStream) -> LogEvent {
    tokio::time::timeout(DEADLINE, logs.next())
        .await
        .expect("log event before deadline")
        .expect("log stream open")
        .expect("log event")
}

/// Read until `done` holds, accumulating chunk bytes per (session, source, output).
/// Any gap fails the test.
async fn collect_until(
    logs: &mut LogStream,
    mut done: impl FnMut(&Seen, &LogEvent) -> bool,
) -> Seen {
    let mut seen = Seen::new();
    loop {
        let event = next(logs).await;
        match &event {
            LogEvent::Chunk {
                execution_id,
                source,
                output,
                data,
                ..
            } => seen
                .entry((execution_id.clone(), *source, *output))
                .or_default()
                .extend_from_slice(data),
            LogEvent::Gap { .. } => panic!("unexpected gap: {event:?}"),
            LogEvent::End { .. } => {}
        }
        if done(&seen, &event) {
            return seen;
        }
    }
}

fn text(seen: &Seen, source: LogSource, output: LogOutput) -> String {
    seen.iter()
        .filter(|((_, s, o), _)| *s == source && *o == output)
        .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
        .collect()
}

fn ends(execution: &str) -> impl Fn(&Seen, &LogEvent) -> bool + '_ {
    move |_, event| matches!(event, LogEvent::End { execution_id, .. } if execution_id == execution)
}

#[tokio::test]
async fn main_and_exec_output_arrive_labeled_by_session_and_stream() {
    let fixture = Fixture::start(
        &format!("{GATE}; echo out; echo err >&2; sleep 3600"),
        false,
    )
    .await;
    let mut logs = fixture.logs(vec![]).await;
    fixture.open_gate().await;

    let seen = collect_until(&mut logs, |seen, _| {
        text(seen, LogSource::Main, LogOutput::Stdout) == "out\n"
            && text(seen, LogSource::Main, LogOutput::Stderr) == "err\n"
    })
    .await;
    assert!(text(&seen, LogSource::Exec, LogOutput::Stdout).is_empty());

    let exec_id = fixture.run(&["echo", "hi"]).await;
    let seen = collect_until(&mut logs, ends(&exec_id)).await;
    assert_eq!(
        seen.get(&(exec_id.clone(), LogSource::Exec, LogOutput::Stdout)),
        Some(&b"hi\n".to_vec())
    );
    fixture.teardown().await;
}

/// Fast output right before the main command exits: every byte, including the
/// tail written just before power-off, must arrive without a gap.
#[tokio::test]
async fn fast_output_up_to_main_exit_arrives_complete() {
    const BYTES: u64 = 50 * 1024 * 1024;
    let fixture = Fixture::start(
        &format!("{GATE}; yes 0123456789abcde | head -c {BYTES}; echo last-line >&2"),
        false,
    )
    .await;
    let mut logs = fixture.logs(vec![]).await;
    fixture.open_gate().await;

    let mut received = 0u64;
    let mut stderr = Vec::new();
    let mut corrupt = false;
    let (stdout_total, stderr_total) = loop {
        match next(&mut logs).await {
            LogEvent::Chunk {
                source: LogSource::Main,
                output: LogOutput::Stdout,
                offset,
                data,
                ..
            } => {
                assert_eq!(offset, received, "stdout chunks arrive in order");
                // `yes` repeats this 16-byte line, so byte n is LINE[n % 16].
                const LINE: &[u8] = b"0123456789abcde\n";
                corrupt |= data
                    .iter()
                    .enumerate()
                    .any(|(i, byte)| *byte != LINE[((offset as usize) + i) % LINE.len()]);
                received += data.len() as u64;
            }
            LogEvent::Chunk {
                source: LogSource::Main,
                output: LogOutput::Stderr,
                data,
                ..
            } => stderr.extend_from_slice(&data),
            LogEvent::Gap { .. } => panic!("the stream fell behind the guest ring"),
            LogEvent::End {
                source: LogSource::Main,
                stdout_total,
                stderr_total,
                ..
            } => break (stdout_total, stderr_total),
            _ => {}
        }
    };

    assert!(!corrupt, "stdout bytes match what the command wrote");
    assert_eq!((received, stdout_total), (BYTES, BYTES));
    assert_eq!(stderr, b"last-line\n");
    assert_eq!(stderr_total, stderr.len() as u64);
    fixture.teardown().await;
}

#[tokio::test]
async fn attach_and_log_stream_both_receive_main_output() {
    let fixture = Fixture::start(
        &format!("{GATE}; while true; do echo tick; sleep 0.2; done"),
        false,
    )
    .await;
    let mut logs = fixture.logs(vec![]).await;
    let mut attached = fixture
        .handle
        .attach(AttachOptions::main())
        .await
        .expect("attach beside the log stream");
    fixture.open_gate().await;

    let mut attached_stdout = attached.stdout().expect("attached stdout");
    let from_attach = tokio::time::timeout(DEADLINE, attached_stdout.next())
        .await
        .expect("attach output before deadline")
        .expect("attach stream open");
    assert!(from_attach.contains("tick"));
    collect_until(&mut logs, |seen, _| {
        text(seen, LogSource::Main, LogOutput::Stdout).contains("tick")
    })
    .await;
    fixture.teardown().await;
}

#[tokio::test]
async fn a_reconnected_stream_resumes_from_its_offsets() {
    let fixture = Fixture::start(
        &format!(
            "{GATE}; echo one; while [ ! -e /tmp/two ]; do sleep 0.1; done; echo two; sleep 3600"
        ),
        false,
    )
    .await;
    let mut logs = fixture.logs(vec![]).await;
    fixture.open_gate().await;
    let seen = collect_until(&mut logs, |seen, _| {
        text(seen, LogSource::Main, LogOutput::Stdout) == "one\n"
    })
    .await;
    let (main_id, ..) = seen.keys().next().expect("main chunk").clone();
    drop(logs);

    fixture.run(&["touch", "/tmp/two"]).await;
    // Wait until "two" has been written while no stream is connected.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut logs = fixture
        .logs(vec![LogOffset {
            execution_id: main_id.clone(),
            stdout: 4,
            stderr: 0,
        }])
        .await;

    loop {
        if let LogEvent::Chunk {
            execution_id,
            offset,
            data,
            ..
        } = next(&mut logs).await
            && execution_id == main_id
        {
            assert_eq!((offset, data.as_slice()), (4, &b"two\n"[..]));
            break;
        }
    }
    fixture.teardown().await;
}

#[tokio::test]
async fn tty_sessions_are_not_collected() {
    let fixture = Fixture::start(&format!("{GATE}; echo on-a-terminal; sleep 3600"), true).await;
    let mut logs = fixture.logs(vec![]).await;
    fixture.open_gate().await;
    // The main command has printed by the time a later exec finishes.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let exec_id = fixture.run(&["echo", "hi"]).await;
    let seen = collect_until(&mut logs, ends(&exec_id)).await;
    assert!(
        text(&seen, LogSource::Main, LogOutput::Stdout).is_empty(),
        "a TTY main command produces no log events"
    );
    assert_eq!(text(&seen, LogSource::Exec, LogOutput::Stdout), "hi\n");
    fixture.teardown().await;
}
