use super::*;
use cp_api::{Boxes, HttpServer};
use cp_contracts::{
    dispatch::{RunnerRequest, runner_request::Msg},
    redis::Key,
};
use cp_database::Database;
use cp_valkey::Valkey;
use redis::AsyncCommands;
use sha2::{Digest, Sha256};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::Instant,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const KEY: &str = "native-member";

fn digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

fn route(rig: &Rig, id: &str) -> String {
    Key::Route(&rig.inventory.org, "local", id)
        .name(&rig.cfg.environment)
        .unwrap()
}

fn credential(rig: &Rig, key: &str) -> String {
    Key::Credential(&digest(key))
        .name(&rig.cfg.environment)
        .unwrap()
}

// The account tables and PostgreSQL's statement counters are session-local.
// The Box, allocation and intent tables are the real control-plane schema.
async fn primary(rig: &Rig) -> Test<Database> {
    let url = std::env::var("CP_DATABASE_URL")?;
    assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
    let db = Database::connect(
        &url,
        &cp_database::Config {
            max_connections: 1,
            ..Default::default()
        },
    )
    .await?;
    sqlx::raw_sql(
        r#"
        CREATE TEMP TABLE "user"(id text PRIMARY KEY, role text);
        CREATE TEMP TABLE organization(id uuid PRIMARY KEY, suspended bool);
        CREATE TEMP TABLE organization_user("organizationId" uuid, "userId" text);
        CREATE TEMP TABLE api_key("organizationId" uuid, "userId" text, "keyHash" text UNIQUE,
                                  permissions text[], "expiresAt" timestamp);
        INSERT INTO "user" VALUES ('caller','user'),('root','admin');
    "#,
    )
    .execute(db.pool())
    .await?;
    for org in [&rig.inventory.org, &rig.inventory.other] {
        sqlx::query("INSERT INTO organization VALUES ($1::text::uuid,false)")
            .bind(org)
            .execute(db.pool())
            .await?;
        sqlx::query("INSERT INTO organization_user VALUES ($1::text::uuid,'caller')")
            .bind(org)
            .execute(db.pool())
            .await?;
    }
    for (key, user, org, permission) in [
        (KEY, "caller", &rig.inventory.org, "write:boxes"),
        ("native-peer", "caller", &rig.inventory.org, "write:boxes"),
        ("native-reader", "caller", &rig.inventory.org, "read:images"),
        (
            "native-other",
            "caller",
            &rig.inventory.other,
            "write:boxes",
        ),
        ("native-admin", "root", &rig.inventory.other, "read:images"),
    ] {
        sqlx::query(
            r#"INSERT INTO api_key VALUES ($1::text::uuid,$2,
            encode(sha256(convert_to($3,'UTF8')),'hex'),ARRAY[$4::text],NULL)"#,
        )
        .bind(org)
        .bind(user)
        .bind(key)
        .bind(permission)
        .execute(db.pool())
        .await?;
    }
    Ok(db)
}

// A Box GET always queries the primary. Distinguish a key lookup from
// a Box-only read made with the identity supplied by the cache.
async fn lookup_counts(db: &Database) -> Test<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT coalesce(sum(calls) FILTER (WHERE statement LIKE '%FROM api_key%'), 0)::bigint,
                coalesce(sum(calls) FILTER (WHERE statement LIKE '%WITH principal%'), 0)::bigint
         FROM (SELECT statement, generic_plans + custom_plans AS calls
               FROM pg_prepared_statements WHERE statement NOT LIKE '%pg_prepared_statements%'
                 AND statement NOT LIKE 'DELETE %') plans",
    )
    .fetch_one(db.pool())
    .await?)
}

async fn queries(db: &Database) -> Test<i64> {
    let (with_key, box_only) = lookup_counts(db).await?;
    Ok(with_key + box_only)
}

async fn peer(
    rig: &Rig,
    db: &Database,
    cache: Arc<Valkey>,
    region: &str,
) -> Test<(Boxes, HttpServer)> {
    let mut cfg = rig.cfg.clone();
    cfg.region = region.into();
    let api = Boxes::new(
        cfg,
        Uuid::new_v4(),
        db.clone(),
        cache,
        rig.inventory.clone(),
        rig.commerce.clone(),
    )?;
    let http =
        HttpServer::bind_with_audit(support::LOCAL, Default::default(), api.clone(), io::sink())
            .await?;
    Ok((api, http))
}

