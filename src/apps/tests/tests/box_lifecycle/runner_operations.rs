#[path = "runner_operations/authorization.rs"]
mod authorization;
#[path = "runner_operations/control.rs"]
mod control;
#[path = "runner_operations/delivery.rs"]
mod delivery;
#[path = "runner_operations/removal.rs"]
mod removal;
#[path = "runner_operations/retirement.rs"]
mod retirement;

use super::*;
use cp_api::{
    Boxes, Limits,
    service::{Ingress, Listeners},
};
use cp_autoscaler::{
    Sample,
    drain::{Api, Intent, Stage, Target},
};
use cp_contracts::{redis::Key, runner::drain::Origin};
use std::{
    fs,
    sync::{Arc, atomic::AtomicBool},
};
use support::{Executor, LOCAL, recorder};

struct Endpoint {
    _listeners: Listeners,
    _otlp: recorder::Server,
    url: String,
    client: reqwest::Client,
    ca: String,
}

impl Endpoint {
    async fn start(api: &Boxes, name: &str) -> Test<Self> {
        let dir = tempfile::tempdir()?;
        let cert = rcgen::generate_simple_self_signed(vec![name.to_owned()])?;
        fs::write(dir.path().join("tls.crt"), cert.cert.pem())?;
        fs::write(dir.path().join("tls.key"), cert.key_pair.serialize_pem())?;
        let (acceptor, expires) = cp_rpc::tls::https(dir.path(), name)?;
        let otlp = recorder::Server::start(|_| recorder::reply(200, "")).await;
        let listeners = Listeners::bind(
            api,
            Ingress {
                https: LOCAL,
                reports: LOCAL,
                probes: LOCAL,
                otlp: otlp.url.clone(),
                acceptor,
                expires,
                limits: Limits::default(),
            },
        )
        .await?;
        let addr = listeners.https_addr();
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_der(cert.cert.der())?)
            .resolve(name, addr)
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            _listeners: listeners,
            _otlp: otlp,
            ca: cert.cert.pem(),
            url: format!("https://{name}:{}", addr.port()),
            client,
        })
    }

    fn post(&self, action: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/internal/runner/{action}", self.url))
    }

    fn scaler(&self, token: String) -> Test<Api> {
        self.scaler_at(self._listeners.https_addr(), token)
    }

    fn scaler_at(&self, addr: std::net::SocketAddr, token: String) -> Test<Api> {
        let mut url = url::Url::parse(&self.url)?;
        url.set_port(Some(addr.port()))
            .map_err(|_| "invalid test endpoint")?;
        Ok(Api::new(cp_http::Client::authenticated_with_ca(
            url.as_str(),
            cp_http::Config {
                loopback: Some(addr),
                ..Default::default()
            },
            Arc::new(move || Ok(token.clone())),
            self.ca.as_bytes(),
        )?))
    }

    // Forward encrypted bytes unchanged through the TLS handshake. Once the
    // selected action is authorized, close the stream on its first reply.
    async fn lose_reply(
        &self,
        caller: &Executor,
        target: &Target,
        sample: &cp_autoscaler::Sample,
        intent: Intent,
    ) -> Test {
        use cp_common::error::{Error, Kind};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
        };
        let listener = TcpListener::bind(LOCAL).await?;
        let scaler = self.scaler_at(listener.local_addr()?, caller.token.clone())?;
        let upstream = self._listeners.https_addr();
        let (_, armed) = caller.cut_reply.as_ref().unwrap();
        let relay = async {
            let (client, _) = listener.accept().await?;
            let (mut from_client, mut to_client) = client.into_split();
            let (mut from_server, mut to_server) = TcpStream::connect(upstream).await?.into_split();
            let mut data = [0u8; 8192];
            let mut reply = [0u8; 8192];
            loop {
                tokio::select! {
                    count=from_client.read(&mut data) => {
                        let n=count?;
                        if n==0 {return Err("client ended before the lost reply".into())}
                        to_server.write_all(&data[..n]).await?;
                    }
                    count=from_server.read(&mut reply) => {
                        let n=count?;
                        if n==0 {return Err("server ended before the lost reply".into())}
                        if armed.load(Ordering::Acquire) {return Ok::<_,Box<dyn std::error::Error+Send+Sync>>(())}
                        to_client.write_all(&reply[..n]).await?;
                    }
                }
            }
        };
        let (cut, outcome) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(relay, scaler.advance(target, sample, now(), intent))
        })
        .await?;
        cut?;
        let error = outcome.unwrap_err();
        assert_eq!(
            error.downcast_ref::<Error>().map(Error::kind),
            Some(Kind::UnknownWrite)
        );
        Ok(())
    }
}

fn runner_capacity() -> Resources {
    Resources {
        cpu_milli: 4000,
        mem_mib: 8192,
        disk_bytes: 8 << 30,
    }
}

async fn runner() -> Test<Rig> {
    Rig::in_pool(
        runner_capacity(),
        Duration::from_secs(5),
        format!("local-ops{}", Uuid::new_v4().simple()),
        Uuid::new_v4().to_string(),
    )
    .await
}

async fn paused_runner() -> Test<(Rig, Arc<AtomicBool>)> {
    ledger::paused_runner(
        runner_capacity(),
        format!("local-ops{}", Uuid::new_v4().simple()),
    )
    .await
}

