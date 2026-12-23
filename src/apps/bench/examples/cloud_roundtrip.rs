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
//!
//! Use fresh resources for each run. This program neither creates nor deletes
//! infrastructure. Clean up the dedicated resources after the check. After an
//! ambiguous failure reconcile the write before any subsequent run.

use cp_common::error::Kind;
use cp_http::{Client as Http, Config, Credentials};
use serde_json::{Value, json};
use std::{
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
const USAGE: &str = "cloud_roundtrip gcs cp-batch-<uuid-v4>";
const MAX_TOKEN: usize = 16 * 1024;

fn target<'a>(args: &'a [String], opt_in: Option<&str>) -> Result<&'a str> {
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
        [mode, _] if mode == "gcs" => Ok(name),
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

async fn probe(bucket: &str, token: String) -> Result<()> {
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
    let http = Http::authenticated("https://storage.googleapis.com", config, credentials)?;
    let mut report = storage(http, bucket, &mut samples).await?;
    if calls.load(Ordering::Relaxed) != 8 {
        return Err("unexpected GCS request count".into());
    }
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
        assert_eq!(target(&args, Some("1")).unwrap(), name);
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
