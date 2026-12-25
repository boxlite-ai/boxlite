//! Isolated client processes, private state and a loopback receiver.
use chrono::Utc;
use serde_json::Value;
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

pub fn until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(result) = probe() {
            return result;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for the client"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn receive(listener: &TcpListener, status: &str) -> Value {
    let (mut conn, _) = until(|| listener.accept().ok());
    // macOS hands an accepted socket the listener's nonblocking mode.
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(&conn);
    let mut length = None;
    for line in reader.by_ref().lines() {
        let line = line.unwrap().to_lowercase();
        if line.is_empty() {
            break;
        }
        assert!(!line.starts_with("authorization:"));
        if let Some(n) = line.strip_prefix("content-length: ") {
            length = Some(n.parse::<usize>().unwrap());
        }
    }
    let mut bytes = vec![0; length.unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    write!(
        conn,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["v"], 1);
    assert_eq!(
        body.as_object().unwrap().len(),
        3,
        "expected one payload per POST"
    );
    assert!(
        body.get("active_today").is_some()
            || ["usage_counts", "events"]
                .iter()
                .any(|key| body[*key].as_array().is_some_and(|rows| !rows.is_empty()))
    );
    body
}

fn package(source: &Path, destination: &Path) {
    fs::copy(source, destination).unwrap();
    fs::set_permissions(destination, fs::Permissions::from_mode(0o755)).unwrap();
}

pub fn package_client() -> (tempfile::TempDir, PathBuf, TcpListener, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let client = root.join("client");
    package(&env::current_exe().unwrap(), &client);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let state = if cfg!(target_os = "macos") {
        root.join("Library/Application Support/BoxLite/telemetry")
    } else {
        root.join("boxlite/telemetry")
    };
    (tmp, root, listener, state)
}

pub fn child(root: &Path, listener: &TcpListener, test: &str) -> Command {
    let mut cmd = Command::new(root.join("client"));
    cmd.stdout(std::process::Stdio::null());
    cmd.args(["--exact", test])
        .env_clear()
        .env("HOME", root)
        .env("XDG_STATE_HOME", root)
        .env("BOXLITE_TELEMETRY_INTERVAL", "1h")
        .env(
            "BOXLITE_TELEMETRY_URL",
            format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
        );
    cmd
}

/// Make the next upload due without touching the markers already sent.
pub fn advance_deadline(state: &Path) {
    let path = state.join("upload.json");
    let mut marks: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for mark in marks.as_object_mut().unwrap().values_mut() {
        mark["next"] = serde_json::json!(Utc::now() - chrono::Duration::days(1));
    }
    fs::write(path, serde_json::to_vec(&marks).unwrap()).unwrap();
}

/// One upload sends its requests together, in no fixed order.
pub fn receive_all(listener: &TcpListener, count: usize, status: &str) -> Vec<Value> {
    (0..count).map(|_| receive(listener, status)).collect()
}

/// Run a client to its exit while answering the upload it waits for.
pub fn upload(
    mut client: Command,
    listener: &TcpListener,
    count: usize,
    status: &str,
) -> Vec<Value> {
    let mut client = client.spawn().unwrap();
    let bodies = receive_all(listener, count, status);
    assert!(client.wait().unwrap().success());
    bodies
}

/// The single request of one upload that carries `key`.
pub fn only<'a>(bodies: &'a [Value], key: &str) -> &'a Value {
    let mut found = bodies.iter().filter(|body| body.get(key).is_some());
    let body = found.next().unwrap_or_else(|| panic!("no {key} request"));
    assert!(found.next().is_none(), "more than one {key} request");
    &body[key]
}
