//! Exercise recording, the exit flush and the daily upload with short-lived,
//! isolated client processes. All HTTP stays on loopback. No guest is booted.
#[path = "common/telemetry.rs"]
mod support;

use boxlite::telemetry::{Sdk, usage::Usage};
use serde_json::Value;
use std::{
    env, fs,
    io::{BufRead, BufReader},
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use support::{advance_deadline, child, isolated_client, only, receive_all, until, upload};

const OK: &str = "204 No Content";

fn client(root: &Path, listener: &TcpListener, test: &str, role: &str) -> Command {
    let mut client = child(root, listener, test);
    client.env(role, "1");
    client
}

/// A client whose exit only flushes, since no upload is due.
fn run(root: &Path, listener: &TcpListener, test: &str, role: &str) {
    let status = client(root, listener, test, role).status().unwrap();
    assert!(status.success());
    assert!(listener.accept().is_err());
}

/// The counts flushed and not yet claimed by an upload, summed over days and backends.
fn pending_count(state: &Path, key: &str) -> u64 {
    let Ok(receivers) = fs::read_dir(state.join("spool")) else {
        return 0;
    };
    let mut total = 0;
    for receiver in receivers {
        let path = receiver.unwrap().path().join("pending/counts.json");
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let file: Value = serde_json::from_slice(&bytes).expect("counts.json is one JSON object");
        for row in file["counts"].as_array().unwrap() {
            total += row["counts"][key].as_u64().unwrap_or(0);
        }
    }
    total
}

fn spool_entries(state: &Path, name: &str) -> usize {
    let Ok(receivers) = fs::read_dir(state.join("spool")) else {
        return 0;
    };
    receivers
        .filter(|receiver| receiver.as_ref().unwrap().path().join(name).exists())
        .count()
}

#[test]
fn exit_flushes_and_one_upload_per_interval_sends_the_sum() {
    const NAME: &str = "exit_flushes_and_one_upload_per_interval_sends_the_sum";
    if env::var_os("BOXLITE_QUERY_CHILD").is_some() {
        // Both clients stay open, so the process flushes once, when they close.
        let clients = [Usage::new(Sdk::Python, None), Usage::new(Sdk::Cli, None)];
        for client in &clients {
            client.count(&["box.list"]);
        }
        return;
    }
    let (_tmp, root, listener, state) = isolated_client();
    let launch = || run(&root, &listener, NAME, "BOXLITE_QUERY_CHILD");
    let uploading = || client(&root, &listener, NAME, "BOXLITE_QUERY_CHILD");

    // A new installation uploads at its first flush.
    let first = upload(uploading(), &listener, 3, OK);
    let markers: Vec<_> = first.iter().filter_map(|b| b.get("active_today")).collect();
    assert_eq!(markers.len(), 2);
    assert!(markers.iter().any(|m| m["sdk"] == "python"));
    assert!(markers.iter().any(|m| m["source"] == "cli"));
    assert!(
        first
            .iter()
            .all(|b| b["installation_id"] == first[0]["installation_id"])
    );
    let rows = only(&first, "usage_counts").as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["counts"], serde_json::json!({"box.list": 2}));

    // Until the interval passes, later processes only add to the shared file.
    launch();
    launch();
    assert_eq!(pending_count(&state, "box.list"), 4);

    advance_deadline(&state);
    let later = upload(uploading(), &listener, 1, OK);
    let rows = only(&later, "usage_counts").as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["backend"], "local");
    assert_eq!(rows[0]["counts"], serde_json::json!({"box.list": 6}));
    assert_eq!(rows[0]["has_activity"], true);
    assert_eq!(later[0]["installation_id"], first[0]["installation_id"]);
    // Both clients already sent today's marker.
    assert!(listener.accept().is_err());
    assert_eq!(pending_count(&state, "box.list"), 0);
    assert_eq!(spool_entries(&state, "sending"), 0);
}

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
        let clients = BACKENDS.map(|(url, _)| Usage::new(sdk, url));
        for client in &clients {
            client.count(&["box.create"]);
        }
        return;
    }

    let (_tmp, root, listener, state) = isolated_client();
    let mut user = None;
    for (i, (_, name)) in CLIENTS.iter().enumerate() {
        if i > 0 {
            advance_deadline(&state);
        }
        let mut matrix = child(&root, &listener, "client_backend_matrix");
        matrix.env("BOXLITE_MATRIX_CLIENT", i.to_string());
        // The last client of the process to close uploads for all three.
        let bodies = upload(matrix, &listener, BACKENDS.len() + 1, OK);
        for body in &bodies {
            let expected = user.get_or_insert_with(|| body["installation_id"].clone());
            assert!(expected.is_string());
            assert_eq!(&body["installation_id"], expected);
        }
        for (_, backend) in BACKENDS {
            let mut markers = bodies
                .iter()
                .filter_map(|body| body.get("active_today"))
                .filter(|marker| marker["backend"] == backend);
            let marker = markers.next().unwrap();
            assert!(markers.next().is_none());
            assert_eq!(marker["sdk"].as_str().unwrap_or("cli"), *name);
            assert_eq!(marker["source"], if *name == "cli" { "cli" } else { "sdk" });
            assert_eq!(marker["os"], std::env::consts::OS);
            assert_eq!(marker["arch"], std::env::consts::ARCH);
            if let Ok(zone) = iana_time_zone::get_timezone() {
                assert_eq!(marker["timezone"], zone);
            }
            assert_eq!(marker["ci"], "no");
            assert!(marker.get("installation_id").is_none());
        }
        let rows = only(&bodies, "usage_counts").as_array().unwrap();
        assert_eq!(rows.len(), BACKENDS.len());
        for row in rows {
            assert_eq!(row["counts"], serde_json::json!({"box.create": 1}));
            assert!(row["batch_id"].is_string());
        }
        assert!(listener.accept().is_err());
    }
}

