//! Single-writer synthetic peer. No cloud client, business endpoints, or deletion authority.
mod cache;
mod controls;
mod fleet;
mod recovery;
use bytes::Bytes;
use cache::Cache;
use cp_contracts::{config::PoolConfig, runner::valid_binary_digest, samples};
use fleet::{Beat, Fleet, Host};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    env,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::Mutex};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn ensure(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err("mock scope, identity or state mismatch".into())
    }
}

struct Api {
    env: String,
    project: String,
    region: String,
    pool: PoolConfig,
    minimum: u32,
    digests: HashSet<String>,
    manifests: HashSet<String>,
    cache: Option<Cache>,
    checkpoint: Option<recovery::Checkpoint>,
    blocked: bool,
    fleet: Fleet,
    queued: u32,
    deadline: u64,
    receipts: BTreeMap<String, (Value, Value)>,
}

fn config(region: &str, project: &str) -> Result<(PoolConfig, String)> {
    let cfg: Value = serde_json::from_slice(&std::fs::read(env::var("CP_SCALER_CONFIG")?)?)?;
    let pool: PoolConfig = serde_json::from_value(cfg["pool"].clone())?;
    pool.validate()?;
    ensure(
        cfg["gcp"]["environment"] == "ultra"
            && !project.is_empty()
            && cfg["gcp"]["project"] == project
            && cfg["gcp"]["region"] == region
            && cfg["gcp"]["network"] == "ultra"
            && cfg["gcp"]["subnet"] == "ultra"
            && cfg["gcp"]["pool_id"] == format!("ultra-{region}-next")
            && cfg["gcp"]["bucket"]
                .as_str()
                .is_some_and(|s| s.starts_with("ultra-mock-") && s.len() > "ultra-mock-".len())
            && pool.max_instances.min(pool.regions[0].max_instances)
                <= cp_contracts::config::ULTRA_MOCK_MAX_INSTANCES
            && pool.regions[0].region_id == region,
    )?;
    Ok((
        pool,
        cfg["slices"][0]
            .as_str()
            .ok_or("missing queue slice")?
            .to_owned(),
    ))
}

impl Api {
    fn scope() -> Result<String> {
        let env = env::var("CP_MOCK_ENV")?;
        for key in ["CP_ENV", "CP_ENVIRONMENT"] {
            if let Some(value) = env::var_os(key) {
                ensure(value.to_str() == Some(&env))?;
            }
        }
        ensure(matches!(env.as_str(), "local" | "ultra"))?;
        Ok(env)
    }

    async fn start(env: String) -> Result<Self> {
        let (project, region, pool, slice) = match env.as_str() {
            "local" => (
                "local".into(),
                "us-east5".to_owned(),
                samples::pool(),
                "07".to_owned(),
            ),
            "ultra" => {
                let region = env::var("CP_REGION")?;
                let project = env::var("CP_ULTRA_PROJECT")?;
                let (pool, slice) = config(&region, &project)?;
                (project, region, pool, slice)
            }
            _ => return Err("unsupported mock environment".into()),
        };
        let digests = env::var("CP_MOCK_DIGESTS")?
            .split(',')
            .map(String::from)
            .collect::<HashSet<_>>();
        ensure(digests.iter().all(|d| valid_binary_digest(d)))?;
        let manifests = env::var("CP_MOCK_MANIFESTS")
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect::<HashSet<_>>();
        ensure(
            manifests
                .iter()
                .all(|h| valid_binary_digest(&format!("sha256:{h}"))),
        )?;
        let checkpoint = recovery::Checkpoint::configured()?;
        let cache = Cache::connect(env == "ultra", &pool, slice, checkpoint.is_some()).await?;
        let minimum = pool.min_instances.max(pool.regions[0].min_instances);
        let mut api = Self {
            env,
            project,
            region,
            pool,
            minimum,
            digests,
            manifests,
            cache,
            checkpoint,
            blocked: false,
            fleet: Fleet::new(),
            queued: 0,
            deadline: 0,
            receipts: BTreeMap::new(),
        };
        api.restore().await?;
        Ok(api)
    }

    fn refresh(&mut self) -> Result<()> {
        ensure(!self.blocked)?;
        if self.env == "ultra" {
            let (pool, slice) = config(&self.region, &self.project)?;
            pool.accept_after(&self.pool)?;
            ensure(
                self.cache
                    .as_ref()
                    .is_some_and(|cache| cache.slice == slice),
            )?;
            self.minimum = pool.min_instances.max(pool.regions[0].min_instances);
            self.pool = pool;
        }
        Ok(())
    }

