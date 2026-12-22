//! Manual, one-shot checks against pre-provisioned disposable resources.
//!
//! Run the offline checks with
//! `make cp-test CRATE=cp-bench CP_TEST_ARGS='--example cloud_roundtrip'`.
//! No test calls a cloud endpoint. The executable requires CP_CLOUD_ROUNDTRIP=1
//! and a short-lived access token in CP_CLOUD_TOKEN or piped on stdin. Supply
//! only the token, without the Bearer prefix. No credential discovery occurs.
//!
//! * `cloud_roundtrip gcs cp-batch-<uuid-v4>` creates pool.bin once in a
//!   globally named test bucket, then verifies metadata, CRC32C and bytes.
//! * `cloud_roundtrip pubsub <project-id> cp-batch-<uuid-v4>` uses a topic and
//!   an empty pull subscription with the same name. It publishes 12 records
//!   and acknowledges only matching deliveries. Use no other consumers.
//!
//! Use fresh resources for each run. This program neither creates nor deletes
//! infrastructure. Clean up the dedicated resources after the check. After an
//! ambiguous failure reconcile the write before any subsequent run.

use cp_common::error::Kind;
use cp_http::{Client as Http, Config, Credentials};
use cp_pubsub::{Batch, Client as Broker, Message};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::{self, BufRead, IsTerminal, Read},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const USAGE: &str =
    "cloud_roundtrip gcs cp-batch-<uuid-v4> | pubsub <project-id> cp-batch-<uuid-v4>";
const MAX_TOKEN: usize = 16 * 1024;

enum Target<'a> {
    Gcs(&'a str),
    PubSub(&'a str, &'a str),
}

fn target<'a>(args: &'a [String], opt_in: Option<&str>) -> Result<Target<'a>> {
    if opt_in != Some("1") {
        return Err("explicit CP_CLOUD_ROUNDTRIP=1 required".into());
    }
    let name = args.last().ok_or(USAGE)?;
    let suffix = name.strip_prefix("cp-batch-").ok_or(USAGE)?;
    let id = Uuid::parse_str(suffix).map_err(|_| USAGE)?;
    if id.to_string() != suffix
        || id.get_version_num() != 4
        || id.get_variant() != uuid::Variant::RFC4122
    {
        return Err(USAGE.into());
    }
    match args {
        [mode, _] if mode == "gcs" => Ok(Target::Gcs(name)),
        [mode, project, _]
            if mode == "pubsub"
                && (6..=30).contains(&project.len())
                && project.starts_with(|c: char| c.is_ascii_lowercase())
                && !project.ends_with('-')
                && project
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') =>
        {
            Ok(Target::PubSub(project, name))
        }
        _ => Err(USAGE.into()),
    }
}

fn token() -> Result<String> {
    let mut token = match env::var("CP_CLOUD_TOKEN") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) if !io::stdin().is_terminal() => {
            let mut line = String::new();
            io::stdin()
                .lock()
                .take((MAX_TOKEN + 3) as u64)
                .read_line(&mut line)
                .map_err(|_| "could not read token")?;
            line
        }
        _ => return Err("set CP_CLOUD_TOKEN or supply a token via a pipe".into()),
    };
    token.truncate(token.trim_end_matches(['\r', '\n']).len());
    if token.is_empty() || token.len() > MAX_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid access token".into());
    }
    Ok(token)
}