#[test]
fn a_refused_upload_is_not_retried_and_later_data_is_kept() {
    const NAME: &str = "a_refused_upload_is_not_retried_and_later_data_is_kept";
    if env::var_os("BOXLITE_REFUSED_CHILD").is_some() {
        Usage::new(Sdk::Go, None).count(&["box.create"]);
        return;
    }
    let (_tmp, root, listener, state) = isolated_client();
    let launch = || run(&root, &listener, NAME, "BOXLITE_REFUSED_CHILD");
    let uploading = || client(&root, &listener, NAME, "BOXLITE_REFUSED_CHILD");
    upload(uploading(), &listener, 2, "503 Service Unavailable");
    assert_eq!(spool_entries(&state, "sending"), 0);
    assert_eq!(pending_count(&state, "box.create"), 0);

    // The mark was set by the refused attempt.
    launch();
    assert_eq!(pending_count(&state, "box.create"), 1);

    advance_deadline(&state);
    let bodies = upload(uploading(), &listener, 1, OK);
    let rows = only(&bodies, "usage_counts").as_array().unwrap();
    assert_eq!(rows[0]["counts"], serde_json::json!({"box.create": 2}));
    assert!(listener.accept().is_err());
}

#[test]
fn many_processes_share_one_counts_object_and_one_of_them_uploads() {
    const NAME: &str = "many_processes_share_one_counts_object_and_one_of_them_uploads";
    const PROCESSES: u64 = 5;
    const THREADS: u64 = 20;
    const CALLS: u64 = 50;
    if env::var_os("BOXLITE_BURST_CHILD").is_some() {
        let usage = Usage::new(Sdk::Rust, None);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    for _ in 0..CALLS {
                        usage.count(&["box.create"]);
                    }
                });
            }
        });
        return;
    }
    let (_tmp, root, listener, state) = isolated_client();
    let burst = |requests| {
        let children: Vec<_> = (0..PROCESSES)
            .map(|_| {
                client(&root, &listener, NAME, "BOXLITE_BURST_CHILD")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let bodies = receive_all(&listener, requests, OK);
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        bodies
    };
    let each = THREADS * CALLS;

    // Whichever process flushes first uploads. The others find the mark set.
    let bodies = burst(2);
    assert_eq!(only(&bodies, "active_today")["sdk"], "rust");
    let rows = only(&bodies, "usage_counts").as_array().unwrap();
    let sent = rows[0]["counts"]["box.create"].as_u64().unwrap();
    assert!(sent >= each && sent.is_multiple_of(each), "{sent}");
    assert!(listener.accept().is_err());
    assert_eq!(sent + pending_count(&state, "box.create"), PROCESSES * each);

    burst(0);
    assert!(listener.accept().is_err());
    assert_eq!(
        sent + pending_count(&state, "box.create"),
        2 * PROCESSES * each
    );
}

#[test]
fn an_exit_waits_for_a_silent_receiver_only_within_its_bound() {
    const NAME: &str = "an_exit_waits_for_a_silent_receiver_only_within_its_bound";
    if env::var_os("BOXLITE_SILENT_CHILD").is_some() {
        let clients = [Sdk::Python, Sdk::Node, Sdk::Go, Sdk::Rust].map(|sdk| Usage::new(sdk, None));
        for client in &clients {
            client.count(&["box.create"]);
        }
        return;
    }
    // Connections queue on the listener and are never answered.
    let (_tmp, root, listener, state) = isolated_client();
    let silent = || {
        let status = client(&root, &listener, NAME, "BOXLITE_SILENT_CHILD")
            .status()
            .unwrap();
        assert!(status.success());
    };
    let started = Instant::now();
    silent();
    let waited = started.elapsed();
    assert!(
        waited > Duration::from_secs(2),
        "the exit did not wait: {waited:?}"
    );
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    assert!(state.join("upload.json").exists());
    assert_eq!(spool_entries(&state, "sending"), 0);

    // The attempt is marked, so the next process neither waits nor sends.
    let started = Instant::now();
    silent();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(pending_count(&state, "box.create"), 4);
}

#[test]
fn a_user_opt_out_discards_unflushed_calls_and_stored_data() {
    const NAME: &str = "a_user_opt_out_discards_unflushed_calls_and_stored_data";
    if env::var_os("BOXLITE_OPTOUT_CHILD").is_some() {
        let usage = Usage::new(Sdk::Python, None);
        usage.count(&["box.create"]);
        if env::var_os("BOXLITE_OPTOUT_NOW").is_some() {
            let state = boxlite::telemetry::usage::directory().unwrap();
            fs::write(state.join("config.json"), r#"{"enabled":false}"#).unwrap();
        }
        return;
    }
    let (_tmp, root, listener, state) = isolated_client();
    let first = client(&root, &listener, NAME, "BOXLITE_OPTOUT_CHILD");
    upload(first, &listener, 2, OK);
    run(&root, &listener, NAME, "BOXLITE_OPTOUT_CHILD");
    assert_eq!(pending_count(&state, "box.create"), 1);

    let status = child(&root, &listener, NAME)
        .env("BOXLITE_OPTOUT_CHILD", "1")
        .env("BOXLITE_OPTOUT_NOW", "1")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!state.join("spool").exists());
    assert!(state.join("identity.json").exists());
    advance_deadline(&state);
    run(&root, &listener, NAME, "BOXLITE_OPTOUT_CHILD");
    assert!(!state.join("spool").exists());
}

#[test]
fn an_environment_opt_out_creates_no_state() {
    const NAME: &str = "an_environment_opt_out_creates_no_state";
    if env::var_os("BOXLITE_ENV_CHILD").is_some() {
        Usage::new(Sdk::Python, None).count(&["box.create"]);
        return;
    }
    for (name, value) in [("DO_NOT_TRACK", "1"), ("BOXLITE_TELEMETRY", "off")] {
        let (_tmp, root, listener, state) = isolated_client();
        let status = child(&root, &listener, NAME)
            .env("BOXLITE_ENV_CHILD", "1")
            .env(name, value)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!state.exists());
        assert!(listener.accept().is_err());
    }
}

