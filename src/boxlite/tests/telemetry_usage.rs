//! Exercise packaged and embedded helpers with short-lived, isolated clients.
//! All HTTP stays on loopback. No guest is booted.
#[path = "common/telemetry.rs"]
mod support;

use boxlite::telemetry::{Sdk, usage::Usage};
use chrono::Utc;
use serde_json::Value;
use std::{
    env, fs,
    io::{BufRead, BufReader},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use support::{advance_deadline, child, package_client, receive, until};

fn data_dir(root: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        root.join("Library/Application Support")
    } else {
        root.join(".local/share")
    }
}

#[cfg(feature = "embedded-runtime")]
#[test]
#[ignore = "requires a release runtime with the uploader embedded"]
fn embedded_uploader_leaves_vm_assets_packed() {
    if env::var_os("BOXLITE_TEST_DISCOVER_VM").is_some() {
        let _finder = boxlite::util::RuntimeBinaryFinder::from_env();
        return;
    }
    let (_tmp, root, listener, _) = package_client();
    let name = "boxlite-telemetry-upload";
    fs::remove_file(root.join(name)).unwrap();
    let data = data_dir(&root);
    let status = child(&root, &listener, "detached_upload")
        .env("BOXLITE_TEST_USAGE_CHILD", "cloud")
        .env("XDG_DATA_HOME", &data)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        receive(&listener, "204 No Content")["active_today"]["backend"],
        "cloud"
    );

    let storage = data.join("boxlite");
    if let Ok(dirs) = fs::read_dir(storage.join("runtimes")) {
        for dir in dirs.flatten() {
            assert!(
                !dir.path().join("boxlite-guest").exists(),
                "telemetry extracted a guest"
            );
        }
    }
    let mut dirs = fs::read_dir(storage.join("uploaders")).unwrap();
    let cache = dirs.next().unwrap().unwrap().path();
    assert!(dirs.next().is_none());
    let mut files: Vec<_> = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    files.sort();
    assert_eq!(files, [".complete", name]);
    let mode = fs::metadata(cache.join(name)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    if let Some(expected) = env::var_os("BOXLITE_TEST_UPLOADER") {
        assert!(
            fs::read(cache.join(name)).unwrap() == fs::read(expected).unwrap(),
            "embedded uploader differs from the telemetry profile build"
        );
    }

    // Disjoint caches let subsequent VM discovery publish its full manifest.
    let status = child(
        &root,
        &listener,
        "embedded_uploader_leaves_vm_assets_packed",
    )
    .arg("--ignored")
    .env("BOXLITE_TEST_DISCOVER_VM", "1")
    .env("XDG_DATA_HOME", &data)
    .status()
    .unwrap();
    assert!(status.success());
    let full = storage.join("runtimes").join(cache.file_name().unwrap());
    for file in [".complete", "boxlite-guest", "boxlite-shim", name] {
        assert!(full.join(file).is_file(), "missing {file}");
    }
    fs::remove_dir_all(&cache).unwrap();
    let upload = |sdk| {
        assert!(
            child(&root, &listener, "detached_upload")
                .env("BOXLITE_TEST_USAGE_CHILD", sdk)
                .env("XDG_DATA_HOME", &data)
                .status()
                .unwrap()
                .success()
        );
        receive(&listener, "204 No Content")
    };
    assert_eq!(upload("go")["active_today"]["sdk"], "go");
    assert!(!cache.exists(), "full cache should supply the helper");
    fs::remove_file(full.join(name)).unwrap();
    assert_eq!(upload("cli")["active_today"]["source"], "cli");
    assert!(cache.join(name).is_file());
    assert!(!full.join(name).exists());
}

