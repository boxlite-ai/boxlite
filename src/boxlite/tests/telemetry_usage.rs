//! Exercise the packaged sibling helper with short-lived, isolated clients.
//! All HTTP stays on loopback. No runtime or guest is required.
use boxlite::telemetry::{Sdk, usage::Usage};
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

fn until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(result) = probe() {
            return result;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for uploader"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn receive(listener: &TcpListener, status: &str) -> Value {
    let (mut conn, _) = until(|| listener.accept().ok());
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
    serde_json::from_slice(&bytes).unwrap()
}

fn package(source: &Path, destination: &Path) {
    fs::copy(source, destination).unwrap();
    fs::set_permissions(destination, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn detached_upload() {
    if let Some(kind) = env::var_os("BOXLITE_TEST_USAGE_CHILD") {
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        let (sdk, backend) = match kind.to_str().unwrap() {
            "python" => (Sdk::Python, None),
            "cloud" => (Sdk::Python, Some("https://api.boxlite.ai")),
            "cli" => (Sdk::Cli, None),
            "go" => (Sdk::Go, Some("http://localhost:8080")),
            _ => unreachable!(),
        };
        let client = Usage::new(&home.join(kind), sdk, backend);
        client.count(&["execution.start"]);
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let client = root.join("client");
    package(&env::current_exe().unwrap(), &client);
    package(
        Path::new(env!("CARGO_BIN_EXE_boxlite-telemetry-upload")),
        &root.join("boxlite-telemetry-upload"),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let launch = |kind: &str| {
        let mut cmd = Command::new(&client);
        cmd.stdout(std::process::Stdio::null());
        cmd.args(["--exact", "detached_upload"])
            .env_clear()
            .env("HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env("BOXLITE_TEST_USAGE_CHILD", kind)
            .env("BOXLITE_TELEMETRY_INTERVAL", "1h")
            .env(
                "BOXLITE_TELEMETRY_URL",
                format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
            );
        cmd
    };
    let state = if cfg!(target_os = "macos") {
        root.join("Library/Application Support/BoxLite/telemetry")
    } else {
        root.join("boxlite/telemetry")
    };
    assert!(
        launch("python")
            .env("DO_NOT_TRACK", "1")
            .status()
            .unwrap()
            .success()
    );
    assert!(!state.exists());
    assert!(launch("cloud").status().unwrap().success());
    assert!(state.join("schedule.json").is_file());
    assert!(state.join("first-Some(Python)").is_file());
    let first = receive(&listener, "503 Unavailable");
    assert_eq!(first["active_today"]["backend"], "cloud");
    assert_eq!(first["pending_days"], serde_json::json!([]));
    // Simulate a concurrent fsync under the user lock and a burst of writers.
    let lock = fs::File::open(state.join("state.lock")).unwrap();
    lock.lock().unwrap();
    let mut workers: Vec<_> = (0..32).map(|_| launch("python").spawn().unwrap()).collect();
    std::thread::sleep(Duration::from_millis(80));
    lock.unlock().unwrap();
    for worker in &mut workers {
        assert!(worker.wait().unwrap().success());
    }
    for _ in 32..100 {
        assert!(launch("python").status().unwrap().success());
    }
    assert!(launch("cli").status().unwrap().success());
    let cli = receive(&listener, "204 No Content");
    assert_eq!(cli["active_today"]["source"], "cli");
    assert_eq!(first["installation_id"], cli["installation_id"]);

    // Advance the persisted deadline without waiting an hour. The next client
    // observes all increments, including the user whose marker failed.
    let path = state.join("schedule.json");
    let mut schedule: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    schedule["next"] = serde_json::json!(Utc::now() - chrono::Duration::seconds(1));
    fs::write(path, serde_json::to_vec(&schedule).unwrap()).unwrap();
    assert!(launch("python").status().unwrap().success());
    let counts = receive(&listener, "204 No Content");
    assert!(counts.get("active_today").is_none());
    assert_eq!(first["installation_id"], counts["installation_id"]);
    let rows = counts["pending_days"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let row = rows
        .iter()
        .find(|r| r["sdk"] == "python" && r["backend"] == "local")
        .unwrap();
    assert_eq!(row["counts"]["execution.start"], 101);
    let dest = fs::read_dir(state.join("pending"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let today = dest.join(Utc::now().date_naive().to_string());
    until(|| {
        (fs::read_dir(&today)
            .ok()?
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|v| v == "ack"))
            .count()
            == 3)
            .then_some(())
    });
    assert!(listener.accept().is_err());

    // Stage a real unconfirmed increment as a four-day-old journal.
    assert!(launch("python").status().unwrap().success());
    let old = Utc::now().date_naive() - chrono::Duration::days(4);
    let old_dir = dest.join(old.to_string());
    fs::rename(&today, &old_dir).unwrap();
    assert!(launch("go").status().unwrap().success());
    let backfill = receive(&listener, "204 No Content");
    assert_eq!(backfill["active_today"]["sdk"], "go");
    assert_eq!(backfill["active_today"]["backend"], "self_hosted");
    assert_eq!(backfill["installation_id"], first["installation_id"]);
    let rows = backfill["pending_days"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["day"], old.to_string());
    assert_eq!(rows[0]["counts"]["execution.start"], 102);
    until(|| (!old_dir.exists()).then_some(()));
}