/// The cost a public call pays for recording, with every process and thread
/// calling at the same instant.
#[test]
#[ignore = "run with make test:telemetry:latency on an idle host"]
fn latency_budget() {
    const NAME: &str = "latency_budget";
    const PROCESSES: usize = 5;
    const THREADS: usize = 20;
    const CALLS: usize = 50;
    if let Ok(home) = env::var("BOXLITE_BENCH_HOME") {
        let usage = Usage::new(Sdk::Rust, None);
        let gate = fs::File::open(Path::new(&home).join("start")).unwrap();
        println!("READY");
        gate.lock_shared().unwrap();
        let samples: Vec<u128> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..THREADS)
                .map(|_| {
                    scope.spawn(|| {
                        (0..CALLS)
                            .map(|_| {
                                let start = Instant::now();
                                usage.count(&["box.create"]);
                                start.elapsed().as_nanos()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect()
        });
        for sample in samples {
            println!("elapsed={sample}");
        }
        return;
    }
    let (_tmp, root, listener, state) = isolated_client();
    // Set the mark first, so the measured processes only flush at exit.
    let first = client(
        &root,
        &listener,
        "an_environment_opt_out_creates_no_state",
        "BOXLITE_ENV_CHILD",
    );
    upload(first, &listener, 2, OK);

    let gate = fs::File::create(root.join("start")).unwrap();
    gate.lock().unwrap();
    let mut children: Vec<_> = (0..PROCESSES)
        .map(|_| {
            child(&root, &listener, NAME)
                .args(["--ignored", "--nocapture"])
                .env("BOXLITE_BENCH_HOME", &root)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut outputs: Vec<_> = children
        .iter_mut()
        .map(|child| BufReader::new(child.stdout.take().unwrap()).lines())
        .collect();
    for output in &mut outputs {
        until(|| {
            output
                .next()
                .and_then(Result::ok)
                .filter(|l| l.contains("READY"))
        });
    }
    gate.unlock().unwrap();
    let mut micros: Vec<f64> = outputs
        .into_iter()
        .flat_map(|output| output.map_while(Result::ok).collect::<Vec<_>>())
        .filter_map(|line| line.rsplit_once("elapsed=")?.1.parse::<f64>().ok())
        .map(|nanos| nanos / 1000.0)
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let total = PROCESSES * THREADS * CALLS;
    assert_eq!(micros.len(), total);
    micros.sort_by(f64::total_cmp);
    let at = |quantile: f64| micros[((total as f64 * quantile) as usize).min(total - 1)];
    println!(
        "record call, {PROCESSES} processes x {THREADS} threads x {CALLS} calls: \
         p50={:.1}us p99={:.1}us max={:.1}us",
        at(0.50),
        at(0.99),
        at(1.0)
    );
    assert!(at(0.99) < 1000.0, "p99 above 1 ms");
    assert_eq!(pending_count(&state, "box.create"), total as u64);
}