fn command(rig: &Rig, http: &HttpServer, id: &str, key: &str) -> reqwest::RequestBuilder {
    rig.client
        .post(format!("http://{}/v1/boxes/{id}/exec", http.addr()))
        .bearer_auth(key)
        .json(&json!({"command":"pwd","sync":true,"max_output_bytes":1024}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn native_exec_on_two_apis_counts_queries_and_executions() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (a, first) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let (b, second) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let before = queries(&db).await?;
    // An explicit organisation lets the cold reader observe the route
    // generation even when best-effort Create warming missed its window.
    response(
        rig.client
            .post(format!(
                "http://{}/v1/{}/boxes/{id}/exec",
                first.addr(),
                rig.inventory.org
            ))
            .bearer_auth(KEY)
            .json(&json!({"command":"pwd","sync":true,"max_output_bytes":1024})),
        200,
    )
    .await?;
    let cold = queries(&db).await?;
    response(command(&rig, &second, &id, KEY), 200).await?;
    let warm = queries(&db).await?;
    let mut times = Vec::new();
    for i in 0..500 {
        let http = if i % 2 == 0 { &first } else { &second };
        let start = Instant::now();
        response(command(&rig, http, &id, KEY), 200).await?;
        times.push(start.elapsed().as_micros());
    }
    times.sort_unstable();
    let reads = queries(&db).await? - warm;
    let ran = rig.runtime.executions.load(Ordering::SeqCst);
    eprintln!(
        "cold={} new_pod={} steady={reads}/500 runtime={ran} p50_us={} p99_us={}",
        cold - before,
        warm - cold,
        times[249],
        times[494]
    );
    assert_eq!(ran, 502);
    assert_eq!((cold - before, warm - cold, reads), (1, 0, 0));
    first.shutdown().await?;
    second.shutdown().await?;
    a.shutdown().await;
    b.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

const HIT: [&str; 4] = ["GET:key", "HMGET:box", "HMGET:reg", "HMGET:ledger"];
const FULL_LEASE: [&str; 3] = ["HGETALL:reg", "HGETALL:heartbeat", "HGETALL:ledger"];

struct Wire {
    rig: Rig,
    id: String,
    db: Database,
    api: Boxes,
    http: HttpServer,
    cache: Arc<Valkey>,
    hold: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<Test>,
}

impl Wire {
    async fn start() -> Test<Self> {
        // Keep the heartbeat fixed during the measurement.
        let rig = ledger::controlled().await?;
        let create = response(rig.post("").json(&json!({"image":"alpine"})), 201).await?;
        let id = create["box_id"].as_str().unwrap().to_owned();
        // Any API can confirm Create after the 201. Finish that lookup and
        // the capacity report before starting the measured API.
        rig.wait_until(|| {
            let progress = rig.runner.progress();
            progress.pending_results == 0 && progress.acked_seq == 1
        })
        .await?;
        let db = primary(&rig).await?;
        let env = &rig.cfg.environment;
        let runner = &rig.inventory.runner.runner_id;
        // Keep the new API's scheduler from probing these same records when
        // a test deletes one. Exec resolves the assigned Runner by ID.
        let directory = Key::Directory(&rig.cfg.region).name(env)?;
        let removed: u64 = rig.redis.clone().srem(directory, runner).await?;
        assert_eq!(removed, 1);
        let keys = [
            credential(&rig, KEY),
            route(&rig, &id),
            Key::Registration(runner).name(env)?,
            Key::Ledger(runner).name(env)?,
            Key::Snapshot(runner).name(env)?,
            credential(&rig, "native-peer"),
        ];
        let listener = TcpListener::bind(support::LOCAL).await?;
        let url = format!("redis://{}", listener.local_addr()?);
        let hold = Arc::new(AtomicUsize::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(check_wire(listener, keys, hold.clone(), log.clone()));
        let cache = Arc::new(Valkey::connect(&url, &Default::default()).await?);
        let (api, http) = peer(&rig, &db, cache.clone(), "local").await?;
        Ok(Self {
            rig,
            id,
            db,
            api,
            http,
            cache,
            hold,
            log,
            task,
        })
    }

    fn command(&self, key: &str) -> reqwest::RequestBuilder {
        command(&self.rig, &self.http, &self.id, key)
    }

    async fn batch(&self, key: &str, reads: usize) -> Test<Vec<String>> {
        self.hold.store(reads, Ordering::SeqCst);
        response(self.command(key), 200).await?;
        Ok(self.take())
    }

    async fn warm(&self) -> Test {
        for _ in 0..2 {
            response(self.command(KEY), 200).await?;
        }
        self.take();
        assert_eq!(self.batch(KEY, HIT.len()).await?, HIT);
        Ok(())
    }

    fn take(&self) -> Vec<String> {
        assert_eq!(self.hold.load(Ordering::SeqCst), 0);
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    async fn shutdown(self) -> Test {
        self.http.shutdown().await?;
        self.api.shutdown().await;
        self.cache.close().await?;
        self.task.abort();
        self.db.close().await?;
        self.rig.shutdown().await
    }
}

// Withhold the credential GET from Envoy until the expected batch arrives.
// Dependent reads cannot pass this check even if TCP fragments a pipeline.
async fn check_wire(
    listener: TcpListener,
    keys: [String; 6],
    hold: Arc<AtomicUsize>,
    log: Arc<Mutex<Vec<String>>>,
) -> Test {
    let url = url::Url::parse(&std::env::var("CP_VALKEY_URL")?)?;
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    let (mut api, _) = listener.accept().await?;
    let mut envoy = TcpStream::connect(url.socket_addrs(|| None)?[0]).await?;
    envoy.set_nodelay(true)?;
    api.set_nodelay(true)?;
    let (mut requests, mut responses) = api.split();
    let (mut replies, mut commands) = envoy.split();
    let mut decoder = Default::default();
    let mut packet = Vec::new();
    let mut expected = 0..0;
    let mut cached = None;
    let forward = async {
        loop {
            let frame = match redis::parse_redis_value_async(&mut decoder, &mut requests).await {
                Ok(frame) => frame,
                Err(e) if e.is_connection_dropped() => return Test::Ok(()),
                Err(e) => return Err(e.into()),
            };
            let args: Vec<Vec<u8>> = redis::from_redis_value(&frame)?;
            let op = std::str::from_utf8(&args[0])?;
            // Track one logical script command. A cold-shard fallback must
            // have precisely the same script digest, keys and arguments.
            let previous: Option<Vec<Vec<u8>>> = cached.take();
            let arg = match op {
                "EVALSHA" => {
                    cached = Some(args.clone());
                    3
                }
                "EVAL" => {
                    use sha1::{Digest, Sha1};
                    let probe = previous.ok_or("unexpected script resend")?;
                    assert_eq!(probe[1], format!("{:x}", Sha1::digest(&args[1])).as_bytes());
                    assert_eq!(probe[2..], args[2..]);
                    3
                }
                _ => 1,
            };
            let key = keys
                .iter()
                .position(|k| Some(k.as_bytes()) == args.get(arg).map(Vec::as_slice));
            if let Some(index) = key
                && op != "EVAL"
            {
                let label = ["key", "box", "reg", "ledger", "heartbeat", "peer"][index];
                log.lock().unwrap().push(format!("{op}:{label}"));
            }
            if let Some(index) = expected.next() {
                assert_eq!((op, key), ("HMGET", Some(index)));
            } else if op == "GET" && matches!(key, Some(0 | 5)) {
                expected = 1..hold.swap(0, Ordering::SeqCst);
            }
            packet.extend(redis::cmd(op).arg(&args[1..]).get_packed_command());
            if expected.is_empty() {
                commands.write_all(&packet).await?;
                packet.clear();
            }
        }
    };
    tokio::select! {
        result = forward => result,
        result = tokio::io::copy(&mut replies,&mut responses) => result.map(|_|()).map_err(Into::into),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cached_session_uses_one_batch_per_request_and_none_per_frame() -> Test {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };
    let wire = Wire::start().await?;
    wire.warm().await?;
    let before = queries(&wire.db).await?;
    let count = wire.rig.runtime.executions.load(Ordering::SeqCst);
    let path = format!("{}/v1/boxes/{}", wire.http.addr(), wire.id);
    wire.hold.store(HIT.len(), Ordering::SeqCst);
    let started = response(
        wire.rig
            .client
            .post(format!("http://{path}/exec"))
            .bearer_auth(KEY)
            .json(&json!({"command":"cat"})),
        201,
    )
    .await?;
    let id = started["execution_id"].as_str().unwrap();
    assert_eq!(wire.take(), HIT);
    let mut req = format!("ws://{path}/executions/{id}/attach").into_client_request()?;
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse()?);
    wire.hold.store(HIT.len(), Ordering::SeqCst);
    let (mut ws, _) = timeout(Duration::from_secs(5), connect_async(req)).await??;
    assert_eq!(wire.take(), HIT);
    timeout(Duration::from_secs(5), async {
        for i in 0..64 {
            let bytes = vec![i, 0, 0xff];
            ws.send(Message::Binary(bytes.clone())).await?;
            let frame = ws.next().await.ok_or("disconnected")??.into_data();
            assert_eq!(frame[0], 1);
            assert_eq!(frame[1..], bytes);
        }
        assert!(wire.take().is_empty());
        assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT);
        ws.send(Message::Text(r#"{"type":"stdin_eof"}"#.into()))
            .await?;
        let exit = ws.next().await.ok_or("missing exit")??.into_text()?;
        assert_eq!(serde_json::from_str::<Value>(&exit)?["exit_code"], 7);
        assert!(ws.next().await.ok_or("missing close")??.is_close());
        Test::Ok(())
    })
    .await??;
    assert!(wire.take().is_empty());
    let url = format!("http://{path}/executions/{id}");
    wire.hold.store(HIT.len(), Ordering::SeqCst);
    let status = response(wire.rig.client.get(url).bearer_auth(KEY), 200).await?;
    assert_eq!(status["exit_code"], 7);
    assert_eq!(wire.take(), HIT);
    assert_eq!(queries(&wire.db).await?, before);
    assert_eq!(
        wire.rig.runtime.executions.load(Ordering::SeqCst),
        count + 2
    );
    wire.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn one_read_pipeline_and_lease_fallback_on_the_wire() -> Test {
    let wire = Wire::start().await?;
    let rig = &wire.rig;
    let db = &wire.db;
    let reg = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let call = || wire.command(KEY);
    let mut redis = rig.redis.clone();
    redis.del::<_, ()>(route(rig, &wire.id)).await?;
    response(call(), 200).await?;
    assert_eq!(
        wire.take(),
        [&["GET:key", "EVALSHA:key"][..], &FULL_LEASE].concat()
    );
    assert_eq!(queries(db).await?, 1);
    // No organisation was known when the first query started, so it
    // could not have observed the version of this route.
    response(call(), 200).await?;
    assert_eq!(wire.take(), [HIT.as_slice(), &["EVALSHA:box"]].concat());
    assert_eq!(queries(db).await?, 2);
    for n in 1..=500 {
        assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT, "hit {n}");
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2 + n);
    }
    eprintln!("500 hits: {HIT:?} in one batch each; full lease reads=0");
    assert_eq!(queries(db).await?, 2);
    // Bring the route inside the five-second acceptance window. Without
    // a new heartbeat even the original host lookup cannot extend it.
    let until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    redis
        .hset::<_, _, _, ()>(&reg, "route_until_ms", until + 3000)
        .await?;
    let failed = response(call(), 503).await?;
    assert_eq!(failed["code"], "upstream_unavailable");
    let fallback = wire.take();
    eprintln!("short lease: {fallback:?}");
    assert_eq!(fallback, [HIT.as_slice(), &FULL_LEASE].concat());
    assert_eq!(queries(db).await?, 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 502);
    // The same unexpired heartbeat is new to a registration whose
    // last_heartbeat lags the published sequence.
    let seq: u64 = redis.hget(&reg, "last_heartbeat").await?;
    redis
        .hset::<_, _, _, ()>(&reg, "last_heartbeat", seq - 1)
        .await?;
    response(call(), 200).await?;
    let renewed = wire.take();
    eprintln!("renewal: {renewed:?}");
    assert_eq!(
        renewed,
        [HIT.as_slice(), &FULL_LEASE, &["EVALSHA:reg"]].concat()
    );
    assert_eq!(redis.hget::<_, _, u64>(&reg, "last_heartbeat").await?, seq);
    assert_eq!(queries(db).await?, 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 503);
    // The primary can authorise the caller, but local hints cannot
    // replace the live Runner registration and ledger.
    wire.cache.close().await?;
    assert_eq!(response(call(), 503).await?["code"], "upstream_unavailable");
    assert_eq!(queries(db).await?, 3);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 503);
    wire.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn exec_refills_only_missing_records_then_hits_without_a_primary_read() -> Test {
    let wire = Wire::start().await?;
    wire.warm().await?;
    let rig = &wire.rig;
    let key = credential(rig, KEY);
    let route = route(rig, &wire.id);
    let mut redis = rig.redis.clone();
    for (evict, fills) in [
        (vec![&key], vec!["EVALSHA:key"]),
        (vec![&route], vec!["EVALSHA:box"]),
        (vec![&key, &route], vec!["EVALSHA:box", "EVALSHA:key"]),
    ] {
        for name in evict {
            assert_eq!(redis.del::<_, u64>(name).await?, 1);
        }
        let (with_key, box_only) = lookup_counts(&wire.db).await?;
        let ran = rig.runtime.executions.load(Ordering::SeqCst);
        let mut trace = wire.batch(KEY, HIT.len()).await?;
        assert_eq!(&trace[..HIT.len()], HIT);
        // Credential and route writes may complete in either order.
        trace[HIT.len()..].sort();
        assert_eq!(&trace[HIT.len()..], fills);
        assert_eq!(lookup_counts(&wire.db).await?, (with_key + 1, box_only));
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran + 1);

        assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT);
        assert_eq!(lookup_counts(&wire.db).await?, (with_key + 1, box_only));
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran + 2);
    }
    wire.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn shared_hits_learn_organisation_and_runner_hints_independently() -> Test {
    let wire = Wire::start().await?;
    let rig = &wire.rig;
    let (other, remote) = peer(rig, &wire.db, rig.cache.clone(), "local").await?;
    let get = |http: &HttpServer, key| {
        rig.client
            .get(format!("http://{}/v1/boxes/{}", http.addr(), wire.id))
            .bearer_auth(key)
    };
    for key in [KEY, "native-peer"] {
        response(get(&remote, key), 200).await?;
    }
    assert_eq!(lookup_counts(&wire.db).await?, (2, 0));
    response(command(rig, &remote, &wire.id, KEY), 200).await?;
    let (with_key, box_only) = lookup_counts(&wire.db).await?;

    // A GET with a shared credential loads the Box and remembers just
    // the organisation. The next exec can batch the first two reads.
    response(get(&wire.http, KEY), 200).await?;
    assert_eq!(wire.take(), ["GET:key"]);
    assert_eq!(lookup_counts(&wire.db).await?, (with_key, box_only + 1));
    assert_eq!(wire.batch(KEY, 2).await?, [&HIT[..2], &FULL_LEASE].concat());
    assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT);

    // The Runner hint exists, but the second credential's organisation
    // is unknown to this API until the shared credential returns.
    response(wire.command("native-peer"), 200).await?;
    assert_eq!(
        wire.take(),
        [&["GET:peer", "HMGET:box"][..], &FULL_LEASE].concat()
    );
    assert_eq!(
        wire.batch("native-peer", HIT.len()).await?,
        [&["GET:peer"][..], &HIT[1..]].concat()
    );
    assert_eq!(lookup_counts(&wire.db).await?, (with_key, box_only + 1));
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 5);
    remote.shutdown().await?;
    other.shutdown().await;
    wire.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_runner_records_require_a_full_lookup_before_dispatch() -> Test {
    let wire = Wire::start().await?;
    wire.warm().await?;
    let rig = &wire.rig;
    let runner = &rig.inventory.runner.runner_id;
    let mut redis = rig.redis.clone();
    let before = queries(&wire.db).await?;
    let fallback = [HIT.as_slice(), &FULL_LEASE].concat();
    for key in [
        Key::Registration(runner),
        Key::Ledger(runner),
        Key::Snapshot(runner),
    ] {
        let name = key.name(&rig.cfg.environment)?;
        let saved = rig.fields(key).await?;
        assert_eq!(redis.del::<_, u64>(&name).await?, 1);
        if key == Key::Snapshot(runner) {
            // A valid lease needs no heartbeat. Reset the registration to
            // require renewal from the missing sample on the next request.
            let ran = rig.runtime.executions.load(Ordering::SeqCst);
            assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT);
            assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran + 1);
            let reg = Key::Registration(runner).name(&rig.cfg.environment)?;
            let seq = saved["heartbeat_seq"].parse::<u64>()?;
            redis
                .hset_multiple::<_, _, _, ()>(
                    &reg,
                    &[("route_until_ms", 0), ("last_heartbeat", seq - 1)],
                )
                .await?;
        }
        let ran = rig.runtime.executions.load(Ordering::SeqCst);
        assert_eq!(
            response(wire.command(KEY), 503).await?["code"],
            "upstream_unavailable"
        );
        assert_eq!(wire.take(), fallback, "{key:?}");
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran);

        redis::cmd("HSET")
            .arg(&name)
            .arg(&saved)
            .query_async::<()>(&mut redis)
            .await?;
        let restored = wire.batch(KEY, HIT.len()).await?;
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran + 1);
        // Either API can renew the lease once the heartbeat is back.
        if key != Key::Snapshot(runner) {
            assert_eq!(restored, HIT);
        }
        assert_eq!(wire.batch(KEY, HIT.len()).await?, HIT);
        assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), ran + 2);
        assert_eq!(queries(&wire.db).await?, before);
    }
    wire.shutdown().await
}

