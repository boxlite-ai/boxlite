//! Explicit hardware test: the isolated control plane owns a real local VM.
//! Run through with_endpoints.py after building the native host runtime.
#[allow(dead_code)]
#[path = "../tests/support/mod.rs"]
mod support;

use boxlite_rest::{
    BoxCommand, BoxID, BoxOptions, BoxliteOptions, BoxliteRestOptions, BoxliteRuntime,
    experimental::RuntimeBuilder, runtime::LocalInventory,
};
use cp_contracts::dispatch::Resources;
use cp_runner::next::{Evidence, Instance, InstanceRuntime, RuntimeError};
use futures::{FutureExt, SinkExt, StreamExt, future::BoxFuture};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use support::{Rig, Test, Timeouts};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};
use uuid::Uuid;

// Use the platform's installed shim on hosts without Linux cgroups. The
// production Instance implementation on LiteBox performs launch and exec.
struct Local {
    engine: BoxliteRuntime,
    inventory: LocalInventory,
}
type Reply<'a, T> = BoxFuture<'a, Result<T, RuntimeError>>;
impl InstanceRuntime for Local {
    fn create(
        &self,
        id: String,
        name: String,
        options: BoxOptions,
    ) -> Reply<'_, (Box<dyn Instance>, bool)> {
        Box::pin(async move {
            let id = BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?;
            let (bx, new) = self.inventory.get_or_create(id, name, options).await?;
            Ok((Box::new(bx) as Box<dyn Instance>, new))
        })
    }
    fn get(&self, id: String, by_name: bool) -> Reply<'_, Box<dyn Instance>> {
        Box::pin(async move {
            let found = if by_name {
                self.engine.get(&id).await?
            } else {
                self.inventory
                    .instance(&BoxID::parse(&id).ok_or(RuntimeError::InvalidInput)?)
                    .await?
            };
            Ok(Box::new(found.ok_or(RuntimeError::Missing)?) as Box<dyn Instance>)
        })
    }
    fn remove(&self, id: String) -> Reply<'_, ()> {
        Box::pin(async move { Ok(self.engine.remove(&id, true).await?) })
    }
    fn remove_orphan(&self, _: String) -> Reply<'_, ()> {
        Box::pin(async { Err(RuntimeError::Unknown) })
    }
    fn evidence(&self, id: String) -> Reply<'_, Evidence> {
        Box::pin(async move {
            let found = self.engine.get(&id).await?;
            let gone = found.is_none();
            let stopped = match found {
                Some(bx) => bx.info().await?.status == boxlite_rest::BoxStatus::Stopped,
                None => true,
            };
            Ok(Evidence {
                empty: stopped,
                directory_gone: gone,
            })
        })
    }
    fn sweep(&self, _: Vec<String>) -> Reply<'_, usize> {
        // Each invocation starts with a fresh temporary home.
        Box::pin(async { Ok(0) })
    }
}