#[cfg(all(feature = "embedded-runtime", target_os = "linux"))]
#[test]
#[ignore = "requires a release runtime with the uploader embedded"]
fn embedded_uploader_rechecks_the_cache_between_processes() {
    use std::os::unix::fs::symlink;

    let (_tmp, root, listener, _) = package_client();
    let name = "boxlite-telemetry-upload";
    fs::remove_file(root.join(name)).unwrap();
    let parent = data_dir(&root).join("boxlite/uploaders");
    let launch = |id: &str| {
        let state = root.join(id);
        let mut process = child(&root, &listener, "detached_upload")
            .env("BOXLITE_TEST_USAGE_CHILD", "cloud")
            .env("XDG_STATE_HOME", &state)
            .spawn()
            .unwrap();
        assert!(until(|| process.try_wait().unwrap()).success());
        assert!(state.join("boxlite/telemetry/pending").is_dir());
    };
    let upload = |id| {
        launch(id);
        assert_eq!(
            receive(&listener, "204 No Content")["active_today"]["sdk"],
            "python"
        );
    };
    upload("cold");
    let cache = fs::read_dir(&parent)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let helper = cache.join(name);
    let original = fs::read(&helper).unwrap();

    // The client must return even when a cleaner is paused.
    let guard = fs::File::open(&parent).unwrap();
    guard.lock().unwrap();
    launch("busy");
    guard.unlock().unwrap();
    assert!(listener.accept().is_err());

    fs::set_permissions(&helper, fs::Permissions::from_mode(0o722)).unwrap();
    launch("unsafe");
    assert_eq!(
        fs::metadata(&helper).unwrap().permissions().mode() & 0o777,
        0o722
    );
    fs::rename(&helper, root.join("target")).unwrap();
    symlink(root.join("target"), &helper).unwrap();
    launch("link");
    assert!(helper.is_symlink());
    assert!(listener.accept().is_err());

    fs::remove_file(&helper).unwrap();
    let orphan = cache.join(".partial-abandoned");
    fs::write(&orphan, b"partial").unwrap();
    upload("missing");
    assert!(!orphan.exists());
    assert!(fs::read(&helper).unwrap() == original);
    fs::remove_file(&helper).unwrap();
    fs::write(&helper, b"partial").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    upload("truncated");
    assert!(fs::read(&helper).unwrap() == original);
}

#[test]
fn relative_client_finds_its_packaged_uploader() {
    let (_tmp, root, listener, _state) = package_client();
    let status = child(&root, &listener, "detached_upload")
        .current_dir(&root)
        .arg0("./client")
        .env("BOXLITE_TEST_USAGE_CHILD", "python")
        .status()
        .unwrap();
    assert!(status.success());
    let body = receive(&listener, "204 No Content");
    assert_eq!(body["active_today"]["sdk"], "python");
}