struct Held {
    id: String,
    release: oneshot::Sender<()>,
    done: oneshot::Receiver<()>,
}

// Gate the RPC after it crosses the socket, before Runner admission. This
// distinguishes independent submissions from contenders for the Runner's
// non-blocking per-Box claim.
async fn gate(
    rig: &mut Rig,
    exec: bool,
) -> Test<(Arc<AtomicBool>, tokio::sync::mpsc::UnboundedReceiver<Held>)> {
    let previous = rig.server.take().unwrap();
    let addr = previous.addr();
    previous.shutdown().await?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let armed = Arc::new(AtomicBool::default());
    let active = armed.clone();
    let runner = rig.runner.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let tx = tx.clone();
            let active = active.clone();
            move |request: RunnerRequest| {
                let session = session.clone();
                let tx = tx.clone();
                let hold = match &request.msg {
                    Some(Msg::Exec(r)) if exec => Some(r.request_id.clone()),
                    Some(Msg::Submit(_)) if !exec => Some(String::new()),
                    _ => None,
                }
                .filter(|_| active.load(Ordering::SeqCst));
                async move {
                    let finish = if let Some(id) = hold {
                        let (release, wait) = oneshot::channel();
                        let (finish, done) = oneshot::channel();
                        tx.send(Held { id, release, done }).unwrap();
                        wait.await.unwrap();
                        Some(finish)
                    } else {
                        None
                    };
                    let result = session.call(request).await;
                    if let Some(finish) = finish {
                        let _ = finish.send(());
                    }
                    Ok(result)
                }
            }
        })
        .await?,
    );
    Ok((armed, rx))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn concurrent_route_misses_share_a_query_per_api_but_execute_independently() -> Test {
    let (mut rig, id) = setup().await?;
    let (armed, mut sent) = gate(&mut rig, true).await?;
    let db = primary(&rig).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let url = format!("redis://{}", listener.local_addr()?);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let key = route(&rig, &id);
    let task = tokio::spawn(queue::intercept_commands(
        listener,
        async move |args| {
            if args[0] == b"HMGET" && args[1] == key.as_bytes() {
                tx.send(())?;
            }
            Ok(())
        },
        async |_| Ok(true),
    ));
    let cache = Arc::new(Valkey::connect(&url, &Default::default()).await?);
    let (a, first) = peer(&rig, &db, cache.clone(), "local").await?;
    let (b, second) = peer(&rig, &db, cache.clone(), "local").await?;
    for http in [&first, &second] {
        response(command(&rig, http, &id, KEY), 200).await?;
    }
    while rx.try_recv().is_ok() {}
    rig.redis.clone().del::<_, ()>(route(&rig, &id)).await?;
    let before = queries(&db).await?;
    let held = db.pool().acquire().await?;
    armed.store(true, Ordering::SeqCst);
    let mut requests = Vec::new();
    for i in 0..16 {
        let http = if i % 2 == 0 { &first } else { &second };
        requests.push(tokio::spawn(response(command(&rig, http, &id, KEY), 200)));
    }
    for _ in 0..16 {
        timeout(Duration::from_secs(1), rx.recv()).await?.unwrap();
    }
    drop(held);
    let mut calls = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for _ in 0..16 {
        let rpc = timeout(Duration::from_secs(2), sent.recv()).await?.unwrap();
        assert!(ids.insert(rpc.id.clone()));
        calls.push(rpc);
    }
    assert_eq!(queries(&db).await? - before, 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
    for call in calls {
        call.release.send(()).unwrap();
        call.done.await?;
    }
    for request in requests {
        request.await??;
    }
    assert!(sent.try_recv().is_err());
    assert_eq!(queries(&db).await? - before, 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 18);
    // Also send an unpaced burst through the unmodified admission path.
    armed.store(false, Ordering::SeqCst);
    let mut burst = Vec::new();
    for i in 0..16 {
        let http = if i % 2 == 0 { &first } else { &second };
        burst.push(tokio::spawn(command(&rig, http, &id, KEY).send()));
    }
    let mut ran = 0;
    for request in burst {
        let result = request.await??;
        match result.status().as_u16() {
            200 => {
                ran += 1;
                result.bytes().await?;
            }
            409 => assert_eq!(result.json::<Value>().await?["code"], "invalid_state"),
            429 => assert_eq!(result.json::<Value>().await?["code"], "resource_exhausted"),
            code => panic!("unexpected status {code}"),
        }
    }
    assert!(ran > 0);
    eprintln!("16 concurrent misses: PG=2 RPC=16 Runtime=16; ungated hits: {ran}/16 admitted");
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 18 + ran);
    assert_eq!(queries(&db).await? - before, 2);
    first.shutdown().await?;
    second.shutdown().await?;
    a.shutdown().await;
    b.shutdown().await;
    cache.close().await?;
    task.abort();
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn get_shares_actual_permissions_and_hints_cannot_select_another_tenant() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let (west, remote) = peer(&rig, &db, rig.cache.clone(), "west").await?;
    let get = |key| {
        rig.client
            .get(format!("http://{}/v1/boxes/{id}", http.addr()))
            .bearer_auth(key)
    };
    let run = |key| command(&rig, &http, &id, key);
    let scoped = |org: &str, key: &str| {
        rig.client
            .post(format!("http://{}/v1/{org}/boxes/{id}/exec", http.addr()))
            .bearer_auth(key)
            .json(&json!({"sync":true,"command":"pwd"}))
    };
    let mut redis = rig.redis.clone();
    response(get("native-reader"), 200).await?;
    let before = queries(&db).await?;
    response(run("native-reader"), 403).await?;
    assert_eq!(queries(&db).await?, before);
    response(get(KEY), 200).await?;
    response(run(KEY), 200).await?;
    let before = queries(&db).await?;
    response(run(KEY), 200).await?;
    assert_eq!(queries(&db).await?, before);
    response(scoped(&rig.inventory.other, KEY), 403).await?;
    response(run("native-other"), 404).await?;
    response(command(&rig, &remote, &id, KEY), 404).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
    response(scoped(&rig.inventory.org, "native-admin"), 200).await?;
    assert_eq!(queries(&db).await? - before, 4);
    // Keep a local hint for the first tenant while changing the key's home.
    sqlx::query(r#"UPDATE api_key SET "organizationId"=$1::text::uuid WHERE "keyHash"=$2"#)
        .bind(&rig.inventory.other)
        .bind(digest(KEY))
        .execute(db.pool())
        .await?;
    api.invalidate_api_key(&digest(KEY)).await?;
    response(command(&rig, &remote, &id, KEY), 404).await?;
    response(run(KEY), 404).await?;
    // A previous-format record must not grant write access or select a tenant.
    let name = credential(&rig, KEY);
    let old = json!({"key":name,"expires":chrono::Utc::now().timestamp_millis()+20000,
        "value":{"caller_id":"caller","org_id":rig.inventory.org,"permissions":{"write":true,"delete":true}}});
    redis.set::<_, _, ()>(&name, old.to_string()).await?;
    let before = queries(&db).await?;
    response(run(KEY), 404).await?;
    assert_eq!(queries(&db).await? - before, 1);
    sqlx::query("UPDATE organization SET suspended=true")
        .execute(db.pool())
        .await?;
    west.invalidate_api_key(&digest(KEY)).await?;
    response(run(KEY), 403).await?;
    response(scoped(&rig.inventory.org, "native-admin"), 403).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    http.shutdown().await?;
    remote.shutdown().await?;
    api.shutdown().await;
    west.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

async fn delay_fill(
    listener: TcpListener,
    key: String,
    hit: oneshot::Sender<()>,
    ready: oneshot::Receiver<()>,
) -> Test {
    let mut barrier = Some((hit, ready));
    queue::intercept_commands(
        listener,
        async move |args| {
            if args[0] == b"EVALSHA"
                && args[3] == key.as_bytes()
                && let Some((hit, ready)) = barrier.take()
            {
                let _ = hit.send(());
                ready.await?;
            }
            Ok(())
        },
        async |_| Ok(true),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn revocation_on_a_peer_fences_the_late_credential_fill() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (hit, paused) = oneshot::channel();
    let (resume, ready) = oneshot::channel();
    let task = tokio::spawn(delay_fill(listener, credential(&rig, KEY), hit, ready));
    let cache = Arc::new(Valkey::connect(&proxy, &Default::default()).await?);
    let (api, http) = peer(&rig, &db, cache.clone(), "local").await?;
    let (other, remote) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let first = tokio::spawn(response(command(&rig, &http, &id, KEY), 200));
    timeout(Duration::from_secs(3), paused).await??;
    sqlx::query("DELETE FROM organization_user")
        .execute(db.pool())
        .await?;
    other.invalidate_api_key(&digest(KEY)).await?;
    let name = credential(&rig, KEY);
    let mut redis = rig.redis.clone();
    let marker: String = redis.get(&name).await?;
    response(command(&rig, &remote, &id, KEY), 403).await?;
    resume.send(()).unwrap();
    first.await??;
    assert_eq!(redis.get::<_, String>(&name).await?, marker);
    response(command(&rig, &http, &id, KEY), 403).await?;
    response(command(&rig, &remote, &id, KEY), 403).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    http.shutdown().await?;
    remote.shutdown().await?;
    api.shutdown().await;
    other.shutdown().await;
    cache.close().await?;
    task.abort();
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy; observes the 120 second deadline"]
async fn lost_revocation_and_extended_redis_ttls_cannot_extend_access() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let call = || command(&rig, &http, &id, KEY);
    let now = || chrono::Utc::now().timestamp_millis() as u64;
    let started = now();
    response(call(), 200).await?;
    response(call(), 200).await?;
    let finished = now();
    let mut redis = rig.redis.clone();
    let cred = credential(&rig, KEY);
    let key = route(&rig, &id);
    // fill.lua uses absolute API deadlines. Check them before waiting for
    // the shard clocks to catch up to the end of the requests.
    let stored: String = redis.get(&cred).await?;
    let end = serde_json::from_str::<Value>(&stored)?["expires"]
        .as_u64()
        .unwrap();
    assert!((started + 120_000..=finished + 120_000).contains(&end));
    let physical: u64 = redis::cmd("EVAL")
        .arg(
            "local t = redis.call('TIME')
             return t[1] * 1000 + math.floor(t[2] / 1000) + redis.call('PTTL', KEYS[1])",
        )
        .arg(1)
        .arg(&cred)
        .query_async(&mut redis)
        .await?;
    assert_eq!(physical, end);
    let route_end: u64 = redis.hget(&key, "expires_ms").await?;
    assert!((1..=10_000).contains(&route_end.saturating_sub(finished)));
    timeout(Duration::from_secs(1), async {
        queue::wait_for_shard_deadline(&mut redis, &cred, finished).await?;
        queue::wait_for_shard_deadline(&mut redis, &key, finished).await
    })
    .await??;
    let ttl: u64 = redis.pttl(&cred).await?;
    let short: u64 = redis.pttl(&key).await?;
    assert!(
        (115_000..=120_000).contains(&ttl) && (1..=10000).contains(&short),
        "credential TTL {ttl} ms, route TTL {short} ms"
    );
    // Model proxy delay or stale data restored after failover. Leave
    // the original values intact, with a longer physical Redis lifetime.
    redis.pexpire::<_, ()>(&cred, 180_000).await?;
    redis.pexpire::<_, ()>(&key, 60000).await?;
    let before = queries(&db).await?;
    // The shard may run ahead of the API. Its original PTTL alone does
    // not guarantee that the embedded route deadline has elapsed locally.
    let wait = short.max(route_end.saturating_sub(now()));
    tokio::time::sleep(Duration::from_millis(wait + 50)).await;
    response(call(), 200).await?;
    assert_eq!(queries(&db).await? - before, 1);
    // A Box refill may not reset the credential's original deadline.
    assert!(redis.get::<_, String>(&cred).await? == stored);
    sqlx::query(r#"DELETE FROM api_key WHERE "keyHash"=$1"#)
        .bind(digest(KEY))
        .execute(db.pool())
        .await?;
    response(call(), 200).await?;
    let remaining = end.saturating_sub(now());
    assert!(remaining <= ttl - short + 100);
    // A second member key refreshes the route before the original key
    // expires. A Box miss at the deadline could otherwise hide stale auth.
    tokio::time::sleep(Duration::from_millis(remaining.saturating_sub(5000))).await;
    for _ in 0..2 {
        response(command(&rig, &http, &id, "native-peer"), 200).await?;
    }
    let before = queries(&db).await?;
    response(call(), 200).await?;
    assert_eq!(queries(&db).await?, before);
    let remaining = end.saturating_sub(now());
    tokio::time::sleep(Duration::from_millis(remaining + 50)).await;
    assert_eq!(redis.get::<_, String>(&cred).await?, stored);
    assert!(redis.hget::<_, _, u64>(&key, "expires_ms").await? > now());
    response(call(), 401).await?;
    assert_eq!(queries(&db).await?, before + 1);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 7);
    http.shutdown().await?;
    api.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

async fn invalidated(rig: &Rig, key: &str) -> Test {
    let mut redis = rig.redis.clone();
    timeout(Duration::from_secs(2), async {
        loop {
            let fields: cp_contracts::redis::Fields = redis.hgetall(key).await?;
            if fields.contains_key("generation") && !fields.contains_key("runner_id") {
                return Test::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn committed_stop_fences_the_route_and_runner_rejects_restored_old_runs() -> Test {
    let (mut rig, id) = setup().await?;
    let (armed, mut sent) = gate(&mut rig, false).await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let (other, remote) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let call = || command(&rig, &remote, &id, KEY);
    let change = |verb| {
        rig.client
            .post(format!("http://{}/v1/boxes/{id}/{verb}", http.addr()))
            .bearer_auth("owner")
    };
    response(call(), 200).await?;
    response(call(), 200).await?;
    let key = route(&rig, &id);
    let mut redis = rig.redis.clone();
    let old: cp_contracts::redis::Fields = redis.hgetall(&key).await?;
    assert_eq!(old["run_epoch"], "1");
    armed.store(true, Ordering::SeqCst);
    let stopping = tokio::spawn(response(change("stop"), 200));
    let submit = timeout(Duration::from_secs(3), sent.recv()).await?.unwrap();
    armed.store(false, Ordering::SeqCst);
    invalidated(&rig, &key).await?;
    let pending = response(call(), 409).await?;
    assert_eq!(pending["boxId"], id);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
    // Simulate a lost notification while the original Stop has not yet
    // reached the Runner, then restore exactly the same record after Stop.
    redis::cmd("HSET")
        .arg(&key)
        .arg(&old)
        .query_async::<()>(&mut redis)
        .await?;
    assert_eq!(response(call(), 200).await?["stdout"], "1:3");
    submit.release.send(()).unwrap();
    stopping.await??;
    invalidated(&rig, &key).await?;
    redis::cmd("HSET")
        .arg(&key)
        .arg(&old)
        .query_async::<()>(&mut redis)
        .await?;
    response(call(), 409).await?;
    response(change("start"), 200).await?;
    invalidated(&rig, &key).await?;
    redis::cmd("HSET")
        .arg(&key)
        .arg(&old)
        .query_async::<()>(&mut redis)
        .await?;
    response(call(), 409).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    redis.del::<_, ()>(&key).await?;
    assert_eq!(response(call(), 200).await?["stdout"], "2:4");
    assert_eq!(response(call(), 200).await?["stdout"], "2:5");
    let delete = rig
        .client
        .delete(format!("http://{}/v1/boxes/{id}?force=true", http.addr()))
        .bearer_auth("owner");
    response(delete, 204).await?;
    invalidated(&rig, &key).await?;
    response(call(), 404).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 5);
    http.shutdown().await?;
    remote.shutdown().await?;
    api.shutdown().await;
    other.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn delayed_box_fill_cannot_replace_a_new_generation_after_stop() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let listener = TcpListener::bind(support::LOCAL).await?;
    let proxy = format!("redis://{}", listener.local_addr()?);
    let (hit, paused) = oneshot::channel();
    let (resume, ready) = oneshot::channel();
    let name = route(&rig, &id);
    let task = tokio::spawn(delay_fill(listener, name.clone(), hit, ready));
    let cache = Arc::new(Valkey::connect(&proxy, &Default::default()).await?);
    let (api, http) = peer(&rig, &db, cache.clone(), "local").await?;
    let run = || command(&rig, &http, &id, KEY);
    response(run(), 200).await?;
    rig.redis.clone().del::<_, ()>(&name).await?;
    let late = tokio::spawn(response(run(), 409));
    timeout(Duration::from_secs(3), paused).await??;
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    invalidated(&rig, &name).await?;
    resume.send(()).unwrap();
    late.await??;
    invalidated(&rig, &name).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 1);
    http.shutdown().await?;
    api.shutdown().await;
    cache.close().await?;
    task.abort();
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn runner_restart_and_keyed_replay_do_not_reuse_process_or_authority() -> Test {
    let (mut rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    response(command(&rig, &http, &id, KEY), 200).await?;
    response(command(&rig, &http, &id, KEY), 200).await?;
    let before = queries(&db).await?;
    let old = rig.runner.process_id().to_owned();
    let listener = rig.server.take().unwrap();
    let addr = listener.addr();
    listener.shutdown().await?;
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    assert_ne!(old, rig.runner.process_id());
    let runner = rig.runner.clone();
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            move |request| {
                let session = session.clone();
                async move { Ok(session.call(request).await) }
            }
        })
        .await?,
    );
    let reg = Key::Registration(&rig.inventory.runner.runner_id);
    timeout(Duration::from_secs(4), async {
        loop {
            let fields = rig.fields(reg).await?;
            if fields["runner_process_id"] == rig.runner.process_id()
                && fields["route_until_ms"] != "0"
            {
                return Test::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(
        response(command(&rig, &http, &id, KEY), 200).await?["stdout"],
        "1:3"
    );
    assert_eq!(queries(&db).await?, before);
    let key = Uuid::new_v4().to_string();
    let replay = || command(&rig, &http, &id, KEY).header("Idempotency-Key", &key);
    let body = response(replay(), 200).await?;
    assert_eq!(response(replay(), 200).await?, body);
    sqlx::query("UPDATE api_key SET permissions=ARRAY['read:images']")
        .execute(db.pool())
        .await?;
    response(replay(), 403).await?;
    assert_eq!(queries(&db).await? - before, 3);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 4);
    http.shutdown().await?;
    api.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn names_shaped_like_ids_are_resolved_again_after_reuse() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let (other, remote) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let name = "abcdef123456";
    sqlx::query("UPDATE box_lifecycle SET name=$1 WHERE box_id=$2")
        .bind(name)
        .bind(&id)
        .execute(db.pool())
        .await?;
    let call = || command(&rig, &http, name, KEY);
    let key = Uuid::new_v4().to_string();
    let saved = response(call().header("Idempotency-Key", &key), 200).await?;
    let replay = || command(&rig, &remote, name, KEY).header("Idempotency-Key", &key);
    let before = queries(&db).await?;
    for _ in 0..2 {
        response(call(), 200).await?;
    }
    assert_eq!(queries(&db).await? - before, 2);
    assert!(
        !rig.redis
            .clone()
            .exists::<_, bool>(route(&rig, name))
            .await?
    );
    let create = |name: &str| rig.post("").json(&json!({"image":"alpine","name":name}));
    let next = response(create(name), 201).await?;
    assert_ne!(next["box_id"], id);
    response(call(), 409).await?;
    assert_eq!(response(replay(), 200).await?, saved);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    invalidated(&rig, &route(&rig, &id)).await?;
    response(create(&id), 201).await?;
    response(command(&rig, &remote, &id, KEY), 404).await?;
    assert_eq!(response(replay(), 200).await?, saved);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    response(call(), 200).await?;
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 4);
    http.shutdown().await?;
    remote.shutdown().await?;
    api.shutdown().await;
    other.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_warm_disconnect_does_not_resubmit_and_a_wake_rechecks_the_key() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let call = || command(&rig, &http, &id, KEY);
    response(call(), 200).await?;
    response(call(), 200).await?;
    let before = queries(&db).await?;
    rig.runtime.blocked.send_replace(true);
    let mut socket = TcpStream::connect(http.addr()).await?;
    let body = r#"{"command":"pwd","sync":true}"#;
    socket.write_all(format!(
        "POST /v1/boxes/{id}/exec HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ).as_bytes()).await?;
    rig.wait_until(|| rig.runtime.executions.load(Ordering::SeqCst) == 3)
        .await?;
    drop(socket);
    rig.runtime.blocked.send_replace(false);
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    invalidated(&rig, &route(&rig, &id)).await?;
    assert_eq!(queries(&db).await?, before);
    allow_wake(&rig, &id).await?;
    rig.runtime.blocked.send_replace(true);
    let wake = tokio::spawn(response(call(), 403));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::SeqCst) == 2)
        .await?;
    // Leave the positive credential cached on purpose. After Start, the
    // original request must revalidate the key against the primary.
    sqlx::query("UPDATE api_key SET permissions=ARRAY['read:images']")
        .execute(db.pool())
        .await?;
    rig.runtime.blocked.send_replace(false);
    assert_eq!(wake.await??["code"], "permission_denied");
    assert_eq!(queries(&db).await? - before, 2);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 3);
    http.shutdown().await?;
    api.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_billing_proof_bad_ledger_and_unavailable_primary_fail_closed() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    let call = || command(&rig, &http, &id, KEY);
    response(call(), 200).await?;
    response(call(), 200).await?;
    let mut redis = rig.redis.clone();
    let key = route(&rig, &id);
    let before = queries(&db).await?;
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch+1 WHERE box_id=$1")
        .bind(&id)
        .execute(db.pool())
        .await?;
    redis.hset::<_, _, _, ()>(&key, "usage_epoch", 0).await?;
    assert_eq!(response(call(), 409).await?["code"], "invalid_state");
    assert_eq!(redis.hget::<_, _, u64>(&key, "usage_epoch").await?, 0);
    sqlx::query("UPDATE box_lifecycle SET usage_epoch=run_epoch WHERE box_id=$1")
        .bind(&id)
        .execute(db.pool())
        .await?;
    response(call(), 200).await?;
    assert_eq!(queries(&db).await? - before, 2);
    let ledger = Key::Ledger(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let epoch = rig.cfg.ledger_epoch;
    redis
        .hset::<_, _, _, ()>(&ledger, "ledger_epoch", epoch + 1)
        .await?;
    assert_eq!(response(call(), 503).await?["code"], "upstream_unavailable");
    redis
        .hset::<_, _, _, ()>(&ledger, "ledger_epoch", epoch)
        .await?;
    assert_eq!(queries(&db).await? - before, 2);
    db.close().await?;
    response(call(), 200).await?;
    redis.del::<_, ()>(&key).await?;
    assert_eq!(response(call(), 503).await?["code"], "database_error");
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 4);
    http.shutdown().await?;
    api.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_shared_hit_still_checks_the_receiving_apis_balance_view() -> Test {
    let (rig, id) = setup().await?;
    let db = primary(&rig).await?;
    let (api, http) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    for _ in 0..2 {
        response(command(&rig, &http, &id, KEY), 200).await?;
    }
    let before = queries(&db).await?;
    let set = |blocked| {
        sqlx::query(
        "UPDATE commerce_task SET generation=generation+1, negative_orgs=CASE WHEN $1
         THEN array_append(negative_orgs,$2) ELSE array_remove(negative_orgs,$2) END WHERE task='balances'"
    ).bind(blocked).bind(&rig.inventory.org).execute(db.pool())
    };
    set(true).await?;
    let (other, remote) = peer(&rig, &db, rig.cache.clone(), "local").await?;
    for _ in 0..2 {
        let denied = response(command(&rig, &remote, &id, KEY), 403).await?;
        assert_eq!(denied["code"], "insufficient_balance");
    }
    set(false).await?;
    assert_eq!(queries(&db).await?, before);
    assert_eq!(rig.runtime.executions.load(Ordering::SeqCst), 2);
    http.shutdown().await?;
    remote.shutdown().await?;
    api.shutdown().await;
    other.shutdown().await;
    db.close().await?;
    rig.shutdown().await
}
