use super::*;
use crate::BoxIDMint;
use chrono::Utc;
use queue::{Changes, Outcome, Pending, Queue};
use serde_json::Value;
use tempfile::tempdir;

use receiver::Receiver;

fn sample() -> Pending {
    Pending::new(
        event::Context::current(Uuid::new_v4(), Sdk::Rust),
        Event::new(Kind::Create, true, None, Some(Uuid::new_v4())),
        ENDPOINT,
    )
}

fn enqueue(queue: &mut Queue, prototype: &Pending, count: usize) -> Vec<Uuid> {
    (0..count)
        .map(|_| {
            let mut entry = prototype.clone();
            entry.event.event_id = Uuid::new_v4();
            let id = entry.id();
            queue.push(entry, 0, &mut Changes::default());
            id
        })
        .collect()
}

#[test]
fn retry_combines_old_and_new_without_changing_ids_or_sharing_attempt_counts() {
    let mut queue = Queue::default();
    let prototype = sample();
    let mut changes = Changes::default();
    let first = enqueue(&mut queue, &prototype, 20);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    let now = Utc::now();
    queue.finish(batch.entries, Outcome::Retry(None), now, &mut changes);
    let wait = queue.backoff.until_ms - now.timestamp_millis();
    assert!((5000..=6250).contains(&wait));
    let next = enqueue(&mut queue, &prototype, 35);
    let retry = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    assert_eq!(retry.entries.len(), 50);
    for (entry, id) in retry.entries.iter().zip(first.iter().chain(&next)) {
        assert_eq!(&entry.id(), id);
        assert_eq!(entry.attempts, if first.contains(id) { 2 } else { 1 });
    }
    queue.finish(retry.entries, Outcome::Accepted, now, &mut changes);
    assert_eq!(queue.backoff.until_ms, 0);
    assert_eq!(
        queue.ready.iter().map(Pending::id).collect::<Vec<_>>(),
        next[30..]
    );
}

#[test]
fn oversized_batches_split_without_new_events_and_singletons_are_discarded() {
    let mut queue = Queue::default();
    let mut changes = Changes::default();
    let prototype = sample();
    let original = enqueue(&mut queue, &prototype, 3);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    let tail = enqueue(&mut queue, &prototype, 1);
    queue.finish(batch.entries, Outcome::Split, Utc::now(), &mut changes);
    for (ids, outcome) in [
        (&original[..1], Outcome::Split),
        (&original[1..], Outcome::Accepted),
        (tail.as_slice(), Outcome::Discard),
    ] {
        let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
        assert_eq!(
            batch.entries.iter().map(Pending::id).collect::<Vec<_>>(),
            ids
        );
        queue.finish(batch.entries, outcome, Utc::now(), &mut changes);
    }
    assert!(queue.ready.is_empty());
}

#[test]
fn queue_bounds_age_and_attempts() {
    let mut queue = Queue::default();
    let mut changes = Changes::default();
    let prototype = sample();
    let first = enqueue(&mut queue, &prototype, 2049);
    assert_eq!(queue.ready.len(), 2048);
    assert_eq!(queue.ready[0].id(), first[1]);
    let now = Utc::now();
    queue.ready[0].event.timestamp = now - chrono::Duration::hours(24);
    queue.ready[1].attempts = 4;
    queue.expire(now, &mut changes);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    assert_eq!(batch.entries[0].attempts, 5);
    queue.finish(batch.entries, Outcome::Retry(Some(45)), now, &mut changes);
    assert_eq!(queue.backoff.until_ms, now.timestamp_millis() + 45_000);
    assert_eq!(queue.ready[0].id(), first[3]);
    assert_eq!(changes.delete, first[1..3]);
}

