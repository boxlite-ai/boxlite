//! Real subprocesses, loopback HTTP, optional Envoy and Valkey Cluster.
//! All tests use a fresh namespace and an empty environment for child tools.
use cp_autoscaler::{
    Result, Sample,
    drain::{Api, Intent, Stage, Target},
    gcp::{Budget, Candidate},
    policy::{Engine, Input, Limits},
    valkey_source::Source,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
const RUNNER: &str = env!("CARGO_BIN_EXE_mock-runner");
const API: &str = env!("CARGO_BIN_EXE_mock-api");
const TOOL: &str = env!("CARGO_BIN_EXE_mock-workload");
const HOST: &str = "ultra-next-p1-0001";
const REGION: &str = "us-east5";

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Suite {
    _api: Guard,
    url: String,
    token: String,
    ns: String,
    pod: String,
    digest: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

impl Suite {
    fn new(cache: Option<&str>) -> Result<Self> {
        Self::boot(
            cache,
            format!("mock-{}", Uuid::new_v4()),
            Uuid::new_v4().to_string(),
            None,
        )
    }

    fn boot(
        cache: Option<&str>,
        ns: String,
        token: String,
        generation: Option<Uuid>,
    ) -> Result<Self> {
        let pod = Uuid::new_v4().to_string();
        let digest = format!("sha256:{:x}", Sha256::digest(std::fs::read(RUNNER)?));
        let mut api = Command::new(API);
        api.env_clear()
            .env("CP_MOCK_ENV", "local")
            .env("CP_MOCK_TOKEN", &token)
            .env("CP_MOCK_BIND", "127.0.0.1:0")
            .env("CP_MOCK_DIGESTS", &digest)
            .env("CP_MOCK_NAMESPACE", &ns)
            .env("POD_UID", &pod)
            .stdout(Stdio::piped());
        if let Some(endpoint) = cache {
            api.env("CP_VALKEY_URL", endpoint);
        }
        if let Some(id) = generation {
            api.env("CP_MOCK_RECOVERY_ID", id.to_string());
        }
        let mut guard = Guard(api.spawn()?);
        let mut url = String::new();
        BufReader::new(guard.0.stdout.take().unwrap()).read_line(&mut url)?;
        if url.is_empty() {
            return Err("mock API failed to start".into());
        }
        assert!(url.starts_with("http://127.0.0.1:"));
        Ok(Self {
            _api: guard,
            url: url.trim().to_string(),
            token,
            ns,
            pod,
            digest,
        })
    }
    fn command(&self, bin: &str) -> Command {
        let mut c = Command::new(bin);
        c.env_clear()
            .env("CP_MOCK_ENV", "local")
            .env("CP_MOCK_TOKEN", &self.token)
            .env("CP_MOCK_API", &self.url);
        c
    }
    fn runner(&self) -> Result<Guard> {
        Ok(Guard(
            self.command(RUNNER)
                .env("CP_MOCK_ID", "17")
                .env("CP_MOCK_NAME", HOST)
                .env("CP_MOCK_ZONE", "us-east5-a")
                .env("CP_MOCK_DISK", "disk-17")
                .spawn()?,
        ))
    }
    fn workload(&self, args: &[&str]) -> Value {
        let reply = self.command(TOOL).args(args).output().unwrap();
        assert!(
            reply.status.success(),
            "{:?} {}",
            args,
            String::from_utf8_lossy(&reply.stderr)
        );
        serde_json::from_slice(&reply.stdout).unwrap()
    }
    async fn wait(&self, test: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..70 {
            last = self.workload(&["status"])["hosts"]["17"].take();
            if last["current"] == true && test(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no matching heartbeat: {last}")
    }
    async fn post(&self, path: &str, data: Value) -> reqwest::Response {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .json(&data)
            .send()
            .await
            .unwrap()
    }
}

fn sample(v: &Value) -> Result<Sample> {
    Ok((
        serde_json::from_value(v["info"].clone())?,
        serde_json::from_value(v["snapshot"].clone())?,
        serde_json::from_value(v["ledger"].clone())?,
    ))
}

#[tokio::test]
async fn process_identity_fencing_and_no_synthetic_deletion() -> Result<()> {
    let s = Suite::new(None)?;
    let _runner = s.runner()?;
    let initial = s.wait(|v| v["accepting"] == true).await;
    assert_eq!(initial["identity"]["binary_digest"], s.digest);
    let before = sample(&initial)?;
    let target = Target::new("plan", HOST, &before.0)?;
    let token = s.token.clone();
    let client = cp_http::Client::authenticated(
        &s.url,
        Default::default(),
        Arc::new(move || Ok(token.clone())),
    )?;
    let api = Api::new(client);
    let stopped = api
        .advance(&target, &before, now(), Intent::Proceed)
        .await?;
    assert_eq!(stopped.stage, Stage::Draining);
    let draining = sample(&s.wait(|v| v["accepting"] == false).await)?;
    assert!(draining.0.drained_sample(&draining.1, &draining.2, now()));
    assert!(
        api.advance(&stopped, &draining, now(), Intent::Proceed)
            .await
            .is_err()
    );
    let cancelling = api
        .advance(&stopped, &draining, now(), Intent::Cancel)
        .await?;
    s.workload(&["fault", "17", "isolated"]);
    assert!(
        api.advance(&cancelling, &draining, now(), Intent::Cancel)
            .await
            .is_err()
    );
    s.workload(&["fault", "17", "none"]);
    let resuming = api
        .advance(&cancelling, &draining, now(), Intent::Cancel)
        .await?;
    let active = sample(&s.wait(|v| v["accepting"] == true).await)?;
    assert_eq!(
        api.advance(&resuming, &active, now(), Intent::Cancel)
            .await?
            .stage,
        Stage::Cancelled
    );
    Ok(())
}

#[tokio::test]
async fn release_stop_survives_restart_and_wrong_owner() -> Result<()> {
    let s = Suite::new(None)?;
    let runner = s.runner()?;
    let old = s.wait(|v| v["accepting"] == true).await;
    let release = |id: &str, v: &Value| {
        json!({"env":"local","region":REGION,"project":"local","release_id":id,
        "request_id":Uuid::new_v4().to_string(),"hosts":{"17":v["identity"]}})
    };
    let command = release("test", &old);
    for _ in 0..2 {
        let response = s
            .post("/internal/runner/release/stop", command.clone())
            .await
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(response["control_revs"]["17"], 2);
    }
    drop(runner);
    let _runner = s.runner()?;
    let stopped = s
        .wait(|v| {
            v["accepting"] == false
                && v["identity"]["runner_process_id"] != old["identity"]["runner_process_id"]
        })
        .await;
    let current = sample(&stopped)?;
    current.0.check_successor(&sample(&old)?.0)?;
    assert!(current.0.draining);
    for wrong in [release("foreign", &stopped), release("test", &old)] {
        assert_eq!(
            s.post("/internal/runner/release/resume", wrong)
                .await
                .status(),
            409
        );
    }
    s.post("/internal/runner/release/resume", release("test", &stopped))
        .await
        .error_for_status()?;
    let resumed = s.wait(|v| v["accepting"] == true).await;
    assert_eq!(resumed["identity"]["control_rev"], "3");
    Ok(())
}

#[tokio::test]
async fn untrusted_digest_and_foreign_scopes_are_rejected() -> Result<()> {
    let s = Suite::new(None)?;
    let measured = s
        .command(RUNNER)
        .env("CP_MOCK_DIGEST", "forged")
        .arg("--digest")
        .output()?;
    assert!(measured.status.success());
    assert_eq!(std::str::from_utf8(&measured.stdout)?.trim(), s.digest);

    let mut beat = json!({
        "id":"17","name":HOST,"zone":"us-east5-a","disk":"disk-17",
        "process":Uuid::new_v4().to_string(),"epoch":1,"sequence":1,
        "physical":{"cpu_milli":8000,"memory_mib":4096,"disk_bytes":8192},
        "version":"mock-test","applied":0,"accepting":false
    });
    for value in ["".to_owned(), format!("sha256:{}", "00".repeat(32))] {
        beat["binary"] = json!(value);
        assert_eq!(s.post("/mock/heartbeat", beat.clone()).await.status(), 409);
    }
    assert_eq!(s.workload(&["status"])["hosts"], json!({}));
    beat["binary"] = json!(s.digest);
    s.post("/mock/heartbeat", beat.clone())
        .await
        .error_for_status()?;
    assert_eq!(s.post("/mock/heartbeat", beat).await.status(), 409);
    assert_eq!(s.workload(&["status"])["hosts"]["17"]["accepting"], false);
    let unauthorized = s
        .command(TOOL)
        .env("CP_MOCK_TOKEN", Uuid::new_v4().to_string())
        .arg("status")
        .output()?;
    assert!(!unauthorized.status.success());
    assert!(String::from_utf8_lossy(&unauthorized.stderr).contains("401"));
    for env in ["dev", "stage", "prod"] {
        assert_eq!(
            s.post(
                "/internal/runner/release/inventory",
                json!({"env":env,"project":"local","region":REGION,"release_id":"test"})
            )
            .await
            .status(),
            409
        );
        let foreign = s.command(TOOL).env("CP_ENV", env).arg("status").output()?;
        assert!(!foreign.status.success());
    }
    Ok(())
}

#[test]
fn rejects_other_environments_without_network() {
    for bad in ["dev", "stage", "prod"] {
        for bin in [API, RUNNER, TOOL] {
            let status = Command::new(bin)
                .env_clear()
                .env("CP_MOCK_ENV", bad)
                .env("CP_MOCK_API", "http://127.0.0.1:1")
                .env("CP_MOCK_TOKEN", Uuid::new_v4().to_string())
                .arg("status")
                .output()
                .unwrap();
            assert!(!status.status.success());
            let error = String::from_utf8_lossy(&status.stderr);
            assert!(error.contains("mock"), "{bin} on {bad} returned {error}");
        }
    }
}

#[tokio::test]
#[ignore = "needs isolated local CP_VALKEY_URL through Envoy"]
async fn workload_visible_to_real_scaler() -> Result<()> {
    let url = env::var("CP_VALKEY_URL")?;
    let s = Suite::new(Some(&url))?;
    let _runner = s.runner()?;
    s.wait(|v| v["accepting"] == true).await;
    let cache = cp_valkey::Valkey::connect(&url, &Default::default()).await?;
    let source = Source {
        cache: &cache,
        region: REGION,
        project: "local",
        env: &s.ns,
    };
    for (percentage, expected) in [("70", 0), ("80", 1)] {
        s.workload(&["load", "17", percentage, "0", "0"]);
        let status = s
            .wait(|v| {
                v["snapshot"]["usage"]["cpu_milli"] == 80 * percentage.parse::<u64>().unwrap()
            })
            .await;
        let now = now();
        let reading = source
            .sample(std::slice::from_ref(&s.pod), &["07".into()], now)
            .await?;
        assert_eq!(reading.samples[0].1.usage, sample(&status)?.1.usage);
        let b = Budget {
            sampled_ms: now,
            candidates: vec![Candidate {
                machine: "test-machine".into(),
                zone: "us-east5-a".into(),
                physical: reading.samples[0].0.physical,
                cost: 1,
                charges: [("ip".into(), 1)].into(),
                capabilities: vec!["isolation".into()],
            }],
            remaining: [("ip".into(), 1)].into(),
        };
        let d = Engine::default()
            .decide(Input {
                now_ms: now,
                region: REGION,
                samples: &reading.samples,
                waiting: &reading.waiting,
                grants: &reading.grants,
                budget: &b,
                pending: &[],
                limits: Limits {
                    max: 2,
                    existing: 1,
                    ..Default::default()
                },
            })
            .await?;
        assert_eq!(d.add, [expected]);
    }
    for n in [10, 0] {
        s.workload(&["queue", &n.to_string()]);
        let now = now();
        let r = source
            .sample(std::slice::from_ref(&s.pod), &["07".into()], now)
            .await?;
        assert_eq!(
            cp_autoscaler::effective(now, REGION, &r.waiting, &r.grants)
                .unwrap()
                .count,
            n
        );
    }

    // A stale process must not erase data belonging to another producer.
    let queue = cp_contracts::redis::Key::Queue("07", &s.pod).name(&s.ns)?;
    let inserted = cache
        .pipeline(
            vec![
                redis::cmd("ZADD")
                    .arg(&queue)
                    .arg(now())
                    .arg("foreign")
                    .clone(),
            ],
            cp_valkey::Effect::Write,
        )
        .await?;
    assert_eq!(redis::from_redis_value::<u64>(&inserted[0])?, 1);
    assert_eq!(
        s.post("/mock/queue", json!({"count":0})).await.status(),
        409
    );
    let members = cache
        .pipeline(
            vec![redis::cmd("ZRANGE").arg(&queue).arg(0).arg(-1).clone()],
            cp_valkey::Effect::Read,
        )
        .await?;
    assert_eq!(
        redis::from_redis_value::<Vec<String>>(&members[0])?,
        ["foreign"]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs isolated local CP_VALKEY_URL through Envoy"]
async fn api_recreation_retains_the_stop_owner_and_receipt() -> Result<()> {
    let url = env::var("CP_VALKEY_URL")?;
    let ns = format!("mock-{}", Uuid::new_v4());
    let token = Uuid::new_v4().to_string();
    let generation = Uuid::new_v4();
    let boot = |id| Suite::boot(Some(&url), ns.clone(), token.clone(), Some(id));
    let s = boot(generation)?;
    let runner = s.runner()?;
    let old = s.wait(|v| v["accepting"] == true).await;
    let command = |owner: &str, v: &Value| {
        json!({"env":"local","region":REGION,"project":"local","release_id":owner,
               "request_id":Uuid::new_v4().to_string(),"hosts":{"17":v["identity"]}})
    };
    let stop = "/internal/runner/release/stop";
    let resume = "/internal/runner/release/resume";
    let request = command("original", &old);
    let receipt = s
        .post(stop, request.clone())
        .await
        .error_for_status()?
        .json::<Value>()
        .await?;
    let held = s
        .wait(|v| v["accepting"] == false && v["owner"] == "release:original")
        .await;
    drop(runner);
    drop(s);
    assert!(boot(Uuid::new_v4()).is_err());
    let next = boot(generation)?;
    let initial = &next.workload(&["status"])["hosts"]["17"];
    assert_eq!(initial["owner"], "release:original");
    assert_eq!(initial["current"], false);
    assert_eq!(initial["accepting"], false);
    assert_eq!(
        next.post(stop, request)
            .await
            .error_for_status()?
            .json::<Value>()
            .await?,
        receipt
    );
    assert_eq!(
        next.post(resume, command("original", &held)).await.status(),
        409
    );
    let _runner = next.runner()?;
    let stopped = next
        .wait(|v| v["accepting"] == false && v["owner"] == "release:original")
        .await;
    assert_ne!(
        stopped["identity"]["runner_process_id"],
        held["identity"]["runner_process_id"]
    );
    assert_eq!(
        next.post(resume, command("wrong", &stopped)).await.status(),
        409
    );
    next.post(resume, command("original", &stopped))
        .await
        .error_for_status()?;
    assert_eq!(
        next.wait(|v| v["accepting"] == true).await["identity"]["control_rev"],
        "3"
    );
    Ok(())
}