// Freeze only periodic reports. The API can still register the heartbeat
// and adopt it while the test prepares the next request.
async fn next_heartbeat(
    rig: &Rig,
    paused: &AtomicBool,
    ready: impl Fn(&Sample) -> bool,
) -> Test<Sample> {
    paused.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let sample = native::observe(rig, &ready).await?;
            paused.store(true, Ordering::Release);
            // Consecutive heartbeats can share a deadline. An in-flight
            // publication can also supersede the sample at the pause.
            let id = &sample.0.runner_id;
            let seq = sample.1.heartbeat_seq.to_string();
            let reg = rig.fields(Key::Registration(id)).await?;
            let snapshot = rig.fields(Key::Snapshot(id)).await?;
            if reg.get("last_heartbeat") == Some(&seq)
                && snapshot.get("heartbeat_seq") == Some(&seq)
            {
                return Test::Ok(sample);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

async fn pending_delivery(
    rig: &Rig,
    paused: &AtomicBool,
    target: &Target,
    revision: u64,
) -> Test<Sample> {
    let pending = next_heartbeat(rig, paused, |(i, s, l)| i.pending_control(s, l, now())).await?;
    assert!(target.matches(&pending.0));
    assert_eq!(pending.0.control_rev, revision);
    assert_eq!(pending.1.applied_control_rev, Some(revision - 1));
    Ok(pending)
}

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

async fn peer(rig: &Rig, executor: Executor) -> Test<(Boxes, Endpoint)> {
    let mut inventory = (*rig.inventory).clone();
    inventory.executor = Some(executor);
    // A peer's runtime can exit while other APIs still use the same primary.
    let database = cp_database::Database::connect(
        &support::endpoint("CP_DATABASE_URL", "postgres")?,
        &Default::default(),
    )
    .await?;
    let boxes = Boxes::new(
        rig.cfg.clone(),
        Uuid::new_v4(),
        database,
        rig.cache.clone(),
        Arc::new(inventory),
        rig.commerce.clone(),
    )?;
    let endpoint =
        Endpoint::start(&boxes, &format!("api.{}.internal", rig.cfg.environment)).await?;
    Ok((boxes, endpoint))
}

async fn plan(rig: &Rig, target: &Target, authority: &cp_api::RunnerAuthority) -> Test {
    plan_from(rig, target, authority, Origin::Manual).await
}

async fn plan_from(
    rig: &Rig,
    target: &Target,
    authority: &cp_api::RunnerAuthority,
    origin: Origin,
) -> Test {
    let pool = format!("{}-{}-next", rig.cfg.environment, rig.cfg.region);
    sqlx::query(
        "INSERT INTO pool_control (env,pool_id,region_id,writer_term,revision)
        VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(&rig.cfg.environment)
    .bind(&pool)
    .bind(&rig.cfg.region)
    .bind(&authority.writer_term)
    .bind(authority.pool_revision)
    .execute(rig.db.pool())
    .await?;
    let spec = target.request_spec(origin)?;
    let request_id = match origin {
        Origin::Manual | Origin::Release { .. } => target.plan_id.clone(),
        Origin::Automatic => Uuid::new_v4().to_string(),
    };
    sqlx::query(
        "INSERT INTO scaling_plan
        (env,pool_id,region_id,plan_id,request_id,action,target_count,status,revision,
         config_version,request_spec,summary)
         VALUES ($1,$2,$3,$4,$9,'drain',1,'draining',$5,$6,$7::text::jsonb,$8::text::jsonb)",
    )
    .bind(&rig.cfg.environment)
    .bind(&pool)
    .bind(&rig.cfg.region)
    .bind(&target.plan_id)
    .bind(authority.plan_revision)
    .bind(authority.config_version)
    .bind(spec.to_string())
    .bind(json!({"target":target}).to_string())
    .bind(request_id)
    .execute(rig.db.pool())
    .await?;
    Ok(())
}

fn executor(target: &Target, sample: &cp_autoscaler::Sample) -> Executor {
    Executor {
        token: Uuid::new_v4().to_string(),
        requests: Vec::new(),
        before_drain: None,
        cut_reply: None,
        removal: None,
        removal_reads: Default::default(),
        authority: cp_api::RunnerAuthority {
            plan_id: target.plan_id.clone(),
            writer_term: Uuid::new_v4().to_string(),
            plan_revision: 2,
            pool_revision: 1,
            config_version: 1,
            boot_seq: sample.0.boot_seq,
            stream_epoch: sample.1.stream_epoch,
            valid_until_ms: now() + 60_000,
            migration_settled: true,
            other_stops_cleared: true,
            deletion: None,
        },
    }
}

async fn expire_plan(rig: &Rig, target: &Target) -> Test {
    let result =
        sqlx::query("UPDATE scaling_plan SET expires_at=statement_timestamp() WHERE plan_id=$1")
            .bind(&target.plan_id)
            .execute(rig.db.pool())
            .await?;
    assert_eq!(result.rows_affected(), 1);
    Ok(())
}

async fn persist_stage(rig: &Rig, executor: &mut Executor, target: &Target, status: &str) -> Test {
    let result = sqlx::query(
        "UPDATE scaling_plan SET status=$1, summary=$2::text::jsonb, revision=revision+1
         WHERE plan_id=$3 AND revision=$4",
    )
    .bind(status)
    .bind(json!({"target":target}).to_string())
    .bind(&target.plan_id)
    .bind(executor.authority.plan_revision)
    .execute(rig.db.pool())
    .await?;
    assert_eq!(result.rows_affected(), 1);
    executor.authority.plan_revision += 1;
    executor.requests.clear();
    Ok(())
}