#[test]
fn batches_are_scoped_to_the_original_context_and_encoded_body_size() {
    let mut queue = Queue::default();
    let mut changes = Changes::default();
    let prototype = sample();
    let mut other = prototype.clone();
    other.context = event::Context::current(prototype.context.installation_id, Sdk::Go);
    enqueue(&mut queue, &prototype, 1);
    enqueue(&mut queue, &other, 1);
    enqueue(&mut queue, &prototype, 1);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    let body: Value = serde_json::from_slice(&batch.body).unwrap();
    assert_eq!(body["events"].as_array().unwrap().len(), 2);
    assert_eq!(body["sdk"], "rust");
    assert_eq!(queue.ready.len(), 1);
    assert_eq!(queue.ready.front().unwrap().context, other.context);

    // Make two events fit exactly at the wire limit. The third must wait.
    let mut jumbo = serde_json::to_value(&prototype).unwrap();
    jumbo["context"]["version"] =
        Value::String("x".repeat(64 * 1024 - batch.body.len() + env!("CARGO_PKG_VERSION").len()));
    let mut queue = Queue::default();
    enqueue(&mut queue, &serde_json::from_value(jumbo).unwrap(), 3);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    assert_eq!(batch.body.len(), 64 * 1024);
    assert_eq!(batch.entries.len(), 2);
    assert_eq!(queue.ready.len(), 1);
}

#[tokio::test]
async fn immediate_delivery_and_in_flight_arrivals_are_independent() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let telemetry = mock.start(home.path(), Sdk::Python);
    let id = BoxIDMint::mint();
    telemetry.record(Kind::Create, Some(&id), true, None);
    let request = mock.next().await;
    let first = &request.body["events"][0];
    assert_eq!(first["event"], "box.create");
    assert_eq!(request.body["sdk"], "python");
    assert_eq!(request.body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(request.body["os"], std::env::consts::OS);
    let reference = first["box_ref"].clone();
    let installation = request.body["installation_id"].clone();
    for value in [&reference, &installation, &first["event_id"]] {
        assert_eq!(
            Uuid::parse_str(value.as_str().unwrap())
                .unwrap()
                .get_version_num(),
            4
        );
    }
    assert!(!request.body.to_string().contains(id.as_str()));
    assert_eq!(first["timestamp"].as_str().unwrap().len(), 24);
    telemetry.record(Kind::Start, Some(&id), true, Some(Trigger::Implicit));
    telemetry.accepted(&id).unwrap().completed(2);
    mock.idle().await;
    request.accept().await;
    let next = mock.next().await;
    let events = next.body["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["trigger"], "implicit");
    assert_eq!(events[1]["event"], "box.exec");
    assert_eq!(events[1]["success"], true);
    assert_eq!(events[2]["event"], "box.exec.completed");
    assert_eq!(events[2]["exec_event_id"], events[1]["event_id"]);
    assert_eq!(events[2]["success"], false);
    assert_eq!(events[2]["exit_code"], 2);
    assert!(events[2]["duration_ms"].is_u64());
    assert!(events.iter().all(|e| e["box_ref"] == reference));
    next.accept().await;
    telemetry.finish();
    assert!(store::load(home.path()).unwrap().queue.ready.is_empty());

    let cli = mock.start(home.path(), Sdk::Cli);
    cli.record(Kind::Remove, Some(&id), true, Some(Trigger::Requested));
    let last = mock.next().await;
    assert_eq!(last.body["installation_id"], installation);
    assert_eq!(last.body["sdk"], "cli");
    assert_eq!(last.body["events"][0]["box_ref"], reference);
    last.accept().await;
    cli.finish();
    assert!(store::load(home.path()).unwrap().refs.get(&id).to_string() != reference);
}

#[tokio::test]
async fn shutdown_keeps_unacknowledged_events_and_replays_the_original_context() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let telemetry = mock.start(home.path(), Sdk::Serve);
    telemetry.record(Kind::Create, None, false, None);
    let hanging = mock.next().await;
    let start = Instant::now();
    telemetry.finish();
    telemetry.finish();
    assert!(start.elapsed() < Duration::from_millis(180));
    let stored = store::load(home.path()).unwrap();
    assert_eq!(stored.queue.ready.len(), 1);
    assert_eq!(stored.queue.ready[0].attempts, 1);
    let next = mock.start(home.path(), Sdk::Cli);
    let replay = mock.next().await;
    assert_eq!(hanging.body, replay.body);
    replay
        .reply(202, "", r#"{"accepted":0,"duplicate":1,"filtered":0}"#)
        .await;
    next.finish();
    assert!(store::load(home.path()).unwrap().queue.ready.is_empty());
}

#[tokio::test]
async fn retry_after_survives_restart_and_blocks_new_events_during_shutdown() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let telemetry = mock.start(home.path(), Sdk::Go);
    telemetry.record(Kind::Create, None, false, None);
    let request = mock.next().await;
    let now = Utc::now();
    request.reply(429, "Retry-After: 60\r\n", "").await;
    telemetry.finish();
    let next = mock.start(home.path(), Sdk::Go);
    next.record(
        Kind::Stop,
        Some(&BoxIDMint::mint()),
        true,
        Some(Trigger::Shutdown),
    );
    next.finish();
    mock.idle().await;
    let stored = store::load(home.path()).unwrap();
    assert!(stored.queue.backoff.until_ms >= now.timestamp_millis() + 60_000);
    assert_eq!(stored.queue.ready.len(), 2);
    assert_eq!(stored.queue.ready[0].attempts, 1);
    assert_eq!(stored.queue.ready[1].attempts, 0);
}

