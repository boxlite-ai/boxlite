//! Drive the Simple API with a REST handle so the peer controls output boundaries.

use super::*;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use std::sync::mpsc;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone)]
enum Script {
    ReadStdin(mpsc::Sender<bool>),
    Output(&'static [&'static [u8]]),
}

// Accept EOF even before the first heartbeat. A missing EOF counts only if the
// client answers a ping both before and after the observation window.
async fn eof_or_pong(socket: &mut WebSocket) -> bool {
    loop {
        match socket.recv().await.unwrap().unwrap() {
            Message::Ping(_) => continue,
            Message::Pong(_) => return false,
            Message::Text(text) => {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(frame, json!({"type": "stdin_eof"}));
                return true;
            }
            other => panic!("unexpected stdin frame {other:?}"),
        }
    }
}

async fn wait_for_eof(socket: &mut WebSocket) -> bool {
    match timeout(Duration::from_secs(1), eof_or_pong(socket)).await {
        Ok(true) => true,
        Ok(false) => panic!("unsolicited pong while waiting for stdin EOF"),
        Err(_) => {
            socket.send(Message::Ping("alive".into())).await.unwrap();
            eof_or_pong(socket).await
        }
    }
}

async fn attach(mut socket: WebSocket, script: Script) {
    socket.send(Message::Ping("ready".into())).await.unwrap();
    let early_eof = eof_or_pong(&mut socket).await;
    let frames: &'static [&[u8]] = match script {
        Script::ReadStdin(observed) => {
            let eof = early_eof || wait_for_eof(&mut socket).await;
            observed.send(eof).unwrap();
            // Release the synchronous caller even when the peer had to supply EOF.
            &[b"\x010\n"]
        }
        Script::Output(frames) => frames,
    };
    for &frame in frames {
        socket.send(Message::Binary(frame.into())).await.unwrap();
    }
    let exit = json!({"type": "exit", "exit_code": 0}).to_string();
    socket.send(Message::Text(exit.into())).await.unwrap();
}

fn loopback_runner(script: Script) -> BoxRunner {
    let runtime = create_tokio_runtime().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let info = json!({
        "box_id": "b1", "status": "Running", "image": "alpine",
        "cpus": 1, "memory_mib": 128, "pid": 1,
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    });
    let app = Router::new()
        .route("/v1/boxes/b1", get(move || async move { Json(info) }))
        .route(
            "/v1/boxes/b1/exec",
            post(|| async { Json(json!({"execution_id": "e1"})) }),
        )
        .route(
            "/v1/boxes/b1/executions/e1/attach",
            get(move |upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |socket| attach(socket, script))
            }),
        );
    runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let rest = BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(url)).unwrap();
    let handle = runtime.block_on(rest.get("b1")).unwrap().unwrap();
    let id = handle.id().clone();
    BoxRunner::new(rest, handle, id, runtime)
}

fn run(script: Script) -> (String, String) {
    // The production attach pump can reconnect for minutes. A broken fixture
    // or a blocked C call must fail independently of the EOF observation.
    let (done, result) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut runner = loopback_runner(script);
        let mut output = ptr::null_mut();
        let args = [c"-c".as_ptr()];
        // SAFETY: The stack runner and argument storage outlive the call. Copy
        // both owned strings before releasing the result through the C API.
        unsafe {
            let code = boxlite_simple_run(
                &mut runner,
                c"wc".as_ptr(),
                args.as_ptr(),
                1,
                &mut output,
                ptr::null_mut(),
            );
            assert_eq!(code, BoxliteErrorCode::Ok);
            let value = output.as_ref().unwrap();
            assert!(!value.stdout_text.is_null() && !value.stderr_text.is_null());
            let stdout = CStr::from_ptr(value.stdout_text).to_owned();
            let stderr = CStr::from_ptr(value.stderr_text).to_owned();
            let exit = value.exit_code;
            boxlite_result_free(output);
            assert_eq!(exit, 0);
            done.send((stdout.into_string().unwrap(), stderr.into_string().unwrap()))
                .unwrap();
        }
    });
    let output = result
        .recv_timeout(Duration::from_secs(20))
        .expect("Simple run failed or stalled");
    worker.join().unwrap();
    output
}

#[test]
fn one_shot_stdin() {
    let (observed, eof) = mpsc::channel();
    assert_eq!(run(Script::ReadStdin(observed)), ("0\n".into(), "".into()));
    match eof.try_recv().unwrap() {
        true => println!("CONFORMANCE stdin.c pass"),
        false => println!("CONFORMANCE stdin.c no-eof"),
    }
}

#[test]
fn output_chunks() {
    // Binary attach frames start with channel 1 (stdout) or 2 (stderr).
    assert_eq!(run(Script::Output(&[])), ("".into(), "".into()));
    let single = run(Script::Output(&[b"\x01ab", b"\x02ab\n"]));
    assert_eq!(single, ("ab".into(), "ab\n".into()));
    let split = run(Script::Output(&[b"\x01a", b"\x02a", b"\x01b", b"\x02b\n"]));
    let newline = run(Script::Output(&[
        b"\x01a\n", b"\x02a\n", b"\x01b", b"\x02b\n",
    ]));
    if split == single {
        assert_eq!(newline, ("a\nb".into(), "a\nb\n".into()));
        println!("CONFORMANCE chunks.c pass");
    } else {
        assert_eq!(split, ("a\nb".into(), "a\nb\n".into()));
        assert_eq!(newline, ("a\n\nb".into(), "a\n\nb\n".into()));
        println!("CONFORMANCE chunks.c inserted-newlines");
    }
}

fn sizes(memory: Option<i32>, disk: Option<i32>) -> (Option<u32>, Option<u64>) {
    let mut opts = ptr::null_mut();
    // SAFETY: Each observation owns a fresh handle until both fields are copied.
    unsafe {
        let code = boxlite_options_new(c"alpine".as_ptr(), &mut opts, ptr::null_mut());
        assert_eq!(code, BoxliteErrorCode::Ok);
        if let Some(mib) = memory {
            boxlite_options_set_memory(opts, mib);
        }
        if let Some(gb) = disk {
            boxlite_options_set_disk_size_gb(opts, gb);
        }
        let options = &opts.as_ref().unwrap().options;
        let values = (options.memory_mib, options.disk_size_gb);
        boxlite_options_free(opts);
        values
    }
}

#[test]
fn explicit_zero_sizes() {
    assert_eq!(sizes(None, None), (None, None));
    assert_eq!(sizes(Some(128), Some(1)), (Some(128), Some(1)));
    match sizes(Some(0), None) {
        (Some(0), None) => println!("CONFORMANCE memory.c pass"),
        (None, None) => println!("CONFORMANCE memory.c omitted"),
        other => panic!("unexpected zero-memory conversion {other:?}"),
    }
    match sizes(None, Some(0)) {
        (None, Some(0)) => println!("CONFORMANCE disk.c pass"),
        (None, None) => println!("CONFORMANCE disk.c omitted"),
        other => panic!("unexpected zero-disk conversion {other:?}"),
    }
}
