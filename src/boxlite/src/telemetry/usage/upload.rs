//! One upload per interval and receiver for all of a user's processes. The
//! winner of `upload.lock` claims the spool and writes the mark before any
//! network work, so an attempt is never repeated. Claimed data is deleted
//! afterwards, delivered or not.
use super::{
    counts::{self, Backend, digest},
    events::{self, Trace},
    spool::{Active, Claim, DayCounts, Spool},
    state,
};
use crate::telemetry::{Sdk, USAGE_VERSION, config, http};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path, time::Duration};
use uuid::Uuid;

/// All requests of one upload share this budget, so a closing process that
/// waits for it still exits in time.
const BUDGET: Duration = Duration::from_secs(8);

#[derive(Serialize)]
struct Marker<'a> {
    #[serde(flatten)]
    activity: &'a Active,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wsl2: Option<bool>,
}

fn valid_zone(zone: &str) -> bool {
    zone.len() <= 128
        && zone.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-.".contains(&b))
        })
}

impl<'a> Marker<'a> {
    fn valid(&self) -> bool {
        self.activity.context.valid()
            && self.activity.target.as_ref().is_none_or(|target| {
                matches!(
                    target.os.as_str(),
                    "linux" | "macos" | "windows" | "unknown"
                ) && matches!(target.arch.as_str(), "x86_64" | "aarch64" | "unknown")
            })
    }

    fn new(activity: &'a Active) -> Self {
        let Some(target) = &activity.target else {
            return Self {
                activity,
                timezone: None,
                wsl2: None,
            };
        };
        let timezone = iana_time_zone::get_timezone()
            .ok()
            .filter(|zone| valid_zone(zone));
        let wsl2 = target.os == "linux"
            && std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .is_ok_and(|release| release.to_ascii_lowercase().contains("wsl2"));
        Self {
            activity,
            timezone,
            wsl2: wsl2.then_some(true),
        }
    }
}

#[derive(Serialize)]
struct CountReport<'a> {
    day: NaiveDate,
    batch_id: Uuid,
    has_activity: bool,
    backend: Backend,
    counts: &'a BTreeMap<String, u64>,
}