#[tokio::test]
async fn response_handling_never_follows_a_redirect_or_accepts_an_invalid_receipt() {
    let mock = Receiver::bind().await;
    for (status, headers, body, expected) in [
        (
            202,
            "",
            r#"{"accepted":0,"duplicate":0,"filtered":1}"#,
            Outcome::Accepted,
        ),
        (
            202,
            "",
            r#"{"accepted":0,"duplicate":0,"filtered":0}"#,
            Outcome::Retry(None),
        ),
        (
            202,
            "",
            r#"{"accepted":-1,"duplicate":1,"filtered":1}"#,
            Outcome::Retry(None),
        ),
        (202, "", "{}", Outcome::Retry(None)),
        (200, "", "", Outcome::Retry(None)),
        (
            307,
            "Location: https://opensource.telemetry.boxlite.ai/different\r\n",
            "",
            Outcome::Discard,
        ),
        (
            307,
            "Location: http://reports.example.org/v1/events\r\n",
            "",
            Outcome::Discard,
        ),
        (400, "", "", Outcome::Discard),
        (413, "", "", Outcome::Split),
        (415, "", "", Outcome::Discard),
        (429, "Retry-After: 0\r\n", "", Outcome::Retry(Some(0))),
        (503, "Retry-After: 90\r\n", "", Outcome::Retry(Some(90))),
        (503, "Retry-After: text\r\n", "", Outcome::Retry(None)),
        (500, "", "", Outcome::Retry(None)),
    ] {
        let post = http::post(
            mock.client.clone(),
            ENDPOINT.parse().unwrap(),
            preview().unwrap().into_bytes(),
            1,
        );
        let (actual, ()) = tokio::join!(post, async {
            mock.next().await.reply(status, headers, body).await;
        });
        assert_eq!(actual, expected);
    }
    mock.idle().await;
}

#[tokio::test]
async fn sqlite_failure_does_not_block_upload() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    std::fs::create_dir(home.path().join("telemetry.sqlite3")).unwrap();
    let telemetry = mock.start(home.path(), Sdk::C);
    telemetry.record(Kind::Create, None, false, None);
    let request = mock.next().await;
    assert_eq!(request.body["sdk"], "c");
    request.accept().await;
    telemetry.finish();
    mock.idle().await;
}

#[tokio::test]
async fn home_preference_is_rechecked_before_send_and_invalid_json_fails_closed() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    for contents in [r#"{"enabled":false}"#, "invalid json"] {
        std::fs::write(home.path().join("telemetry.json"), contents).unwrap();
        let telemetry = mock.start(home.path(), Sdk::Rust);
        assert!(telemetry.accepted(&BoxIDMint::mint()).is_none());
        telemetry.finish();
        assert!(!home.path().join("telemetry.sqlite3").exists());
    }
    set_preference(home.path(), true).unwrap();
    let telemetry = mock.start(home.path(), Sdk::Rust);
    // Keep the first request in flight so the cached preference is still enabled.
    telemetry.record(Kind::Create, None, false, None);
    let first = mock.next().await;
    set_preference(home.path(), false).unwrap();
    telemetry.record(Kind::Snapshot, Some(&BoxIDMint::mint()), true, None);
    first.accept().await;
    telemetry.finish();
    mock.idle().await;
    assert!(store::load(home.path()).unwrap().queue.ready.is_empty());
}

// Park the writer just before it obtains the local index for a transaction.
// Events without an assigned box do not need this lock on the operation thread.
fn pause_writer(telemetry: &Telemetry) -> mpsc::Sender<()> {
    let refs = telemetry.0.as_ref().unwrap().references.clone();
    let (locked, ready) = mpsc::channel();
    let (resume, paused) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _held = refs.lock();
        locked.send(()).unwrap();
        let _ = paused.recv_timeout(Duration::from_secs(10));
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    resume
}