#[tokio::main]
async fn main() -> Test {
    let ip = std::env::args()
        .nth(1)
        .ok_or("pass a local private IPv4 address for the mTLS Runner listener")?
        .parse()?;
    let dir = tempfile::tempdir()?;
    let (engine, sweep) = RuntimeBuilder::new(BoxliteOptions {
        home_dir: dir.path().into(),
        ..Default::default()
    })
    .build_with_deferred_sweep()?;
    let vm = Arc::new(Local {
        engine: engine.clone(),
        inventory: sweep.inventory(),
    });
    let mut rig = Rig::with_runtime_on(
        Resources {
            cpu_milli: 8000,
            mem_mib: 16384,
            disk_bytes: 64 << 30,
        },
        Timeouts {
            operation: Duration::from_secs(60),
            request: Duration::from_secs(12),
            registration: Duration::from_secs(8),
            drain: Duration::from_secs(2),
        },
        Uuid::new_v4().simple().to_string(),
        Uuid::new_v4().to_string(),
        |sink| Arc::new(sink),
        Some(ip),
        |_| async move { Ok(vm) },
    )
    .await?;
    let result = std::panic::AssertUnwindSafe(exercise(&mut rig))
        .catch_unwind()
        .await;
    for info in engine.list_info().await? {
        engine.remove(info.id.as_str(), true).await?;
    }
    engine.shutdown(Some(5)).await?;
    rig.shutdown().await?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

async fn exercise(rig: &mut Rig<Local>) -> Test {
    let root = format!("http://{}", rig.http.addr());
    let sdk = BoxliteRuntime::rest(BoxliteRestOptions::new(root).with_api_key("owner"))?;
    let response = rig
        .post("")
        .timeout(Duration::from_secs(65))
        .json(
            &json!({"image":"alpine:latest","name":"vm.test","working_dir":"/tmp",
            "network":{"mode":"disabled"},
            "cmd":["sh","-c","echo ready; while read -r x; do echo \"main:$x\"; done; sleep 600"]}),
        )
        .send()
        .await?;
    assert_eq!(response.status(), 201, "{}", response.text().await?);
    let bx = sdk.get("vm.test").await?.ok_or("Box missing")?;
    tokio::time::timeout(Duration::from_secs(20), main_session(rig, &bx)).await??;
    tokio::time::timeout(Duration::from_secs(30), async_session(rig, &bx)).await??;
    tokio::time::timeout(Duration::from_secs(30), recover_session(rig, &bx)).await??;
    let (listeners, https, url) = https(rig).await?;
    tokio::time::timeout(Duration::from_secs(20), secure_reconnect(&https, &url)).await??;
    let key = Uuid::new_v4().to_string();
    let run = || {
        https.post(&url).bearer_auth("owner").header("idempotency-key", &key)
        .json(&json!({"command":"sh","args":["-c","echo once >> /runs; printf %s \"$BOXLITE_EXECUTOR\"; echo err >&2; exit 7"],
            "env":{"BOXLITE_EXECUTOR":"guest"},"sync":true}))
    };
    let response = run().send().await?;
    assert!(!response.headers().contains_key("upgrade"));
    assert_eq!(response.status(), 200, "{}", response.text().await?);
    let first = response.bytes().await?;
    let body: Value = serde_json::from_slice(&first)?;
    assert_eq!(body["exit_code"], 7);
    assert_eq!(body["stderr"], "err\n");
    assert!(body["stdout"].as_str().unwrap().starts_with("container="));
    assert_eq!(
        run().send().await?.error_for_status()?.bytes().await?,
        first
    );
    // A non-root default makes an accidental fallback to "/" visible.
    for input in [
        json!({"sync":true,"command":"pwd","working_dir":"","user":""}),
        json!({"sync":true,"command":"pwd","working_dir":null,"args":null,
            "env":null,"tty":null,"stdin":null,"timeout_seconds":null,"max_output_bytes":null}),
    ] {
        let pwd = https
            .post(&url)
            .bearer_auth("owner")
            .json(&input)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(pwd["exit_code"], 0);
        assert_eq!(pwd["stdout"], "/tmp\n");
    }
    drop(listeners);
    // /tmp is tmpfs; check the same marker on the writable disk after restart.
    let marker = bx
        .exec_sync(BoxCommand::new("cat").arg("/runs").user("root"))
        .await?;
    assert_eq!(marker.exit_code, 0, "{marker:?}");
    assert_eq!(marker.stdout, "once\n");
    for (extra, status, code) in [
        (
            json!({"sync":false,"user":"no-such-user"}),
            400,
            "invalid_argument",
        ),
        (
            json!({"sync":true,"user":"no-such-user"}),
            400,
            "invalid_argument",
        ),
    ] {
        let mut input = json!({"command":"touch","args":["/should-not-run"]});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let rejected = rig.post("/vm.test/exec").json(&input).send().await?;
        assert_eq!(rejected.status(), status);
        assert_eq!(rejected.json::<Value>().await?["code"], code);
    }
    let absent = bx
        .exec_sync(BoxCommand::new("test").args(["!", "-e", "/should-not-run"]))
        .await?;
    assert_eq!(absent.exit_code, 0);
    for selector in [
        None,
        Some(""),
        Some("guest"),
        body["stdout"].as_str(),
        Some("container=other"),
        Some("invalid"),
    ] {
        let mut cmd = BoxCommand::new("sh")
            .args([
                "-c",
                "test -f /runs && printf '%s:%s' \"$BOXLITE_EXECUTOR\" \"$MSG\"",
            ])
            .env("MSG", "ok");
        if let Some(value) = selector {
            cmd = cmd.env("BOXLITE_EXECUTOR", value);
        }
        let out = bx.exec_sync(cmd).await?;
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(
            out.stdout,
            format!("{}:ok", body["stdout"].as_str().unwrap())
        );
    }
    let slow = rig
        .post("/vm.test/exec")
        .json(&json!({"command":"sleep","args":["5"],"timeout_seconds":0.3,"sync":true}))
        .send()
        .await?;
    assert_eq!(slow.status(), 408);
    assert_eq!(slow.json::<Value>().await?["code"], "timeout");
    let previous = support::response(
        rig.post("/vm.test/exec").json(&json!({"command":"cat"})),
        201,
    )
    .await?;
    let old_id = previous["execution_id"].as_str().unwrap();
    let mut previous = bx
        .attach(boxlite_rest::AttachOptions::execution(old_id))
        .await?;
    let mut stdout = previous.stdout().unwrap();
    previous.stdin().unwrap().write_all(b"old run\n").await?;
    assert_eq!(stdout.next().await.as_deref(), Some("old run\n"));
    bx.stop().await?;
    assert!(bx.executions().list().await?.is_empty());
    assert_eq!(
        rig.post("/vm.test/exec")
            .json(&json!({"command":"pwd","sync":true}))
            .send()
            .await?
            .status(),
        409
    );
    bx.start().await?;
    let old = rig
        .client
        .get(format!("{}/vm.test/executions/{old_id}", rig.url()))
        .bearer_auth("owner");
    support::response(old, 404).await?;
    tokio::time::timeout(Duration::from_secs(20), main_session(rig, &bx)).await??;
    let out = bx.exec_sync(BoxCommand::new("cat").arg("/runs")).await?;
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert_eq!(out.stdout, "once\n");
    assert_eq!(
        bx.exec_sync(BoxCommand::new("cat").arg("/async-runs"))
            .await?
            .stdout,
        "once\n"
    );
    sdk.remove(bx.id().as_str(), true).await?;
    println!(
        "Real VM: HTTPS, private mTLS, single execution, SDK read, timeout, Stop and Start verified"
    );
    Ok(())
}

async fn secure_reconnect(https: &reqwest::Client, url: &str) -> Test {
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{
            handshake::{client::generate_key, derive_accept_key},
            protocol::Role,
        },
    };
    let started = support::response(
        https
            .post(url)
            .bearer_auth("owner")
            .json(&json!({"command":"cat"})),
        201,
    )
    .await?;
    let id = started["execution_id"].as_str().unwrap();
    let endpoint = format!(
        "{}/executions/{id}/attach",
        url.strip_suffix("/exec").unwrap()
    );
    let mut expected = vec![];
    for i in 1..=2 {
        let key = generate_key();
        let response = https
            .get(&endpoint)
            .bearer_auth("owner")
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", &key)
            .send()
            .await?;
        assert_eq!(response.status(), 101);
        assert_eq!(
            response.headers()["sec-websocket-accept"],
            derive_accept_key(key.as_bytes())
        );
        let mut socket =
            WebSocketStream::from_raw_socket(response.upgrade().await?, Role::Client, None).await;
        let bytes = vec![i, 0, 0xff, b'\n'];
        expected.extend_from_slice(&bytes);
        socket.send(Message::Binary(bytes)).await?;
        let mut received = vec![];
        while received.len() < expected.len() {
            let Message::Binary(frame) = socket.next().await.ok_or("missing cat output")?? else {
                return Err("expected binary stdout".into());
            };
            assert_eq!(frame[0], 1);
            received.extend_from_slice(&frame[1..]);
        }
        assert_eq!(received, expected);
        if i == 1 {
            socket.close(None).await?;
        } else {
            socket
                .send(Message::Text(r#"{"type":"stdin_eof"}"#.into()))
                .await?;
            let exit = socket.next().await.ok_or("missing exit")??.into_text()?;
            assert_eq!(
                serde_json::from_str::<Value>(&exit)?,
                json!({"type":"exit","exit_code":0})
            );
        }
        assert!(socket.next().await.ok_or("missing close")??.is_close());
    }
    println!(
        "Real VM: WSS reconnect preserved binary history and the same open stdin over private mTLS"
    );
    Ok(())
}

async fn recover_session(rig: &mut Rig<Local>, bx: &boxlite_rest::LiteBox) -> Test {
    let sleeper = support::response(
        rig.post("/vm.test/exec")
            .json(&json!({"command":"sleep","args":["60"]})),
        201,
    )
    .await?;
    let launched = support::response(
        rig.post("/vm.test/exec").json(&json!({"command":"cat"})),
        201,
    )
    .await?;
    let id = launched["execution_id"].as_str().unwrap();
    let old = rig.runner.process_id().to_owned();
    let server = rig.server.take().unwrap();
    let addr = server.addr();
    server.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    assert_ne!(old, rig.runner.process_id());
    rig.server = Some(
        rig.runner
            .listen_tls(addr, rig.runner_tls.clone().unwrap())
            .await?,
    );
    loop {
        let fields = rig
            .fields(cp_contracts::redis::Key::Registration(
                &rig.inventory.runner.runner_id,
            ))
            .await?;
        if fields["runner_process_id"] == rig.runner.process_id() && fields["route_until_ms"] != "0"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        bx.executions()
            .list()
            .await?
            .iter()
            .any(|item| item.execution_id == id)
    );
    let status = rig
        .client
        .get(format!("{}/vm.test/executions/{id}", rig.url()))
        .bearer_auth("reader");
    assert_eq!(support::response(status, 200).await?["status"], "running");
    let mut cat = bx
        .attach(boxlite_rest::AttachOptions::execution(id))
        .await?;
    let mut input = cat.stdin().unwrap();
    input.write_all(b"recovered\n").await?;
    assert_eq!(
        cat.stdout().unwrap().next().await.as_deref(),
        Some("recovered\n")
    );
    input.close();
    assert_eq!(cat.wait().await?.exit_code, 0);
    let sleeper = bx
        .executions()
        .get(sleeper["execution_id"].as_str().unwrap())
        .await?;
    sleeper.signal(15).await?;
    assert_eq!(sleeper.wait().await?.exit_code, -15);
    println!(
        "Real VM: after Runner restart, recovered stdin and a control-only wait for SIGTERM over mTLS"
    );
    Ok(())
}

async fn async_session(rig: &Rig<Local>, bx: &boxlite_rest::LiteBox) -> Test {
    let key = Uuid::new_v4().to_string();
    let launch = || {
        rig.post("/vm.test/exec").header("Idempotency-Key",&key)
        .json(&json!({"command":"sh","args":["-c","echo once >> /async-runs; echo first; cat; echo done >&2; exit 7"],"sync":false}))
    };
    let first = launch().send().await?;
    assert_eq!(first.status(), 201, "{}", first.text().await?);
    let body = first.bytes().await?;
    let replay = launch().send().await?;
    assert_eq!(replay.status(), 201);
    assert_eq!(body, replay.bytes().await?);
    let parsed: Value = serde_json::from_slice(&body)?;
    let id = parsed["execution_id"].as_str().ok_or("missing ID")?;
    let url = format!("{}/vm.test/executions/{id}", rig.url());
    let status = || rig.client.get(&url).bearer_auth("reader");
    assert_eq!(
        status()
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?["status"],
        "running"
    );
    let list = bx.executions().list().await?;
    assert!(list.iter().any(|item| item.is_main_session));
    assert!(
        list.iter()
            .any(|item| item.execution_id == id && item.argv[0] == "sh")
    );
    let mut cat = bx
        .attach(boxlite_rest::AttachOptions::execution(id))
        .await?;
    let mut out = cat.stdout().unwrap();
    let mut err = cat.stderr().unwrap();
    let mut stdin = cat.stdin().unwrap();
    assert_eq!(out.next().await.as_deref(), Some("first\n"));
    stdin.write_all(b"live\n").await?;
    assert_eq!(out.next().await.as_deref(), Some("live\n"));
    stdin.close();
    assert_eq!(cat.wait().await?.exit_code, 7);
    assert_eq!(err.next().await.as_deref(), Some("done\n"));
    let result = status()
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["exit_code"], 7);
    let immediate = rig
        .post("/vm.test/exec")
        .json(&json!({"command":"sh","args":["-c","printf fast; exit 12"], "sync":null}))
        .send()
        .await?;
    assert_eq!(immediate.status(), 201);
    let handle = immediate.json::<Value>().await?;
    let mut fast = bx
        .attach(boxlite_rest::AttachOptions::execution(
            handle["execution_id"].as_str().unwrap(),
        ))
        .await?;
    assert_eq!(fast.wait().await?.exit_code, 12);
    assert_eq!(fast.stdout().unwrap().next().await.as_deref(), Some("fast"));
    let mut tty = bx
        .exec(
            BoxCommand::new("sh")
                .args(["-c", "read x; stty size; exit 3"])
                .tty(true),
        )
        .await?;
    let resize = || {
        rig.post(&format!("/vm.test/executions/{}/resize", tty.id()))
            .header("Idempotency-Key", &key)
            .json(&json!({"rows":25,"cols":92}))
    };
    support::response(resize(), 204).await?;
    tty.resize_tty(38, 127).await?;
    // Replaying an earlier resize must not undo the newer terminal size.
    support::response(resize(), 204).await?;
    let mut input = tty.stdin().unwrap();
    input.write_all(b"go\n").await?;
    let mut output = tty.stdout().unwrap();
    let mut text = String::new();
    while let Some(chunk) = output.next().await {
        text.push_str(&chunk);
    }
    assert!(text.contains("38 127"), "{text:?}");
    assert_eq!(tty.wait().await?.exit_code, 3);
    let timed = bx
        .exec(
            BoxCommand::new("sleep")
                .arg("5")
                .timeout(Duration::from_millis(300)),
        )
        .await?;
    assert_ne!(timed.wait().await?.exit_code, 0);
    let sleeper = bx.exec(BoxCommand::new("sleep").arg("60")).await?;
    sleeper.signal(15).await?;
    assert_eq!(sleeper.wait().await?.exit_code, -15);
    let signalled = bx.exec(BoxCommand::new("sleep").arg("60")).await?;
    let signal = rig
        .post(&format!("/vm.test/executions/{}/signal", signalled.id()))
        .header("Idempotency-Key", &key)
        .json(&json!({"signal":15}));
    support::response(signal.try_clone().unwrap(), 204).await?;
    assert_eq!(signalled.wait().await?.exit_code, -15);
    support::response(signal, 204).await?;
    // The SDK connects in the background. Confirm that the reader is attached
    // before DELETE evicts the handle, so this exercises exit frame delivery.
    let mut sleeper = bx
        .exec(BoxCommand::new("sh").args(["-c", "echo ready; exec sleep 60"]))
        .await?;
    assert_eq!(
        sleeper.stdout().unwrap().next().await.as_deref(),
        Some("ready\n")
    );
    sleeper.kill().await?;
    assert_eq!(sleeper.wait().await?.exit_code, -9);
    let launched = support::response(
        rig.post("/vm.test/exec")
            .json(&json!({"command":"sleep","args":["60"]})),
        201,
    )
    .await?;
    let id = launched["execution_id"].as_str().unwrap();
    let kill = || {
        rig.client
            .delete(format!("{}/vm.test/executions/{id}", rig.url()))
            .bearer_auth("owner")
            .header("Idempotency-Key", &key)
    };
    support::response(kill(), 204).await?;
    let deleted = rig
        .client
        .get(format!("{}/vm.test/executions/{id}", rig.url()))
        .bearer_auth("owner");
    support::response(deleted, 404).await?;
    let mut request = format!(
        "ws://{}/api/v1/default/boxes/{}/executions/{id}/attach",
        rig.http.addr(),
        bx.id()
    )
    .into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", "Bearer owner".parse()?);
    assert!(
        matches!(connect_async(request).await, Err(Error::Http(response)) if response.status() == 404)
    );
    support::response(kill(), 204).await?;
    support::response(
        rig.client
            .delete(&url)
            .bearer_auth("owner")
            .header("Idempotency-Key", &key),
        409,
    )
    .await?;
    println!(
        "Real VM: async 201 replay, live stdin, EOF, stderr, status, list, fast exit, SDK default, TTY resize, timeout, signal and kill verified"
    );
    Ok(())
}

async fn main_session(rig: &Rig<Local>, bx: &boxlite_rest::LiteBox) -> Test {
    let root = format!("ws://{}/api/v1/default/boxes/{}", rig.http.addr(), bx.id());
    let attach = |suffix: &str, token: &str| {
        let mut request = format!("{root}/{suffix}").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        connect_async(request)
    };
    for (url, key, status) in [
        ("attach", "reader", 403),
        ("attach", "expired", 401),
        ("attach?stdin=0&stdin=1", "owner", 400),
        ("executions/missing/attach", "owner", 404),
    ] {
        let Err(Error::Http(response)) = attach(url, key).await else {
            panic!("unexpected handshake: {url}");
        };
        assert_eq!(response.status(), status, "{response:?}");
        let body: Value = serde_json::from_slice(response.body().as_deref().unwrap())?;
        assert_eq!(
            response.headers()["x-boxlite-error-code"],
            body["code"].as_str().unwrap()
        );
    }
    let list = bx.executions().list().await?;
    let id = &list
        .iter()
        .find(|e| e.is_main_session)
        .ok_or("no main command")?
        .execution_id;
    let path = format!("executions/{id}/attach");
    let by_id = format!("{path}?stdin=false");
    let (alias, direct) = tokio::join!(attach("attach?stdin=0", "owner"), attach(&by_id, "owner"));
    let (mut ws, conflict) = match (alias, direct) {
        (Ok((ws, response)), Err(Error::Http(conflict))) => {
            assert_eq!(response.headers()["x-boxlite-execution-id"], id.as_str());
            (ws, conflict)
        }
        (Err(Error::Http(conflict)), Ok((ws, _))) => (ws, conflict),
        _ => panic!("expected one reader and one conflict"),
    };
    assert_eq!(conflict.status(), 409);
    assert_eq!(conflict.headers()["x-boxlite-error-code"], "invalid_state");
    let mut seen = vec![];
    while !seen.ends_with(b"ready\n") {
        if let Message::Binary(frame) = ws.next().await.ok_or("missing main output")?? {
            assert_eq!(frame[0], 1);
            seen.extend_from_slice(&frame[1..]);
        }
    }
    assert_eq!(bx.exec_sync(BoxCommand::new("pwd")).await?.stdout, "/tmp\n");
    for message in [
        json!({"type":"stdin_eof"}),
        json!({"type":"signal","sig":15}),
        json!({"type":"resize","rows":1,"cols":1}),
    ] {
        for _ in 0..2 {
            ws.send(Message::Text(message.to_string())).await?;
        }
        let error = ws.next().await.ok_or("missing refusal")??.into_text()?;
        assert_eq!(
            serde_json::from_str::<Value>(&error)?["code"],
            "read_only_attach"
        );
    }
    ws.send(Message::Binary(b"forbidden\n".to_vec())).await?;
    let error = ws
        .next()
        .await
        .ok_or("missing read-only reply")??
        .into_text()?;
    assert_eq!(
        serde_json::from_str::<Value>(&error)?["code"],
        "read_only_attach"
    );
    let Message::Close(Some(frame)) = ws.next().await.ok_or("missing policy close")?? else {
        panic!("missing policy close");
    };
    assert_eq!(u16::from(frame.code), 1008);
    drop(ws);
    for word in ["first", "second"] {
        let mut ws = loop {
            match attach(if word == "first" { "attach" } else { &path }, "owner").await {
                Ok((ws, response)) => {
                    if word == "first" {
                        assert_eq!(response.headers()["x-boxlite-execution-id"], id.as_str());
                    }
                    break ws;
                }
                Err(Error::Http(response)) if response.status() == 409 => {
                    tokio::task::yield_now().await
                }
                Err(e) => return Err(e.into()),
            }
        };
        ws.send(Message::Binary(format!("{word}\n").into_bytes()))
            .await?;
        let mut output = Vec::new();
        while !output.ends_with(format!("main:{word}\n").as_bytes()) {
            if let Message::Binary(frame) = ws.next().await.ok_or("main disconnected")?? {
                assert_eq!(frame[0], 1);
                output.extend_from_slice(&frame[1..]);
            }
        }
        assert!(!String::from_utf8(output)?.contains("forbidden"));
    }
    println!(
        "Real VM: main and ID attach, competing reader, read-only, sync exec during attach, two reconnects verified"
    );
    Ok(())
}

async fn https(rig: &Rig<Local>) -> Test<(cp_api::service::Listeners, reqwest::Client, String)> {
    use cp_api::service::{Ingress, Listeners};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use support::LOCAL;
    let dir = tempfile::tempdir()?;
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let signer = KeyPair::generate()?;
    let ca = ca.self_signed(&signer)?;
    let name = "api.local.internal";
    let key = KeyPair::generate()?;
    let cert = CertificateParams::new(vec![name.to_string()])?.signed_by(&key, &ca, &signer)?;
    std::fs::write(dir.path().join("tls.crt"), cert.pem())?;
    std::fs::write(dir.path().join("tls.key"), key.serialize_pem())?;
    let (acceptor, expires) = cp_rpc::tls::https(dir.path(), name)?;
    let listeners = Listeners::bind(
        &rig.api,
        Ingress {
            https: LOCAL,
            reports: LOCAL,
            probes: LOCAL,
            otlp: rig.plans.url.clone(),
            acceptor,
            expires,
            limits: Default::default(),
        },
    )
    .await?;
    let addr = listeners.https_addr();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .add_root_certificate(reqwest::Certificate::from_der(ca.der())?)
        .resolve(name, addr)
        .timeout(Duration::from_secs(15))
        .build()?;
    Ok((
        listeners,
        client,
        format!("https://{name}:{}/v1/boxes/vm.test/exec", addr.port()),
    ))
}