impl<'a> TryFrom<&'a DayCounts> for CountReport<'a> {
    type Error = io::Error;
    fn try_from(item: &'a DayCounts) -> io::Result<Self> {
        Ok(Self {
            has_activity: counts::classify(&item.counts)?,
            day: item.day,
            batch_id: Uuid::new_v4(),
            backend: item.backend,
            counts: &item.counts,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Payload<'a> {
    ActiveToday(Marker<'a>),
    UsageCounts(Vec<CountReport<'a>>),
    Events(&'a [Trace]),
}

#[derive(Serialize)]
struct Request<'a> {
    v: u8,
    installation_id: Uuid,
    #[serde(flatten)]
    payload: Payload<'a>,
}

/// One `active_today` already handed to an upload.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Sent {
    day: NaiveDate,
    source: String,
    sdk: Option<Sdk>,
    backend: Backend,
}

impl From<&Active> for Sent {
    fn from(active: &Active) -> Self {
        Self {
            day: active.day,
            source: active.context.source.clone(),
            sdk: active.context.sdk,
            backend: active.context.backend,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Mark {
    next: DateTime<Utc>,
    sent: Vec<Sent>,
}

// Keyed by receiver. A damaged file counts as no mark.
type Marks = BTreeMap<String, Mark>;

fn marks(path: &Path) -> Marks {
    state::read(path).ok().flatten().unwrap_or_default()
}

/// Upload if the interval has passed and no other thread is uploading.
pub(super) fn run(root: &Path, settings: &config::Settings) -> io::Result<()> {
    let endpoint = settings.endpoint.as_str();
    let receiver = digest(endpoint.as_bytes())[..16].to_string();
    let path = root.join("upload.json");
    let now = Utc::now();
    let due = |marks: &Marks| marks.get(&receiver).is_none_or(|mark| mark.next <= now);
    if !due(&marks(&path)) {
        return Ok(());
    }
    state::prepare(root)?;
    let lock = state::open_private(&root.join("upload.lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let mut all = marks(&path);
    if !due(&all) {
        return Ok(());
    }
    let spool = Spool::new(root, endpoint);
    let mut claim = spool.claim()?;
    let mut sent = all
        .remove(&receiver)
        .map(|mark| mark.sent)
        .unwrap_or_default();
    claim.counts.active.retain(|active| {
        let key = Sent::from(active);
        let new = !sent.contains(&key);
        if new {
            sent.push(key);
        }
        new
    });
    sent.retain(|item| item.day + chrono::Duration::days(2) >= now.date_naive());
    let next = now + chrono::Duration::hours(settings.interval_hours.into());
    all.insert(receiver, Mark { next, sent });
    state::replace(&path, &all)?;
    let delivered = send(root, endpoint, claim);
    spool.discard()?;
    delivered
}

fn send(root: &Path, endpoint: &str, claim: Claim) -> io::Result<()> {
    let id = state::Identity::load(root)?.installation_id;
    let body = |payload| {
        serde_json::to_vec(&Request {
            v: USAGE_VERSION,
            installation_id: id,
            payload,
        })
    };
    let mut bodies = Vec::new();
    for active in &claim.counts.active {
        let marker = Marker::new(active);
        if marker.valid() {
            bodies.push(body(Payload::ActiveToday(marker))?);
        }
    }
    // An entry that fails validation is dropped without holding back the rest.
    let reports: Vec<_> = claim
        .counts
        .counts
        .iter()
        .filter_map(|item| CountReport::try_from(item).ok())
        .collect();
    if !reports.is_empty() {
        bodies.push(body(Payload::UsageCounts(reports))?);
    }
    let traces = events::grouped(claim.traces);
    if !traces.is_empty() {
        bodies.push(body(Payload::Events(&traces))?);
    }
    if bodies.is_empty() {
        return Ok(());
    }
    let client = http::client_builder().build().map_err(io::Error::other)?;
    let requests = bodies
        .into_iter()
        .map(|body| deliver(&client, endpoint, body));
    within(BUDGET, futures::future::join_all(requests))?
        .into_iter()
        .collect()
}

/// Run `work` for at most `budget`. A name lookup can stay blocked in the
/// resolver after its request timed out, and dropping the runtime would wait
/// for it. The runtime is shut down in the background instead.
fn within<T>(budget: Duration, work: impl Future<Output = T>) -> io::Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let done = runtime.block_on(async { tokio::time::timeout(budget, work).await });
    runtime.shutdown_background();
    done.map_err(|_| io::Error::other("usage upload ran out of time"))
}

async fn deliver(client: &reqwest::Client, endpoint: &str, body: Vec<u8>) -> io::Result<()> {
    let response = client
        .post(endpoint)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| io::Error::other("usage upload failed"))?;
    if response.status() != reqwest::StatusCode::NO_CONTENT {
        return Err(io::Error::other("usage was not acknowledged"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{
        Kind,
        event::Event,
        usage::{
            counts::Context,
            spool::{Counts, Target},
        },
    };
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::mpsc::{Receiver, channel},
    };

    /// A loopback receiver answering every request with `status`, or never.
    fn receiver(status: Option<&'static str>) -> (String, Receiver<serde_json::Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap());
        let (bodies, received) = channel();
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut length = 0;
                for line in reader.by_ref().lines() {
                    let line = line.unwrap().to_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.strip_prefix("content-length: ") {
                        length = n.parse().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                if bodies
                    .send(serde_json::from_slice(&bytes).unwrap())
                    .is_err()
                {
                    return;
                }
                match status {
                    Some(status) => write!(
                        conn,
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap(),
                    None => silent.push(conn),
                }
            }
        });
        (url, received)
    }

    fn client(root: &Path, url: &str) -> config::Settings {
        state::prepare(root).unwrap();
        let config = serde_json::json!({ "endpoint": url });
        std::fs::write(root.join("config.json"), config.to_string()).unwrap();
        config::settings(root).unwrap()
    }

    fn flush(root: &Path, settings: &config::Settings, clients: &[Sdk]) {
        let day = Utc::now().date_naive();
        let mut counts = Counts::default();
        counts.add(day, Backend::Local, "box.create", 2);
        let mut traces = Vec::new();
        for sdk in clients {
            let context = Context::new(*sdk, Backend::Local).unwrap();
            counts.activate(&Active {
                day,
                context: context.clone(),
                target: Some(Target::current()),
            });
            traces.push(Trace {
                context,
                event: Event::new(Kind::Create, Uuid::new_v4(), Utc::now()),
            });
        }
        Spool::new(root, settings.endpoint.as_str())
            .write(&counts, &traces)
            .unwrap();
    }

    fn kinds(received: &Receiver<serde_json::Value>) -> Vec<String> {
        let mut kinds: Vec<_> = received
            .try_iter()
            .map(|body| {
                assert_eq!(body["v"], 1);
                assert_eq!(body.as_object().unwrap().len(), 3);
                let keys = ["active_today", "usage_counts", "events"];
                keys.into_iter()
                    .find(|key| body.get(key).is_some())
                    .unwrap()
                    .to_string()
            })
            .collect();
        kinds.sort();
        kinds
    }

    // Make the next upload due without touching the markers already sent.
    fn expire(root: &Path) {
        let path = root.join("upload.json");
        let mut all = marks(&path);
        for mark in all.values_mut() {
            mark.next = Utc::now() - chrono::Duration::seconds(1);
        }
        state::replace(&path, &all).unwrap();
    }

    fn spool_dirs(root: &Path) -> Vec<String> {
        let Ok(receivers) = std::fs::read_dir(root.join("spool")) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for receiver in receivers {
            for entry in std::fs::read_dir(receiver.unwrap().path()).unwrap() {
                names.push(entry.unwrap().file_name().into_string().unwrap());
            }
        }
        names
    }

    #[test]
    fn one_upload_per_interval_sends_everything_and_one_marker_per_day() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("state");
        let (url, received) = receiver(Some("204 No Content"));
        let settings = client(root, &url);
        flush(root, &settings, &[Sdk::Python, Sdk::Cli]);
        run(root, &settings).unwrap();
        assert_eq!(
            kinds(&received),
            ["active_today", "active_today", "events", "usage_counts"]
        );
        assert!(spool_dirs(root).is_empty());

        // The mark holds back the next flush until the interval has passed.
        flush(root, &settings, &[Sdk::Python]);
        run(root, &settings).unwrap();
        assert!(kinds(&received).is_empty());
        assert_eq!(spool_dirs(root), ["pending"]);

        expire(root);
        run(root, &settings).unwrap();
        assert_eq!(kinds(&received), ["events", "usage_counts"]);
    }

    #[test]
    fn a_refused_upload_is_marked_and_its_data_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("state");
        let (url, received) = receiver(Some("503 Service Unavailable"));
        let settings = client(root, &url);
        flush(root, &settings, &[Sdk::Python]);
        assert!(run(root, &settings).is_err());
        assert_eq!(kinds(&received).len(), 3);
        assert!(spool_dirs(root).is_empty());
        run(root, &settings).unwrap();
        assert!(kinds(&received).is_empty());
    }

    #[test]
    fn the_mark_is_written_before_a_receiver_that_never_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("state");
        let (url, received) = receiver(None);
        let settings = client(root, &url);
        flush(
            root,
            &settings,
            &[Sdk::Python, Sdk::Cli, Sdk::Go, Sdk::Node],
        );
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            let upload = scope.spawn(|| run(root, &settings));
            // Every request is in flight together, and the mark is already set.
            let mut arrived = 0;
            while arrived < 6 {
                received.recv_timeout(Duration::from_secs(5)).unwrap();
                arrived += 1;
            }
            let all = marks(&root.join("upload.json"));
            assert!(all.values().all(|mark| mark.next > Utc::now()));
            assert_eq!(all.values().next().unwrap().sent.len(), 4);
            assert!(upload.join().unwrap().is_err());
        });
        assert!(started.elapsed() < BUDGET);
        assert!(spool_dirs(root).is_empty());
    }

    #[test]
    fn the_budget_holds_while_a_blocking_task_still_runs() {
        let started = std::time::Instant::now();
        let stuck = within(Duration::from_millis(50), async {
            // Stands for a name lookup blocked in the resolver.
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(3)));
            std::future::pending::<()>().await
        });
        assert!(stuck.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(within(Duration::from_secs(1), async { 7 }).unwrap(), 7);
    }

    #[test]
    fn only_the_holder_of_the_upload_lock_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("state");
        let (url, received) = receiver(Some("204 No Content"));
        let settings = client(root, &url);
        flush(root, &settings, &[Sdk::Python]);
        let holder = state::open_private(&root.join("upload.lock")).unwrap();
        holder.lock().unwrap();
        run(root, &settings).unwrap();
        assert!(kinds(&received).is_empty());
        assert_eq!(spool_dirs(root), ["pending"]);
        holder.unlock().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| run(root, &settings).unwrap());
            }
        });
        assert_eq!(kinds(&received), ["active_today", "events", "usage_counts"]);
    }

    #[test]
    fn data_of_an_interrupted_upload_is_deleted_unsent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("state");
        let (url, received) = receiver(Some("204 No Content"));
        let settings = client(root, &url);
        flush(root, &settings, &[Sdk::Python]);
        // A process that was killed after its claim.
        Spool::new(root, &url).claim().unwrap();
        assert_eq!(spool_dirs(root), ["sending"]);
        run(root, &settings).unwrap();
        assert!(kinds(&received).is_empty());
        assert!(spool_dirs(root).is_empty());
    }

    #[test]
    fn activity_uses_only_these_counts_and_validates_all_keys() {
        let mut item = DayCounts {
            day: Utc::now().date_naive(),
            backend: Backend::Cloud,
            counts: [("opt.exec.async".into(), 1)].into(),
        };
        assert!(!CountReport::try_from(&item).unwrap().has_activity);
        item.counts.insert("execution.wait".into(), 1);
        assert!(CountReport::try_from(&item).unwrap().has_activity);
        for (key, n) in [
            ("unknown", 1),
            ("cli.exec", 1),
            ("sdk.simplebox.exec", 1),
            ("opt.orchestration.task", 1),
            ("file.upload", 0),
            ("file.upload", u64::MAX),
        ] {
            item.counts.insert(key.into(), n);
            assert!(CountReport::try_from(&item).is_err());
            item.counts.remove(key);
        }
    }

    #[test]
    fn timezone_rejects_paths_and_unbounded_labels() {
        for name in ["Etc/UTC", "Asia/Shanghai", "Etc/GMT+8", &"A".repeat(128)] {
            assert!(valid_zone(name));
        }
        for name in [
            "",
            "/etc/localtime",
            "../a",
            "A//B",
            "Bad Zone",
            &"A".repeat(129),
        ] {
            assert!(!valid_zone(name));
        }
    }

    #[test]
    fn marker_rechecks_flushed_context_and_host_labels() {
        let mut active = Active {
            day: Utc::now().date_naive(),
            context: Context::new(Sdk::Python, Backend::Cloud).unwrap(),
            target: Some(Target::current()),
        };
        assert!(Marker::new(&active).valid());
        active.target.as_mut().unwrap().os = "host".into();
        assert!(!Marker::new(&active).valid());
        active.target = None;
        active.context.runtime_version = "local build".into();
        assert!(!Marker::new(&active).valid());
    }

    #[test]
    fn a_marker_without_target_carries_no_host_labels() {
        let id = Uuid::new_v4();
        let active = Active {
            day: Utc::now().date_naive(),
            context: Context::new(Sdk::Cli, Backend::Cloud).unwrap(),
            target: None,
        };
        let json = serde_json::to_value(Request {
            v: USAGE_VERSION,
            installation_id: id,
            payload: Payload::ActiveToday(Marker::new(&active)),
        })
        .unwrap();
        assert_eq!(json["installation_id"], id.to_string());
        assert_eq!(json["active_today"]["source"], "cli");
        assert_eq!(json["active_today"]["backend"], "cloud");
        for key in ["os", "arch", "timezone", "wsl2", "sdk"] {
            assert!(json["active_today"].get(key).is_none());
        }
        assert_eq!(json.as_object().unwrap().len(), 3);
    }
}