#[tokio::test]
async fn acknowledgement_before_commit_is_applied_after_the_insert() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let telemetry = mock.start(home.path(), Sdk::Rust);
    let pause = pause_writer(&telemetry);
    telemetry.record(Kind::Create, None, false, None);
    let first = mock.next().await;
    telemetry.record(Kind::Clone, None, false, None);
    first.accept().await;
    // The second request proves the first receipt was processed with the writer blocked.
    let next = mock.next().await;
    assert_eq!(next.body["events"][0]["event"], "box.clone");
    drop(pause);
    next.accept().await;
    telemetry.finish();
    let stored = store::load(home.path()).unwrap();
    assert!(stored.installation.is_some());
    assert!(stored.queue.ready.is_empty());
}

#[tokio::test]
async fn blocked_writer_and_hanging_http_share_one_shutdown_deadline() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let telemetry = mock.start(home.path(), Sdk::Rust);
    let pause = pause_writer(&telemetry);
    telemetry.record(Kind::Create, None, false, None);
    let _hanging = mock.next().await;
    let start = Instant::now();
    telemetry.finish();
    telemetry.finish();
    assert!((EXIT_BUDGET..Duration::from_millis(180)).contains(&start.elapsed()));
    let finished = telemetry.0.as_ref().unwrap().finished.lock();
    assert!(matches!(
        finished.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    drop(pause);
    assert!(matches!(
        finished.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[tokio::test]
async fn process_switch_controls_live_and_future_runtimes_without_changing_preferences() {
    // The public process switch must not affect unrelated tests running in parallel.
    const CHILD: &str = "BOXLITE_TEST_SWITCH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "telemetry::tests::process_switch_controls_live_and_future_runtimes_without_changing_preferences"])
            .env(CHILD, "1")
            .status().unwrap();
        assert!(status.success());
        return;
    }

    let mock = Receiver::bind().await;
    let (a, b, c) = (tempdir().unwrap(), tempdir().unwrap(), tempdir().unwrap());
    let first = mock.start(a.path(), Sdk::Rust);
    let second = mock.start(b.path(), Sdk::Python);
    let id = BoxIDMint::mint();
    first.record(Kind::Create, Some(&id), true, None);
    let initial = mock.next().await;
    let event_id = initial.body["events"][0]["event_id"].clone();
    set_telemetry_enabled(false);
    let third = mock.start(c.path(), Sdk::Node);
    for runtime in [&first, &second, &third] {
        assert!(runtime.accepted(&id).is_none());
    }
    drop(initial);
    mock.idle().await;
    set_preference(c.path(), false).unwrap();
    set_telemetry_enabled(true);
    let replay = mock.next().await;
    assert_eq!(replay.body["events"][0]["event_id"], event_id);
    assert_eq!(replay.body["events"].as_array().unwrap().len(), 1);
    replay.accept().await;
    first.finish();
    second.record(Kind::Create, Some(&id), true, None);
    let allowed = mock.next().await;
    assert_eq!(allowed.body["sdk"], "python");
    allowed.accept().await;
    second.finish();
    third.record(Kind::Create, Some(&id), true, None);
    third.finish();
    mock.idle().await;
    assert_eq!(preference(a.path()).unwrap(), None);
    assert_eq!(preference(b.path()).unwrap(), None);
    assert_eq!(preference(c.path()).unwrap(), Some(false));
    assert!(!c.path().join("telemetry.sqlite3").exists());

    set_telemetry_enabled(false);
    let disabled = mock.start(a.path(), Sdk::Rust);
    disabled.record(Kind::Remove, Some(&id), true, Some(Trigger::Requested));
    disabled.finish();
    mock.idle().await;
    let db = rusqlite::Connection::open(a.path().join("telemetry.sqlite3")).unwrap();
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM box_refs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn full_ingress_drops_the_new_event_before_allocating_an_identifier() {
    let (tx, mut input) = tokio::sync::mpsc::channel(CHANNEL_SIZE);
    let collector = Collector {
        control: Arc::new(Control::default()),
        references: Default::default(),
        tx,
        dropped: AtomicU64::new(0),
        finished: Mutex::new(mpsc::channel().1),
    };
    collector.control.enabled.store(true, Ordering::Release);
    let mut ids = Vec::new();
    for _ in 0..CHANNEL_SIZE {
        let (id, _) = collector
            .enqueue(|| Event::new(Kind::Create, false, None, None))
            .unwrap();
        ids.push(id);
    }
    assert!(
        collector
            .enqueue(|| panic!("full queue created an event"))
            .is_none()
    );
    assert_eq!(collector.dropped.load(Ordering::Relaxed), 1);
    for expected in ids {
        let Input::Event(event) = input.try_recv().unwrap() else {
            panic!("expected event")
        };
        assert_eq!(event.event_id, expected);
    }
}

fn save_destination(home: &Path, url: &str) {
    let config = serde_json::json!({"enabled":true,"endpoint":url});
    std::fs::write(home.join("telemetry.json"), config.to_string()).unwrap();
}

#[tokio::test]
async fn queued_events_only_replay_to_their_original_destination() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let custom = format!("https://{}/team/Events", receiver::CUSTOM_HOST);
    save_destination(home.path(), &custom);
    let first = mock.start(home.path(), Sdk::Cli);
    first.record(Kind::Create, None, false, None);
    let hanging = mock.next_at(receiver::CUSTOM_HOST, "/team/Events").await;
    assert!(!hanging.body.to_string().contains(receiver::CUSTOM_HOST));
    first.finish();

    std::fs::remove_file(home.path().join("telemetry.json")).unwrap();
    let second = mock.start(home.path(), Sdk::Cli);
    second.record(Kind::Clone, None, false, None);
    let public = mock.next().await;
    assert_eq!(public.body["events"].as_array().unwrap().len(), 1);
    assert_eq!(public.body["events"][0]["event"], "box.clone");

    // A running process also rechecks the endpoint before its next request.
    save_destination(home.path(), &custom);
    public.accept().await;
    let replay = mock.next_at(receiver::CUSTOM_HOST, "/team/Events").await;
    assert_eq!(replay.body, hanging.body);
    replay.accept().await;
    second.finish();
    assert!(store::load(home.path()).unwrap().queue.ready.is_empty());
}

#[tokio::test]
async fn switching_to_http_keeps_pending_https_events_private() {
    // A disk write can outlive the shutdown budget. Reopen the home only after
    // both threads release it so a busy database cannot mask a routing error.
    fn close_home(runtime: Telemetry) {
        runtime.finish();
        let finished = runtime.0.as_ref().unwrap().finished.lock();
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(4)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let host = mock.custom_authority();
    let path = "/team/Events";
    let secure = format!("https://{host}{path}");
    save_destination(home.path(), &secure);
    let first = mock.start(home.path(), Sdk::Cli);
    first.record(Kind::Create, None, false, None);
    let pending = mock.next_at(&host, path).await;
    close_home(first);
    assert_eq!(store::load(home.path()).unwrap().queue.ready.len(), 1);

    save_destination(home.path(), &format!("http://{host}{path}"));
    let second = mock.start(home.path(), Sdk::Cli);
    second.record(Kind::Clone, None, false, None);
    let plain = mock.next_http_at(&host, path).await;
    assert_eq!(plain.body["events"].as_array().unwrap().len(), 1);
    assert_eq!(plain.body["events"][0]["event"], "box.clone");

    save_destination(home.path(), &secure);
    plain.accept().await;
    let replay = mock.next_at(&host, path).await;
    assert_eq!(replay.body, pending.body);
    replay.accept().await;
    close_home(second);
    assert!(store::load(home.path()).unwrap().queue.ready.is_empty());
}

#[tokio::test]
async fn environment_destination_overrides_file_for_initial_send_and_retry() {
    const CHILD: &str = "BOXLITE_TEST_ENDPOINT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "telemetry::tests::environment_destination_overrides_file_for_initial_send_and_retry"])
            .env(CHILD, "1")
            .env("BOXLITE_TELEMETRY_URL", format!("https://{}/custom", receiver::CUSTOM_HOST))
            .status().unwrap();
        assert!(status.success());
        return;
    }

    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    save_destination(home.path(), ENDPOINT);
    let from_env = |sdk| {
        Telemetry::connect(
            config::Source::new(home.path()),
            sdk,
            Some(mock.client.clone()),
        )
    };
    let runtime = from_env(Sdk::Serve);
    runtime.record(Kind::Create, None, false, None);
    let first = mock.next_at(receiver::CUSTOM_HOST, "/custom").await;
    let body = first.body.clone();
    first.reply(503, "Retry-After: 0\r\n", "").await;
    let retry = mock.next_at(receiver::CUSTOM_HOST, "/custom").await;
    assert_eq!(retry.body, body);
    retry.accept().await;
    runtime.finish();
    set_preference(home.path(), false).unwrap();
    let disabled = from_env(Sdk::Rust);
    assert!(disabled.accepted(&BoxIDMint::mint()).is_none());
    disabled.finish();
    mock.idle().await;
}

#[tokio::test]
async fn invalid_destinations_pause_collection_instead_of_sending_to_default() {
    let mock = Receiver::bind().await;
    let home = tempdir().unwrap();
    let file = home.path().join("telemetry.json");
    for contents in [r#"{"enabled":null}"#, r#"{"endpoint":false}"#] {
        std::fs::write(&file, contents).unwrap();
        let runtime = mock.start(home.path(), Sdk::Rust);
        assert!(runtime.accepted(&BoxIDMint::mint()).is_none());
        runtime.finish();
    }
    set_preference(home.path(), true).unwrap();
    let invalid = mock.start(home.path(), Sdk::Cli);
    assert!(invalid.accepted(&BoxIDMint::mint()).is_none());
    invalid.finish();
    for value in [
        "",
        "bad-url",
        "https:reports.example.org",
        "http:reports.example.org",
        "ftp://reports.example.org/events",
        "http://user:pw@reports.example.org",
        "http://reports.example.org/#part",
        "http://reports.example.org/?token=private",
        "https://user:pw@reports.example.org",
        "https://reports.example.org/#part",
        "https://reports.example.org/?token=private",
    ] {
        save_destination(home.path(), value);
        let runtime = mock.start(home.path(), Sdk::Node);
        assert!(runtime.accepted(&BoxIDMint::mint()).is_none());
        runtime.finish();
    }
    mock.idle().await;
    assert!(!home.path().join("telemetry.sqlite3").exists());
}

#[test]
fn a_batch_skips_other_receivers_even_with_identical_context() {
    let mut queue = Queue::default();
    let mut changes = Changes::default();
    let standard = sample();
    let custom = "https://reports.example.org/v1/events";
    let private = Pending::new(standard.context.clone(), standard.event.clone(), custom);
    let first = enqueue(&mut queue, &standard, 1);
    let others = enqueue(&mut queue, &private, 2);
    let last = enqueue(&mut queue, &standard, 1);
    let batch = queue.take_batch(ENDPOINT, &mut changes).unwrap();
    assert_eq!(
        batch.entries.iter().map(Pending::id).collect::<Vec<_>>(),
        [first[0], last[0]]
    );
    let next = queue.take_batch(custom, &mut changes).unwrap();
    assert_eq!(
        next.entries.iter().map(Pending::id).collect::<Vec<_>>(),
        others
    );
    assert!(queue.ready.is_empty());
}

#[test]
fn environment_controls_override_saved_settings_before_storage() {
    const CHILD: &str = "BOXLITE_TEST_USAGE_CONTROL";
    if let Ok(name) = std::env::var(CHILD) {
        let dir = tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("telemetry.json"),
            r#"{"enabled":true,"interval":"3h"}"#,
        )
        .unwrap();
        let config = settings(home).unwrap();
        assert_eq!(config.disabled_by, Some(name.as_str()));
        assert_eq!(config.interval_hours, 6);
        let collector = Telemetry::new(home, Sdk::Python);
        assert!(collector.accepted(&BoxIDMint::mint()).is_none());
        assert_eq!(std::fs::read_dir(home).unwrap().count(), 1);
        return;
    }
    for (name, value) in [("DO_NOT_TRACK", "1"), ("BOXLITE_TELEMETRY", "off")] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "telemetry::tests::environment_controls_override_saved_settings_before_storage",
            ])
            .env_remove("BOXLITE_TELEMETRY")
            .env_remove("DO_NOT_TRACK")
            .env(name, value)
            .env(CHILD, name)
            .env("BOXLITE_TELEMETRY_INTERVAL", "6h")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