// Compare snapshots, never print socket addresses or pass secrets to lsof.
#[cfg(target_os = "macos")]
fn tcp_tuple() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/lsof")
        .env_clear()
        .stdin(std::process::Stdio::null())
        .args([
            "-nP",
            "-a",
            "-p",
            &std::process::id().to_string(),
            "-iTCP",
            "-sTCP:ESTABLISHED",
            "-Fn",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut tuples = text
        .lines()
        .filter(|s| s.starts_with('n') && s.contains("->") && s.ends_with(":443"));
    let first = tuples.next()?;
    tuples.next().is_none().then(|| first.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn tcp_tuple() -> Option<String> {
    None
}

#[derive(Default)]
struct Samples {
    first: Option<String>,
    missing: bool,
    changed: bool,
    count: usize,
}

impl Samples {
    fn observe(&mut self, tuple: Option<String>) {
        let Some(value) = tuple else {
            self.missing = true;
            return;
        };
        self.count += 1;
        if let Some(first) = &self.first {
            self.changed |= *first != value;
        } else {
            self.first = Some(value);
        }
    }

    fn status(&self) -> &'static str {
        if self.changed {
            "changed"
        } else if self.missing || self.count < 2 {
            "unverified"
        } else {
            "same_at_samples"
        }
    }
}

async fn storage(http: Http, bucket: &str, samples: &mut Samples) -> Result<Value> {
    let client = cp_storage::Client::new(http.clone(), bucket)?;
    let name = "pool.bin";
    let data = vec![73u8; 8192];
    let version = client
        .upload(name, 0, io::Cursor::new(data.clone()))
        .await?;
    samples.observe(tcp_tuple());

    // With max_in_flight=1 an unread response owns the only permit.
    let held = http.get(&["storage", "v1", "b", bucket, "o", name]).await?;
    if !matches!(client.head(name).await, Err(e) if e.kind()==Kind::Rejected) {
        return Err("expected rejection while the response was held".into());
    }
    let _: Value = held.json().await?;
    samples.observe(tcp_tuple());
    for _ in 0..5 {
        if client.head(name).await? != version {
            return Err("object metadata changed".into());
        }
        samples.observe(tcp_tuple());
    }
    let mut bytes = Vec::new();
    client.download(name, version, &mut bytes).await?;
    samples.observe(tcp_tuple());
    if bytes != data {
        return Err("object content changed".into());
    }
    client.close().await?;
    if !matches!(http.get(&["storage","v1","b",bucket,"o",name]).await,Err(e) if e.kind()==Kind::Rejected)
    {
        return Err("closed HTTP clone accepted work".into());
    }
    Ok(json!({"mode":"gcs","bytes":bytes.len(),"crc_verified":true,"concurrency_rejection":true}))
}

async fn messaging(
    http: Http,
    project: &str,
    name: &str,
    calls: &AtomicUsize,
    samples: &mut Samples,
) -> Result<Value> {
    let subscription: Value = http
        .get(&["v1", "projects", project, "subscriptions", name])
        .await?
        .json()
        .await?;
    if subscription["topic"] != format!("projects/{project}/topics/{name}") {
        return Err("subscription does not point to the dedicated topic".into());
    }
    let client = Broker::new(
        http,
        project,
        Batch {
            max_messages: 5,
            max_bytes: 1_048_576,
            max_wait: Duration::from_secs(1),
        },
    )?;
    let run = Uuid::new_v4();
    let messages: Vec<_> = (0..12)
        .map(|i| Message {
            event_id: format!("{run}-{i}"),
            data: vec![i; 128],
        })
        .collect();
    let mut pending: HashMap<_, _> = messages
        .iter()
        .map(|m| (m.event_id.as_str(), m.data.as_slice()))
        .collect();
    let before = calls.load(Ordering::Relaxed);
    let receipts = client
        .publish(name, &messages)
        .await
        .into_iter()
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    let publishes = calls.load(Ordering::Relaxed) - before;
    if receipts.len() != 12 || publishes != 3 {
        return Err("expected three batches with twelve unique receipts".into());
    }
    samples.observe(tcp_tuple());
    let mut pulls = Vec::new();
    while !pending.is_empty() && pulls.len() < 16 {
        let batch = client.pull(name).await?;
        samples.observe(tcp_tuple());
        pulls.push(batch.len());
        for delivery in &batch {
            if pending.remove(delivery.message.event_id.as_str())
                != Some(delivery.message.data.as_slice())
            {
                return Err(
                    "unexpected or duplicate delivery, leaving batch unacknowledged".into(),
                );
            }
        }
        for delivery in batch {
            client.ack(delivery).await?;
            samples.observe(tcp_tuple());
        }
    }
    if !pending.is_empty() || !pulls.iter().any(|n| *n > 1) {
        return Err("batch delivery not verified".into());
    }
    client.close().await?;
    if !matches!(client.pull(name).await,Err(e) if e.kind()==Kind::Rejected) {
        return Err("closed broker accepted work".into());
    }
    Ok(
        json!({"mode":"pubsub","publishes":publishes,"receipts":receipts.len(),"pulls":pulls,"acknowledged":12}),
    )
}

async fn probe(target: Target<'_>, token: String) -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let credentials: Credentials = Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(token.clone())
    });
    let config = Config {
        max_in_flight: 1,
        request: Duration::from_secs(40),
        ..Default::default()
    };
    let mut samples = Samples::default();
    let mut report = match target {
        Target::Gcs(bucket) => {
            let http = Http::authenticated("https://storage.googleapis.com", config, credentials)?;
            let result = storage(http, bucket, &mut samples).await?;
            if calls.load(Ordering::Relaxed) != 8 {
                return Err("unexpected GCS request count".into());
            }
            result
        }
        Target::PubSub(project, name) => {
            let http = Http::authenticated("https://pubsub.googleapis.com", config, credentials)?;
            messaging(http, project, name, &calls, &mut samples).await?
        }
    };
    report["tcp_tuple"] = json!(samples.status());
    report["socket_samples"] = json!(samples.count);
    report["credential_calls"] = json!(calls.load(Ordering::Relaxed));
    report["closed"] = json!(true);
    println!("{report}");
    if samples.changed {
        return Err("observed a change of TCP tuple".into());
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if matches!(args.as_slice(), [arg] if arg=="--help" || arg=="-h") {
        println!(
            "{USAGE}\nRequires CP_CLOUD_ROUNDTRIP=1 and CP_CLOUD_TOKEN or a piped token. Use fresh, dedicated resources only."
        );
        return Ok(());
    }
    let target = target(&args, env::var("CP_CLOUD_ROUNDTRIP").ok().as_deref())?;
    tokio::time::timeout(Duration::from_secs(110), probe(target, token()?)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_and_exact_resource_are_mandatory() {
        let name = format!("cp-batch-{}", Uuid::new_v4());
        let args = ["gcs".into(), name.clone()];
        assert!(target(&args, None).is_err());
        assert!(target(&args, Some("true")).is_err());
        assert!(matches!(target(&args, Some("1")), Ok(Target::Gcs(_))));
        for bad in [
            String::new(),
            name.to_uppercase(),
            format!("{name}/extra"),
            format!("cp-batch-{}", Uuid::nil()),
        ] {
            assert!(target(&["gcs".into(), bad], Some("1")).is_err());
        }
    }

    #[test]
    fn pubsub_requires_an_explicit_project() {
        let name = format!("cp-batch-{}", Uuid::new_v4());
        let args = ["pubsub".into(), "test-project".into(), name.clone()];
        assert!(matches!(target(&args, Some("1")), Ok(Target::PubSub(..))));
        assert!(target(&["pubsub".into(), name.clone()], Some("1")).is_err());
        assert!(target(&["pubsub".into(), "bad/path".into(), name], Some("1")).is_err());
    }

    #[test]
    fn missing_socket_observations_cannot_prove_reuse() {
        let mut samples = Samples::default();
        samples.observe(Some("first".into()));
        assert_eq!(samples.status(), "unverified");
        samples.observe(Some("first".into()));
        assert_eq!(samples.status(), "same_at_samples");
        samples.observe(None);
        assert_eq!(samples.status(), "unverified");
        samples.observe(Some("second".into()));
        assert_eq!(samples.status(), "changed");
    }
}