#[test]
fn query_only_clients_report_activity_once_and_in_the_delta() {
    const NAME: &str = "query_only_clients_report_activity_once_and_in_the_delta";
    if env::var_os("BOXLITE_QUERY_CHILD").is_some() {
        Usage::new(Sdk::Python, None).count(&["box.list"]);
        Usage::new(Sdk::Cli, None).count(&["cli.list"]);
        return;
    }
    let (_tmp, root, listener, state) = package_client();
    let launch = || {
        let status = child(&root, &listener, NAME)
            .env("BOXLITE_QUERY_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
    };
    launch();
    let sdk = receive(&listener, "204 No Content");
    let cli = receive(&listener, "204 No Content");
    assert_eq!(sdk["active_today"]["sdk"], "python");
    assert_eq!(cli["active_today"]["source"], "cli");
    assert_eq!(sdk["installation_id"], cli["installation_id"]);
    launch();
    advance_deadline(&state);
    let mut uploader = Command::new(root.join("boxlite-telemetry-upload"))
        .env_clear()
        .env("HOME", &root)
        .env("XDG_STATE_HOME", &root)
        .env(
            "BOXLITE_TELEMETRY_URL",
            format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    let delta = receive(&listener, "204 No Content");
    assert!(uploader.wait().unwrap().success());
    let rows = delta["pending_days"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["backend"], "local");
    for key in ["box.list", "cli.list"] {
        assert!(
            rows.iter()
                .any(|row| row["counts"][key] == 2 && row["has_activity"] == true)
        );
    }
    assert!(listener.accept().is_err());
}

#[test]
fn detached_upload() {
    if let Some(kind) = env::var_os("BOXLITE_TEST_USAGE_CHILD") {
        let (sdk, backend) = match kind.to_str().unwrap() {
            "python" => (Sdk::Python, None),
            "cloud" => (Sdk::Python, Some("https://api.boxlite.ai")),
            "cli" => (Sdk::Cli, None),
            "go" => (Sdk::Go, Some("http://localhost:8080")),
            _ => unreachable!(),
        };
        let client = Usage::new(sdk, backend);
        client.count(&["execution.start"]);
        return;
    }
    let (_tmp, root, listener, state) = package_client();
    let launch = |kind: &str| {
        let mut cmd = child(&root, &listener, "detached_upload");
        cmd.env("BOXLITE_TEST_USAGE_CHILD", kind);
        cmd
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
    until(|| state.join("schedule.json").is_file().then_some(()));
    let first = receive(&listener, "503 Unavailable");
    assert_eq!(first["active_today"]["backend"], "cloud");
    // Simulate a concurrent fsync under the user lock and a burst of writers.
    let lock = fs::File::open(state.join("state.lock")).unwrap();
    lock.lock().unwrap();
    let mut workers: Vec<_> = (0..32).map(|_| launch("python").spawn().unwrap()).collect();
    std::thread::sleep(Duration::from_millis(80));
    lock.unlock().unwrap();
    for worker in &mut workers {
        assert!(worker.wait().unwrap().success());
    }
    let local = receive(&listener, "204 No Content");
    assert_eq!(local["active_today"]["backend"], "local");
    assert_eq!(local["installation_id"], first["installation_id"]);
    for _ in 32..100 {
        assert!(launch("python").status().unwrap().success());
    }
    assert!(launch("cli").status().unwrap().success());
    let cli = receive(&listener, "204 No Content");
    assert_eq!(cli["active_today"]["source"], "cli");
    assert_eq!(first["installation_id"], cli["installation_id"]);

    // Advance the persisted deadline without waiting an hour. The next client
    // observes all increments, including the user whose marker failed.
    advance_deadline(&state);
    assert!(launch("python").status().unwrap().success());
    let counts = receive(&listener, "204 No Content");
    assert!(counts.get("active_today").is_none());
    assert_eq!(first["installation_id"], counts["installation_id"]);
    let rows = counts["pending_days"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows.iter().find(|r| r["backend"] == "local").unwrap();
    assert_eq!(row["counts"]["execution.start"], 102);
    assert_eq!(row["has_activity"], true);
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
            == 2)
            .then_some(())
    });
    assert!(listener.accept().is_err());

    // Stage a real unconfirmed increment as a four-day-old journal.
    assert!(launch("python").status().unwrap().success());
    let old = Utc::now().date_naive() - chrono::Duration::days(4);
    let old_dir = dest.join(old.to_string());
    fs::rename(&today, &old_dir).unwrap();
    // A bulk upload can still own the journal when a different pair activates.
    let busy = fs::File::open(state.join("sender.lock")).unwrap();
    busy.lock().unwrap();
    assert!(launch("go").status().unwrap().success());
    let backfill = receive(&listener, "503 Unavailable");
    busy.unlock().unwrap();
    assert_eq!(backfill["active_today"]["sdk"], "go");
    assert_eq!(backfill["active_today"]["backend"], "self_hosted");
    assert_eq!(backfill["installation_id"], first["installation_id"]);
    let history = receive(&listener, "204 No Content");
    assert_eq!(history["installation_id"], first["installation_id"]);
    let rows = history["pending_days"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["day"], old.to_string());
    assert_eq!(rows[0]["counts"]["execution.start"], 1);
    until(|| (!old_dir.exists()).then_some(()));
}

#[test]
fn failed_component_retries_without_resending_the_acknowledged_component() {
    for fail_counts in [true, false] {
        let (_tmp, root, listener, state) = package_client();
        assert!(
            child(&root, &listener, "detached_upload")
                .env("BOXLITE_TEST_USAGE_CHILD", "python")
                .status()
                .unwrap()
                .success()
        );
        let marker = receive(&listener, "204 No Content");
        let dest = fs::read_dir(state.join("pending"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let dir = dest.join(Utc::now().date_naive().to_string());
        let trace = serde_json::json!({
            "event_id": uuid::Uuid::new_v4(),
            "box_ref": uuid::Uuid::new_v4(),
            "event": "box.start",
            "timestamp": Utc::now(),
            "success": true,
            "source": "sdk",
            "sdk": "python",
            "sdk_version": marker["active_today"]["sdk_version"],
            "runtime_version": marker["active_today"]["runtime_version"],
            "backend": "local",
            "ci": "no"
        });
        fs::write(dir.join("active.jsonl"), format!("{trace}\n")).unwrap();
        let upload = || {
            advance_deadline(&state);
            Command::new(root.join("boxlite-telemetry-upload"))
                .env_clear()
                .env("HOME", &root)
                .env("XDG_STATE_HOME", &root)
                .env(
                    "BOXLITE_TELEMETRY_URL",
                    format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
                )
                .spawn()
                .unwrap()
        };
        let mut sender = upload();
        let status = |failed| {
            if failed {
                "503 Unavailable"
            } else {
                "204 No Content"
            }
        };
        let counts = receive(&listener, status(fail_counts));
        let events = receive(&listener, status(!fail_counts));
        assert!(!sender.wait().unwrap().success());
        assert_eq!(counts["installation_id"], marker["installation_id"]);
        assert_eq!(counts["pending_days"][0]["counts"]["execution.start"], 1);
        assert_eq!(events["events"][0]["event_id"], trace["event_id"]);
        assert_eq!(dir.join("sealed.jsonl").exists(), !fail_counts);
        let mut sender = upload();
        assert_eq!(
            receive(&listener, "204 No Content"),
            if fail_counts { counts } else { events }
        );
        assert!(sender.wait().unwrap().success());
        assert!(!dir.join("sealed.jsonl").exists());
        assert!(upload().wait().unwrap().success());
        assert!(listener.accept().is_err());
    }
}

// The URLs select telemetry dimensions. No box API requests leave this test.
#[test]
fn client_backend_matrix() {
    const CLIENTS: [(Sdk, &str); 6] = [
        (Sdk::Python, "python"),
        (Sdk::Node, "node"),
        (Sdk::Go, "go"),
        (Sdk::Rust, "rust"),
        (Sdk::C, "c"),
        (Sdk::Cli, "cli"),
    ];
    const BACKENDS: [(Option<&str>, &str); 3] = [
        (None, "local"),
        (Some("http://localhost:8100"), "self_hosted"),
        (Some("https://api.boxlite.ai"), "cloud"),
    ];
    if let Ok(index) = env::var("BOXLITE_MATRIX_CLIENT") {
        let (sdk, _) = CLIENTS[index.parse::<usize>().unwrap()];
        let first: usize = env::var("BOXLITE_MATRIX_FIRST").unwrap().parse().unwrap();
        for offset in 0..BACKENDS.len() {
            let (url, _) = BACKENDS[(first + offset) % BACKENDS.len()];
            Usage::new(sdk, url).count(&["box.create"]);
        }
        return;
    }

    for first in 0..BACKENDS.len() {
        let (_tmp, root, listener, state) = package_client();
        let mut user = None;
        for (i, (_, name)) in CLIENTS.iter().enumerate() {
            assert!(
                child(&root, &listener, "client_backend_matrix")
                    .env("BOXLITE_MATRIX_CLIENT", i.to_string())
                    .env("BOXLITE_MATRIX_FIRST", first.to_string())
                    .status()
                    .unwrap()
                    .success()
            );
            for offset in 0..BACKENDS.len() {
                let body = receive(&listener, "204 No Content");
                let marker = &body["active_today"];
                let expected_user = user.get_or_insert_with(|| body["installation_id"].clone());
                assert!(expected_user.is_string());
                assert_eq!(&body["installation_id"], expected_user);
                assert_eq!(
                    marker["backend"],
                    BACKENDS[(first + offset) % BACKENDS.len()].1
                );
                assert_eq!(marker["sdk"].as_str().unwrap_or("cli"), *name);
                assert_eq!(marker["source"], if *name == "cli" { "cli" } else { "sdk" });
                assert_eq!(marker["os"], std::env::consts::OS);
                assert_eq!(marker["arch"], std::env::consts::ARCH);
                if let Ok(zone) = iana_time_zone::get_timezone() {
                    assert_eq!(marker["timezone"], zone);
                }
            }
        }

        let files: Vec<_> = fs::read_dir(&state)
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        assert!(files.iter().all(|file| {
            let name = file.to_string_lossy();
            !["register-", "first-", "periodic-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        }));
        let destination = fs::read_dir(state.join("pending"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let day = destination.join(Utc::now().date_naive().to_string());
        assert_eq!(fs::read_dir(&day).unwrap().count(), 3);
        for (_, backend) in BACKENDS {
            assert_eq!(
                fs::metadata(day.join(format!("{backend}.mmap")))
                    .unwrap()
                    .len(),
                4096
            );
        }
        advance_deadline(&state);
        let mut sender = Command::new(root.join("boxlite-telemetry-upload"));
        let mut upload = sender
            .env_clear()
            .env("HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env(
                "BOXLITE_TELEMETRY_URL",
                format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
            )
            .spawn()
            .unwrap();
        let body = receive(&listener, "204 No Content");
        assert!(upload.wait().unwrap().success());
        assert_eq!(body["installation_id"], user.unwrap());
        assert!(body.get("active_today").is_none());
        let rows = body["pending_days"].as_array().unwrap();
        assert_eq!(rows.len(), BACKENDS.len());
        for (_, backend) in BACKENDS {
            let row = rows.iter().find(|row| row["backend"] == backend).unwrap();
            assert_eq!(row["counts"]["box.create"], CLIENTS.len());
            for key in [
                "source",
                "sdk",
                "sdk_version",
                "cli_version",
                "runtime_version",
                "ci",
                "os",
                "arch",
                "timezone",
                "wsl2",
            ] {
                assert!(row.get(key).is_none());
            }
        }
        assert!(listener.accept().is_err());
    }
}

#[test]
fn recording_does_not_wait_for_the_uploaders_state_lock() {
    let (_tmp, root, listener, state) = package_client();
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let lock = fs::File::create(state.join("state.lock")).unwrap();
    lock.lock().unwrap();
    assert!(
        child(&root, &listener, "detached_upload")
            .env("BOXLITE_TEST_USAGE_CHILD", "python")
            .status()
            .unwrap()
            .success()
    );
    let recorded = state.join("pending").exists();
    lock.unlock().unwrap();
    assert!(
        recorded,
        "the producer dropped its count behind an uploader"
    );
    let body = receive(&listener, "204 No Content");
    assert_eq!(body["active_today"]["sdk"], "python");
    advance_deadline(&state);
    assert!(
        child(&root, &listener, "detached_upload")
            .env("BOXLITE_TEST_USAGE_CHILD", "python")
            .status()
            .unwrap()
            .success()
    );
    let body = receive(&listener, "204 No Content");
    assert_eq!(body["pending_days"][0]["counts"]["execution.start"], 2);
}

// Keep the wall-clock budget separate from shared CI test runners.
#[test]
#[ignore = "run with make test:telemetry:latency on an idle host"]
fn latency_budget() {
    use std::process::Stdio;
    const WORKERS: usize = 100;
    if let Ok(home) = env::var("BOXLITE_BENCH_HOME") {
        let gate = fs::File::open(Path::new(&home).join("start")).unwrap();
        println!("READY");
        gate.lock_shared().unwrap();
        let start = Instant::now();
        Usage::new(Sdk::Rust, None).count(&["execution.start"]);
        let elapsed = start.elapsed().as_nanos();
        println!("elapsed={elapsed}");
        return;
    }
    let (_tmp, root, listener, state) = package_client();
    let sibling = root.join("boxlite-telemetry-upload");
    let embedded = env::var_os("BOXLITE_TEST_EMBEDDED_UPLOAD").is_some();
    if embedded {
        fs::remove_file(&sibling).unwrap();
    }
    let gate = fs::File::create(root.join("start")).unwrap();
    let burst = |name| {
        gate.lock().unwrap();
        let mut workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                child(&root, &listener, "latency_budget")
                    .args(["--ignored", "--nocapture"])
                    .env("BOXLITE_BENCH_HOME", &root)
                    .env_remove("BOXLITE_TELEMETRY_INTERVAL")
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let mut pipes = Vec::new();
        for worker in &mut workers {
            let mut lines = BufReader::new(worker.stdout.take().unwrap()).lines();
            assert!(lines.by_ref().any(|s| s.unwrap().ends_with("READY")));
            pipes.push(lines);
        }
        assert!(workers.iter_mut().all(|p| p.try_wait().unwrap().is_none()));
        gate.unlock().unwrap();
        let mut times = Vec::new();
        for (mut proc, lines) in workers.into_iter().zip(pipes) {
            times.push(
                lines
                    .filter_map(|s| s.unwrap().strip_prefix("elapsed=")?.parse::<u64>().ok())
                    .last()
                    .unwrap(),
            );
            assert!(proc.wait().unwrap().success());
        }
        times.sort_unstable();
        let over = times.iter().filter(|&&n| n >= 5_000_000).count();
        println!(
            "{name} n={WORKERS} p50={} ns p99={} ns max={} ns >=5ms={over}",
            times[49], times[98], times[99]
        );
        over
    };
    let mut over = burst("install");
    let first = receive(&listener, "204 No Content");
    assert_eq!(first["active_today"]["sdk"], "rust");
    let helper = if embedded {
        let cache = data_dir(&root).join("boxlite");
        assert!(
            fs::read_dir(cache.join("runtimes"))
                .unwrap()
                .next()
                .is_none()
        );
        let version = fs::read_dir(cache.join("uploaders"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        version.path().join("boxlite-telemetry-upload")
    } else {
        sibling
    };
    assert!(helper.is_file());
    // Finish the first uploader's history scan before simulating the next day.
    // No measured child is running during this barrier.
    #[cfg(target_os = "linux")]
    until(|| {
        if !state.join("sender.lock").exists() {
            return None;
        }
        let running = fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .any(|e| fs::read_link(e.path().join("exe")).is_ok_and(|exe| exe == helper));
        (!running).then_some(())
    });
    assert!(listener.accept().is_err());

    let old = Utc::now().date_naive() - chrono::Duration::days(1);
    let dest = fs::read_dir(state.join("pending"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let schedule = state.join("schedule.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&schedule).unwrap()).unwrap();
    fs::rename(
        dest.join(data["day"].as_str().unwrap()),
        dest.join(old.to_string()),
    )
    .unwrap();
    data["day"] = old.to_string().into();
    fs::write(schedule, serde_json::to_vec(&data).unwrap()).unwrap();
    over += burst("next day");
    let next = receive(&listener, "204 No Content");
    assert_eq!(next["installation_id"], first["installation_id"]);
    assert_eq!(next["active_today"]["sdk"], "rust");
    let history = receive(&listener, "204 No Content");
    assert_eq!(
        history["pending_days"][0]["counts"]["execution.start"],
        WORKERS
    );
    until(|| (!dest.join(old.to_string()).exists()).then_some(()));
    over += burst("same day");
    advance_deadline(&state);
    assert!(
        child(&root, &listener, "detached_upload")
            .env("BOXLITE_TEST_USAGE_CHILD", "python")
            .status()
            .unwrap()
            .success()
    );
    let marker = receive(&listener, "204 No Content");
    assert_eq!(marker["active_today"]["sdk"], "python");
    let mut upload = Command::new(&helper)
        .env_clear()
        .env("HOME", &root)
        .env("XDG_STATE_HOME", &root)
        .env(
            "BOXLITE_TELEMETRY_URL",
            format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
        )
        .spawn()
        .unwrap();
    let body = receive(&listener, "204 No Content");
    assert!(upload.wait().unwrap().success());
    assert!(body.get("active_today").is_none());
    let row = body["pending_days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["backend"] == "local")
        .unwrap();
    assert_eq!(row["counts"]["execution.start"], WORKERS * 2 + 1);
    assert_eq!(over, 0, "producer calls exceeded the wall-clock budget");
}

#[test]
fn retry_freezes_delta_while_short_clients_keep_counting() {
    let (_tmp, root, listener, state) = package_client();
    let count = || {
        assert!(
            child(&root, &listener, "detached_upload")
                .env("BOXLITE_TEST_USAGE_CHILD", "python")
                .status()
                .unwrap()
                .success()
        );
    };
    let upload = |status| {
        advance_deadline(&state);
        let mut sender = Command::new(root.join("boxlite-telemetry-upload"))
            .env_clear()
            .env("HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .env(
                "BOXLITE_TELEMETRY_URL",
                format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap()),
            )
            .spawn()
            .unwrap();
        let body = receive(&listener, status);
        assert_eq!(sender.wait().unwrap().success(), status == "204 No Content");
        body["pending_days"][0].clone()
    };
    count();
    receive(&listener, "204 No Content");
    let first = upload("503 Unavailable");
    assert!(first["batch_id"].is_string());
    assert!(first.get("series_id").is_none());
    assert_eq!(first["counts"]["execution.start"], 1);
    count();
    count();
    assert_eq!(upload("204 No Content"), first);
    let second = upload("204 No Content");
    assert_ne!(second["batch_id"], first["batch_id"]);
    assert_eq!(second["counts"]["execution.start"], 2);
}

#[test]
fn overdue_period_survives_daily_reset_without_another_user_action() {
    let (_tmp, root, listener, state) = package_client();
    let launch = || {
        assert!(
            child(&root, &listener, "detached_upload")
                .env_remove("BOXLITE_TELEMETRY_INTERVAL")
                .env("BOXLITE_TEST_USAGE_CHILD", "python")
                .status()
                .unwrap()
                .success()
        );
    };
    launch();
    let id = receive(&listener, "204 No Content")["installation_id"].clone();
    advance_deadline(&state);
    let path = state.join("schedule.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    data["day"] = (Utc::now().date_naive() - chrono::Duration::days(1))
        .to_string()
        .into();
    fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
    launch();
    let marker = receive(&listener, "204 No Content");
    assert_eq!(marker["installation_id"], id);
    assert_eq!(marker["active_today"]["sdk"], "python");
    let counts = receive(&listener, "204 No Content");
    assert_eq!(counts["pending_days"][0]["counts"]["execution.start"], 2);
}

#[test]
fn idle_client_waits_for_next_record_after_deadline() {
    const IDLE: &str = "BOXLITE_IDLE_TEST";
    if let Some(stop) = env::var_os(IDLE) {
        let usage = Usage::new(Sdk::Python, None);
        usage.count(&["execution.start"]);
        fs::write(Path::new(&stop).with_extension("ready"), []).unwrap();
        until(|| Path::new(&stop).exists().then_some(()));
        usage.count(&["execution.start"]);
        drop(usage);
        return;
    }
    let (_tmp, root, listener, state) = package_client();
    assert!(
        child(&root, &listener, "detached_upload")
            .env("BOXLITE_TEST_USAGE_CHILD", "python")
            .status()
            .unwrap()
            .success()
    );
    receive(&listener, "204 No Content");
    let path = state.join("schedule.json");
    let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let due = Utc::now() + chrono::Duration::seconds(2);
    data["periods"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["next"] = serde_json::json!(due);
    fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    let stop = root.join("done");
    let mut proc = child(
        &root,
        &listener,
        "idle_client_waits_for_next_record_after_deadline",
    )
    .env(IDLE, &stop)
    .spawn()
    .unwrap();
    until(|| stop.with_extension("ready").exists().then_some(()));
    assert!(Utc::now() < due);
    let after = due + chrono::Duration::seconds(2);
    while Utc::now() < after {
        assert!(proc.try_wait().unwrap().is_none());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(listener.accept().is_err());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        data
    );
    fs::write(stop, []).unwrap();
    assert!(proc.wait().unwrap().success());
    let counts = receive(&listener, "204 No Content");
    assert_eq!(counts["pending_days"][0]["counts"]["execution.start"], 3);
    assert!(listener.accept().is_err());
}