    async fn post(&mut self, path: &str, v: Value) -> Result<Value> {
        self.refresh()?;
        let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        if now >= self.deadline {
            self.queued = 0
        }
        if let Some(action) = path.strip_prefix("/internal/runner/release/") {
            if matches!(action, "stop" | "resume") {
                let id = v["request_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("missing request id")?
                    .to_owned();
                let request = json!([action, v]);
                if let Some((previous, reply)) = self.receipts.get(&id) {
                    ensure(*previous == request)?;
                    return Ok(reply.clone());
                }
                let result = self.release(action, &v, now)?;
                self.receipts.insert(id, (request, result.clone()));
                return Ok(result);
            }
            return self.release(action, &v, now);
        }
        if let Some(action) = path.strip_prefix("/internal/runner/drain/") {
            return self.drain(action, &v, now);
        }
        match path {
            "/mock/status" => {
                let hosts = self
                    .fleet
                    .iter()
                    .map(|(id, h)| {
                        (
                            id,
                            json!({"identity":h.version(),"info":h.info,
                    "snapshot":h.snap,"ledger":h.ledger,"current":h.current(now),"owner":h.owner,
                    "accepting":h.admitting(now),"fault":h.fault}),
                        )
                    })
                    .collect::<BTreeMap<_, _>>();
                return Ok(json!({"hosts":hosts,"queue":self.queued,"env":self.env}));
            }
            "/mock/heartbeat" => {
                let b: Beat = serde_json::from_value(v)?;
                let area = &self.pool.regions[0];
                ensure(
                    self.digests.contains(&b.binary)
                        && area.zones.contains(&b.zone)
                        && b.version.starts_with("mock-"),
                )?;
                let prior = self.fleet.get(&b.id);
                let limit = self.pool.max_instances.min(area.max_instances) as usize;
                ensure(self.env != "ultra" || prior.is_some() || self.fleet.len() < limit)?;
                let h = Host::beat(
                    b,
                    prior,
                    &self.project,
                    &self.region,
                    area.policy_version,
                    now,
                )?;
                let reply = json!({"revision":h.info.control_rev,"stopped":h.info.draining});
                if let Some(cache) = &self.cache {
                    cache.snapshot(&h, prior).await?;
                }
                self.fleet.insert(h.info.vm_instance_id.clone(), h);
                return Ok(reply);
            }
            "/mock/queue" => {
                let count = v["count"]
                    .as_u64()
                    .filter(|n| *n <= 256)
                    .ok_or("invalid backlog")? as u32;
                if let Some(cache) = &self.cache {
                    cache.demand(&self.region, count, now).await?;
                }
                self.queued = count;
                self.deadline = now + 120_000;
            }
            "/mock/load" | "/mock/fault" => {
                let h = self
                    .fleet
                    .get_mut(v["id"].as_str().ok_or("missing VM id")?)
                    .ok_or("unknown VM")?;
                if path == "/mock/load" {
                    h.set_load(&v)?;
                } else {
                    h.fault = match v["fault"].as_str() {
                        Some("none") => String::new(),
                        Some(s @ ("offline" | "no_ack" | "isolated" | "pending" | "reserved")) => {
                            s.into()
                        }
                        _ => return Err("unknown fault".into()),
                    }
                }
            }
            _ => return Err("unknown test endpoint".into()),
        }
        Ok(json!({"ok":true}))
    }
}

async fn serve(req: Request<Incoming>, api: &Mutex<Api>, token: &str) -> Response<Full<Bytes>> {
    let response = |status, data: Value| {
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(data.to_string())))
            .unwrap()
    };
    let path = req.uri().path().to_owned();
    if req.method() == Method::GET
        && matches!(path.as_str(), "/config-version" | "/health" | "/ready")
    {
        let mut api = api.lock().await;
        if api.refresh().is_err() {
            return response(StatusCode::SERVICE_UNAVAILABLE, json!(false));
        }
        return response(StatusCode::OK, json!(api.pool.config_version));
    }
    if req.method() != Method::POST
        || req
            .headers()
            .get("authorization")
            .is_none_or(|h| h.as_bytes() != token.as_bytes())
    {
        return response(StatusCode::UNAUTHORIZED, json!(false));
    }
    let Ok(body) = Limited::new(req.into_body(), 128 * 1024).collect().await else {
        return response(StatusCode::PAYLOAD_TOO_LARGE, json!(false));
    };
    let Ok(value) = serde_json::from_slice(&body.to_bytes()) else {
        return response(StatusCode::BAD_REQUEST, json!(false));
    };
    match api.lock().await.checked_post(&path, value).await {
        Ok(value) => response(StatusCode::OK, value),
        Err(_) => response(StatusCode::CONFLICT, json!(false)),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let scope = Api::scope()?;
    let addr = env::var("CP_MOCK_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8080".into())
        .parse::<SocketAddr>()?;
    let secret = env::var("CP_MOCK_TOKEN")?;
    ensure(addr.ip().is_loopback() && secret.trim().len() >= 32)?;
    let token = Arc::new(format!("Bearer {secret}"));
    let listener = TcpListener::bind(addr).await?;
    let api = Arc::new(Mutex::new(Api::start(scope).await?));
    println!("http://{}", listener.local_addr()?);
    loop {
        let (stream, _) = listener.accept().await?;
        let (api, token) = (api.clone(), token.clone());
        tokio::spawn(async move {
            let svc =
                service_fn(|req| async { Ok::<_, Infallible>(serve(req, &api, &token).await) });
            let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), svc);
            let _ = tokio::time::timeout(Duration::from_secs(10), connection).await;
        });
    }
}
