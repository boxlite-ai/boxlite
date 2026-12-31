use super::*;
use crate::recorder::{Server, reply};
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    scheduling::{CreateOperation, operation_id},
    types::Resources,
};
use cp_valkey::Effect;
use reqwest::RequestBuilder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;
use tokio::time::{Duration as Wait, Instant, sleep, sleep_until, timeout};

pub(in crate::service) struct Schema {
    url: String,
    name: String,
    pub org: String,
    pub writer: String,
}

impl Schema {
    pub async fn cleanup(self) -> Test {
        let db = Database::connect(&self.url, &Default::default()).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.name
        )))
        .execute(db.pool())
        .await?;
        db.close().await?;
        Ok(())
    }
}

// Mirror the four account tables in apps/api/src/migrations, including the
// post-deploy permission labels. Use PostgreSQL's built-in v4 UUID generator
// so each test stays inside its own schema without installing extensions.
const ACCOUNT_SCHEMA: &str = r#"
    CREATE TYPE user_role_enum AS ENUM ('admin','user');
    CREATE TYPE organization_user_role_enum AS ENUM ('owner','member');
    CREATE TYPE api_key_permissions_enum AS ENUM (
        'write:registries','delete:registries','write:templates','delete:templates',
        'write:boxes','delete:boxes','read:volumes','write:volumes','delete:volumes',
        'read:audit_logs','read:images','delete:images','read:registries','write:images',
        'read:members','write:members','read:apps','write:apps','delete:apps',
        'write:secrets','read:secrets','write:webhooks'
    );
    CREATE TABLE "user" (
        id varchar PRIMARY KEY, name varchar NOT NULL, email varchar NOT NULL DEFAULT '',
        "emailVerified" boolean NOT NULL DEFAULT false, "keyPair" text, "publicKeys" text NOT NULL,
        role user_role_enum NOT NULL DEFAULT 'user', "createdAt" timestamptz NOT NULL DEFAULT now()
    );
    CREATE TABLE organization (
        id uuid PRIMARY KEY DEFAULT gen_random_uuid(), name varchar NOT NULL, "createdBy" varchar NOT NULL,
        "telemetryEnabled" boolean NOT NULL DEFAULT true, "defaultRegionId" varchar,
        max_cpu_per_box int NOT NULL DEFAULT 4, max_memory_per_box int NOT NULL DEFAULT 8,
        max_disk_per_box int NOT NULL DEFAULT 10, authenticated_rate_limit int,
        box_create_rate_limit int, box_lifecycle_rate_limit int, authenticated_rate_limit_ttl_seconds int,
        box_create_rate_limit_ttl_seconds int, box_lifecycle_rate_limit_ttl_seconds int,
        suspended boolean NOT NULL DEFAULT false, "suspendedAt" timestamptz, "suspensionReason" varchar,
        "suspensionCleanupGracePeriodHours" int NOT NULL DEFAULT 24, "suspendedUntil" timestamptz,
        template_deactivation_timeout_minutes int NOT NULL DEFAULT 20160,
        "boxLimitedNetworkEgress" boolean NOT NULL DEFAULT false,
        "createdAt" timestamptz NOT NULL DEFAULT now(), "updatedAt" timestamptz NOT NULL DEFAULT now(),
        "experimentalConfig" jsonb, image_count_limit int NOT NULL DEFAULT 20,
        domain_count_limit int NOT NULL DEFAULT 1, onboarding jsonb,
        "nestedVirtualizationEnabled" boolean NOT NULL DEFAULT false, "cancellationFeedback" jsonb,
        app_hosting_permissions text[] NOT NULL DEFAULT '{}'
            CHECK (app_hosting_permissions <@ ARRAY['read:apps','write:apps','delete:apps']),
        "referredByOrganizationId" uuid
    );
    CREATE INDEX organization_referred_by_organization_idx ON organization ("referredByOrganizationId")
        WHERE "referredByOrganizationId" IS NOT NULL;
    CREATE TABLE organization_user (
        "organizationId" uuid REFERENCES organization(id) ON DELETE CASCADE, "userId" varchar,
        role organization_user_role_enum NOT NULL DEFAULT 'member',
        "isDefaultForUser" boolean NOT NULL DEFAULT false,
        "createdAt" timestamptz NOT NULL DEFAULT now(), "updatedAt" timestamptz NOT NULL DEFAULT now(),
        PRIMARY KEY ("organizationId","userId")
    );
    CREATE UNIQUE INDEX organization_user_default_user_unique ON organization_user ("userId")
        WHERE "isDefaultForUser";
    CREATE TABLE api_key (
        "organizationId" uuid, "userId" varchar, name varchar,
        "keyHash" varchar UNIQUE NOT NULL DEFAULT '', "keyPrefix" varchar NOT NULL DEFAULT '',
        "keySuffix" varchar NOT NULL DEFAULT '', permissions api_key_permissions_enum[] NOT NULL,
        "createdAt" timestamp NOT NULL, "lastUsedAt" timestamp, "expiresAt" timestamp,
        PRIMARY KEY ("organizationId","userId",name)
    );
    CREATE INDEX api_key_org_user_idx ON api_key ("organizationId","userId");
"#;

// Every connection in the service pool must see the same isolated primary.
pub(in crate::service) async fn isolated_schema(cfg: &mut Config) -> Test<Schema> {
    let mut url = url::Url::parse(&cfg.db)?;
    assert_eq!(url.scheme(), "postgres");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.port().is_some() && url.query().is_none());
    let name = format!("accounts_{}", Uuid::new_v4().simple());
    url.query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={name}"));
    cfg.db = url.to_string();
    let db = Database::connect(&cfg.db, &Default::default()).await?;
    // Schema names are generated locally from UUIDs.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {name}")))
        .execute(db.pool())
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_schema()")
            .fetch_one(db.pool())
            .await?,
        name
    );
    // Run only the repository migrations selected by the test fixture.
    for path in crate::store::accounts::tests::candidate_migrations()? {
        sqlx::raw_sql(sqlx::AssertSqlSafe(fs::read_to_string(path)?))
            .execute(db.pool())
            .await?;
    }
    sqlx::raw_sql(ACCOUNT_SCHEMA).execute(db.pool()).await?;
    sqlx::query(r#"INSERT INTO "user"(id,name,"publicKeys") VALUES ('member','Member','[]')"#)
        .execute(db.pool())
        .await?;
    let org = Uuid::new_v4().to_string();
    let writer = Uuid::new_v4().to_string();
    sqlx::query(
        r#"INSERT INTO organization(id,name,"createdBy",max_cpu_per_box,max_memory_per_box,max_disk_per_box)
           VALUES ($1::text::uuid,'Primary','member',1,6,12)"#,
    )
    .bind(&org)
    .execute(db.pool())
    .await?;
    sqlx::query(
        r#"INSERT INTO organization_user("organizationId","userId") VALUES ($1::text::uuid,'member')"#,
    )
    .bind(&org)
    .execute(db.pool())
    .await?;
    account(db.pool(), &writer, &org, "member", "{write:boxes}", None).await?;
    db.close().await?;
    Ok(Schema {
        url: cfg.db.clone(),
        name,
        org,
        writer,
    })
}

async fn account(
    db: &sqlx::PgPool,
    token: &str,
    org: &str,
    user: &str,
    grants: &str,
    ttl_ms: Option<i32>,
) -> Test {
    // Use the earlier clock for this fixture. With a database in a VM,
    // now() on the primary can be ahead of the API that checks the TTL.
    sqlx::query(
        r#"WITH stamp AS (
               SELECT least(now() AT TIME ZONE 'UTC',
                            timestamp 'epoch' + $6::bigint * interval '1 millisecond') AS issued
           )
           INSERT INTO api_key("organizationId","userId",name,"keyHash",permissions,"createdAt","expiresAt")
           SELECT $1::text::uuid,$2,gen_random_uuid()::text,
           encode(sha256(convert_to($3,'UTF8')),'hex'),$4::text::api_key_permissions_enum[],
           issued, issued + $5::int * interval '1 millisecond' FROM stamp"#,
    )
    .bind(org)
    .bind(user)
    .bind(token)
    .bind(grants)
    .bind(ttl_ms)
    .bind(i64::try_from(crate::now())?)
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::service) async fn expect_error(
    request: RequestBuilder,
    status: u16,
    code: &str,
) -> Test {
    let response = request.send().await?;
    let actual = response.status();
    let body = response.json::<Value>().await?;
    assert_eq!(actual, status, "{body}");
    assert_eq!(body["code"], code);
    Ok(())
}

async fn read<T: redis::FromRedisValue>(cache: &Valkey, cmd: &mut redis::Cmd) -> Test<T> {
    let rows = cache.pipeline(vec![cmd.clone()], Effect::Read).await?;
    Ok(redis::from_redis_value(&rows[0])?)
}

async fn ttl(cache: &Valkey, key: &str) -> Test<i64> {
    read(cache, redis::cmd("PTTL").arg(key)).await
}

// Sample the clock and physical expiry on the shard that owns this entry.
async fn cache_time_and_ttl(cache: &Valkey, key: &str) -> Test<(u64, i64)> {
    let sample = cache
        .eval(
            "local t = redis.call('TIME')
             return {t[1] * 1000 + math.floor(t[2] / 1000), redis.call('PTTL', KEYS[1])}",
            &[key],
            &[],
        )
        .await?;
    Ok(redis::from_redis_value(&sample)?)
}

fn credential_key(env: &str, bearer: &str) -> Test<String> {
    let digest = format!("{:x}", Sha256::digest(bearer.as_bytes()));
    Ok(Key::Credential(&digest).name(env)?)
}

struct Deadline {
    embedded: u64,
    physical: u64,
}

impl Deadline {
    // PTTL describes the shard clock. Wait until the API has also crossed
    // the original embedded deadline before testing revocation.
    fn elapsed_at(&self, ttl: i64) -> Instant {
        let remaining = self.embedded.saturating_sub(crate::now());
        Instant::now() + Wait::from_millis(remaining.max(ttl as u64) + 25)
    }
}

async fn deadline(cache: &Valkey, key: &str, max_ms: u64) -> Test<Deadline> {
    let bytes: Vec<u8> = read(cache, redis::cmd("GET").arg(key)).await?;
    let expiry = serde_json::from_slice::<Value>(&bytes)?["expires"]
        .as_u64()
        .unwrap();
    assert!((1..=max_ms).contains(&expiry.saturating_sub(crate::now())));
    let (now, remaining) = cache_time_and_ttl(cache, key).await?;
    assert!((1..=max_ms as i64).contains(&remaining));
    // Compare the embedded deadline on the API clock and physical expiry
    // on the shard clock. A cache entry can outlive its usable value.
    Ok(Deadline {
        embedded: expiry,
        physical: now + remaining as u64,
    })
}

async fn check_expired(cache: &Valkey, key: &str, expiry: Deadline) -> Test {
    let (now, remaining) = cache_time_and_ttl(cache, key).await?;
    assert!(crate::now() >= expiry.embedded);
    assert!(now >= expiry.physical);
    assert_eq!(remaining, -2);
    Ok(())
}

// For a new credential without a key expiry, fill.lua derives PX from the
// API's absolute deadline and the shard clock. Verify that deadline before
// comparing relative TTLs on a shard that may still be behind the API.
async fn check_credential_fill(cache: &Valkey, key: &str, start: u64, end: u64) -> Test {
    let (shard, remaining) = cache_time_and_ttl(cache, key).await?;
    assert!(remaining > 0);
    let expires = shard + remaining as u64;
    assert!((start + 120_000..=end + 120_000).contains(&expires));
    if shard < end {
        timeout(Wait::from_secs(1), sleep(Wait::from_millis(end - shard))).await?;
    }
    let entry = deadline(cache, key, 120_000).await?;
    assert_eq!(entry.embedded, expires);
    Ok(())
}

struct Queue {
    id: String,
    operation: String,
    limit: String,
    quota: String,
    index: String,
}

impl Queue {
    fn new(env: &str, org: &str, caller: &str, key: &str, pod: &str) -> Test<Self> {
        let id = operation_id(org, caller, Some(key))?;
        let slice = format!("{:02}", u8::from_str_radix(&id[..1], 16)?);
        Ok(Self {
            operation: Key::Operation(&slice, &id).name(env)?,
            limit: Key::QueueLimit(&slice, org).name(env)?,
            quota: Key::Quota(&slice, org).name(env)?,
            index: Key::Queue(&slice, pod).name(env)?,
            id,
        })
    }

    async fn check_absent(&self, cache: &Valkey) -> Test {
        for key in [&self.operation, &self.limit, &self.quota, &self.index] {
            assert_eq!(
                ttl(cache, key).await?,
                -2,
                "unexpected admission state for {key}"
            );
        }
        Ok(())
    }

    async fn count(&self, cache: &Valkey) -> Test<u64> {
        read(
            cache,
            redis::cmd("HGET").arg(&self.limit).arg("queued_count"),
        )
        .await
    }

    async fn check_waiter(
        &self,
        cache: &Valkey,
        request: RequestBuilder,
        pod: &str,
    ) -> Test<Resources> {
        let grant = redis::cmd("HSET")
            .arg(&self.limit)
            .arg("limit_version")
            .arg(1)
            .arg("queue_granted")
            .arg(1)
            .arg("queued_count")
            .arg(0)
            .clone();
        cache.pipeline(vec![grant], Effect::Write).await?[0]
            .clone()
            .extract_error()?;
        let observe = async {
            while self.count(cache).await? == 0 {
                sleep(Wait::from_millis(10)).await;
            }
            let row: Fields = read(cache, redis::cmd("HGETALL").arg(&self.operation)).await?;
            let op = CreateOperation::read(&row)?;
            assert_eq!(op.operation_id, self.id);
            assert!(op.waiting(pod, crate::now()));
            assert_eq!(op.attempt_no, 0);
            assert!(op.hold_id.is_none() && op.quota_hold_id.is_none());
            let queued: Vec<String> =
                read(cache, redis::cmd("ZRANGE").arg(&self.index).arg(0).arg(-1)).await?;
            assert_eq!(queued, [self.id.as_str()]);
            assert_eq!(self.count(cache).await?, 1);
            let held: u64 = read(cache, redis::cmd("HGET").arg(&self.quota).arg("held")).await?;
            assert_eq!(held, 0);
            Test::Ok(op.requested)
        };
        // With no Runner, queue expiry must release just this Pod's waiter.
        let (response, observed) = tokio::join!(
            expect_error(request.timeout(Wait::from_secs(7)), 503, "no_capacity"),
            timeout(Wait::from_secs(3), observe)
        );
        response?;
        let requested = observed??;
        assert_eq!(self.count(cache).await?, 0);
        let depth: u64 = read(cache, redis::cmd("ZCARD").arg(&self.index)).await?;
        assert_eq!(depth, 0);
        let row: Fields = read(cache, redis::cmd("HGETALL").arg(&self.operation)).await?;
        let ended = CreateOperation::read(&row)?;
        assert_eq!(ended.phase, "done");
        assert!(ended.pod_uid.is_none() && ended.quota_hold_id.is_none());
        Ok(requested)
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn account_reader_requires_key_and_limit_column_access() -> Test {
    use futures::FutureExt;
    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let mut cfg = local(dir.path())?;
    let schema = isolated_schema(&mut cfg).await?;
    let owner = Database::connect(&schema.url, &Default::default()).await?;
    let name = &schema.name;
    // Both identifiers come from the local UUID of the isolated schema.
    let role = format!("reader_{name}");
    let mut url = url::Url::parse(&schema.url)?;
    assert_eq!(url.path(), "/cp");
    url.query_pairs_mut().append_pair("options[role]", &role);
    cfg.db = url.to_string();
    let env = Uuid::new_v4().simple().to_string();
    cfg.pool.env = env.clone();
    cfg.settings.environment = env.clone();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"CREATE ROLE {role} NOLOGIN;
           GRANT USAGE ON SCHEMA {name} TO {role};
           GRANT SELECT (id,role) ON {name}."user" TO {role};
           GRANT SELECT ("organizationId","userId") ON {name}.organization_user TO {role};
           GRANT SELECT (id, suspended, max_cpu_per_box, max_memory_per_box)
             ON {name}.organization TO {role};"#
    )))
    .execute(owner.pool())
    .await?;
    // Remove the isolated grants and role even when an assertion fails.
    let result = std::panic::AssertUnwindSafe(async {
        let clients = Clients::connect(&cfg).await?;
        let scope: (String, String) = sqlx::query_as("SELECT current_user, current_schema()")
            .fetch_one(clients.db.pool())
            .await?;
        assert_eq!(scope, (role.clone(), name.clone()));
        let accounts = Accounts::new(
            clients.db.clone(),
            crate::store::Cache::new(
                clients.cache.clone(),
                env.clone(),
                cfg.pool.region.clone(),
                cfg.settings.ledger_epoch,
            )?,
        );
        let (boxes, ingress) = cfg.boxes(&clients)?;
        let servers = Listeners::bind(&boxes, ingress).await?;
        let http = ca.http(servers.https_addr())?;
        let api = format!("https://{API}:{}/v1", servers.https_addr().port());
        let probe = || {
            http.delete(format!("{api}/boxes/000000000001"))
                .bearer_auth(&schema.writer)
        };
        expect_error(probe(), 503, "scheduler_unavailable").await?;
        let credential = credential_key(&env, &schema.writer)?;
        assert_eq!(ttl(&clients.cache, &credential).await?, -2);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"GRANT SELECT ("organizationId","userId","keyHash",permissions,"expiresAt")
               ON {name}.api_key TO {role}"#
        )))
        .execute(owner.pool())
        .await?;
        expect_error(probe(), 403, "forbidden").await?;
        assert_eq!(
            http.get(format!("{api}/config"))
                .bearer_auth(&schema.writer)
                .send()
                .await?
                .status(),
            200
        );
        let identity = accounts.authenticate(&schema.writer).await?;
        assert_eq!(identity.org_id, schema.org);
        assert_eq!(identity.caller_id, "member");
        assert!(identity.permissions.write && !identity.permissions.delete);
        let limits = Key::BoxLimits(&schema.org).name(&env)?;
        assert_eq!(accounts.limits(&schema.org).await.unwrap_err().status, 503);
        assert_eq!(ttl(&clients.cache, &limits).await?, -2);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT SELECT (max_disk_per_box) ON {name}.organization TO {role}"
        )))
        .execute(owner.pool())
        .await?;
        assert_eq!(
            accounts.limits(&schema.org).await?,
            PerBoxLimits {
                max_cpu_per_box: 1,
                max_memory_per_box: 6,
                max_disk_per_box: 12,
            }
        );
        drop(servers);
        boxes.shutdown().await;
        clients.shutdown().await?;
        Test::Ok(())
    })
    .catch_unwind()
    .await;
    schema.cleanup().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
        .execute(owner.pool())
        .await?;
    owner.close().await?;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn https_checks_account_scope_and_shares_process_clients() -> Test {
    let ca = Issuer::new()?;
    // Both certificates must survive the full 120-second credential window.
    let dir = ca.api(240, 240)?;
    let mut cfg = local(dir.path())?;
    let namespace = Uuid::new_v4().simple().to_string();
    cfg.pool.env = namespace.clone();
    cfg.settings.environment = namespace.clone();
    cfg.settings.operation_timeout = Wait::from_secs(4);
    cfg.settings.execution_reserve = Wait::from_secs(1);
    let pod = cfg.pod.to_string();
    let schema = isolated_schema(&mut cfg).await?;
    let org = schema.org.as_str();
    let writer = schema.writer.as_str();
    let other = Uuid::new_v4().to_string();
    let paused = Uuid::new_v4().to_string();
    let subscription = format!("/organization/{org}/plan");
    let plan = subscription.clone();
    let unverified = format!("/organization/{other}/plan");
    let mut commerce = Server::start(move |req| match req.uri().path() {
        "/plan" => reply(200, r#"[{"id":"basic","concurrencyLimit":32}]"#),
        path if path == plan => reply(
            200,
            r#"{"plan":{"planId":"basic","entitlements":"active"}}"#,
        ),
        path if path == unverified => reply(
            200,
            r#"{"plan":{"planId":"basic","entitlements":"unknown"}}"#,
        ),
        _ => reply(404, "{}"),
    })
    .await;
    cfg.public = commerce.url.clone();
    let state = serde_json::to_vec(&json!([{
        "organizationId":org,"billingState":"POSITIVE","evaluatedAt":"2026-01-01T00:00:00Z"
    }]))?;
    let mut balances = Server::start(move |req| match req.uri().path() {
        "/internal/billing-states" => reply(200, state.clone()),
        _ => reply(404, "{}"),
    })
    .await;
    cfg.internal = balances.url.clone();
    let clients = Clients::connect(&cfg).await?;
    assert_eq!(
        clients.commerce.client.billing_states().await?[0].organization_id,
        org
    );
    assert_eq!(
        balances.next().await.1.uri().path(),
        "/internal/billing-states"
    );
    let db = clients.db.pool();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT current_schema()")
            .fetch_one(db)
            .await?,
        schema.name
    );
    sqlx::query(
        r#"INSERT INTO "user"(id,name,role,"publicKeys")
           VALUES ('operator','Operator','admin','[]'), ('outsider','Outsider','user','[]')"#,
    )
    .execute(db)
    .await?;
    for (id, suspended) in [(&other, false), (&paused, true)] {
        sqlx::query(
            r#"INSERT INTO organization(id,name,"createdBy",suspended,max_cpu_per_box)
               VALUES ($1::text::uuid,'Secondary','member',$2,1)"#,
        )
        .bind(id)
        .bind(suspended)
        .execute(db)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO organization_user("organizationId","userId")
           VALUES ($1::text::uuid,'operator'), ($2::text::uuid,'member'), ($3::text::uuid,'member')"#,
    )
    .bind(org)
    .bind(&other)
    .bind(&paused)
    .execute(db)
    .await?;
    for (token, id, user, scope) in [
        ("reader", org, "member", "{}"),
        ("remover", org, "member", "{delete:boxes}"),
        ("admin", org, "operator", "{}"),
        ("peer", &other, "member", "{}"),
        ("unverified", &other, "member", "{write:boxes}"),
        ("cold", org, "member", "{write:boxes}"),
        ("suspended", &paused, "member", "{write:boxes}"),
        ("nonmember", org, "outsider", "{write:boxes}"),
    ] {
        account(db, token, id, user, scope, None).await?;
    }
    account(db, "expired", org, "member", "{write:boxes}", Some(-60_000)).await?;
    for (id, state) in [
        ("000000000001", "STOPPED"),
        ("000000000002", "STARTED"),
        ("000000000003", "STOPPED"),
        ("000000000004", "STOPPED"),
        ("000000000005", "STARTED"),
        ("000000000006", "STOPPED"),
    ] {
        sqlx::query(
            "INSERT INTO box_lifecycle (box_id,org_id,operation_id,request_hash,attempt_no,
             creation_result_id,creation_result_hash,creation_response,region_id,runner_id,
             owner_version,box_op_seq,run_epoch,instance_id,state,created_at,updated_at)
             VALUES ($1::text,$2::text::uuid,$1::text,'hash',1,'result','hash',
               $3,$4,gen_random_uuid(),1,1,1,'instance',$5,now(),now())",
        )
        .bind(id)
        .bind(org)
        .bind(serde_json::to_vec(&json!({
            "body":{"box_id":id},
            "amount":{"cpu_milli":1000,"memory_mib":1024,"disk_bytes":10_u64 << 30}
        }))?)
        .bind(&cfg.settings.region)
        .bind(state)
        .execute(db)
        .await?;
    }
    let (boxes, ingress) = cfg.boxes(&clients)?;
    let transport = boxes.test_core().ops.test_quota().test_clients().2.clone();
    // Allocation reporting may use the same client before the first balance poll.
    timeout(Wait::from_secs(3), async {
        while balances.next().await.1.uri().path() != "/internal/billing-states" {}
    })
    .await?;
    let calls = boxes.test_calls.clone();
    let servers = Listeners::bind(&boxes, ingress).await?;
    let http = ca.http(servers.https_addr())?;
    let api = format!("https://{API}:{}/v1", servers.https_addr().port());
    let url = format!("{api}/boxes/000000000001");
    let config = |key: &str| http.get(format!("{api}/config")).bearer_auth(key);
    let create_id = Uuid::new_v4().to_string();
    let build_create = |key: &str, id: &str, cpus: f64, memory: u32, disk: u64| {
        http.post(format!("{api}/boxes"))
            .bearer_auth(key)
            .header("Idempotency-Key", id)
            .json(&json!({"image":"alpine","cpus":cpus,"memory_mib":memory,"disk_size_gb":disk}))
    };
    let create = |key: &str| build_create(key, &create_id, 2.0, 6144, 12);
    let stop_id = Uuid::new_v4().to_string();
    let stop = |key: &str| {
        http.post(format!("{url}/stop"))
            .bearer_auth(key)
            .header("Idempotency-Key", &stop_id)
    };
    let delete = |key: &str| http.delete(&url).bearer_auth(key);
    assert_eq!(http.get(&url).send().await?.status(), 401);
    expect_error(http.delete(&url), 401, "unauthorized").await?;
    for key in ["unknown", "expired", "suspended", "nonmember"] {
        expect_error(create(key), 401, "unauthorized").await?;
        let credential = credential_key(&namespace, key)?;
        assert_eq!(ttl(&clients.cache, &credential).await?, -2);
    }
    assert_eq!(config(writer).send().await?.status(), 200);
    let started = crate::now();
    let read = http.get(&url).bearer_auth("reader").send().await?;
    let finished = crate::now();
    assert_eq!(read.status(), 200);
    assert_eq!(read.json::<Value>().await?["status"], "stopped");
    expect_error(http.get(&url).bearer_auth("peer"), 404, "not_found").await?;
    for key in ["reader", "remover"] {
        expect_error(create(key), 403, "forbidden").await?;
        expect_error(stop(key), 403, "forbidden").await?;
        let start = http.post(format!("{url}/start")).bearer_auth(key);
        expect_error(start, 403, "forbidden").await?;
    }
    for key in ["reader", writer] {
        expect_error(delete(key), 403, "forbidden").await?;
    }
    let limits = Key::BoxLimits(org).name(&namespace)?;
    assert_eq!(ttl(&clients.cache, &limits).await?, -2);
    let queue = Queue::new(&namespace, org, "member", &create_id, &pod)?;
    queue.check_absent(&clients.cache).await?;
    let intents: i64 = sqlx::query_scalar("SELECT count(*) FROM box_lifecycle_intent")
        .fetch_one(db)
        .await?;
    assert_eq!(intents, 0);
    assert_eq!(calls.bind.load(Ordering::Relaxed), 0);
    assert_eq!(calls.schedule.load(Ordering::Relaxed), 0);
    assert_eq!(calls.hold.load(Ordering::Relaxed), 0);
    assert_eq!(calls.submit.load(Ordering::Relaxed), 0);
    for key in [writer, "admin"] {
        assert_eq!(stop(key).send().await?.status(), 200);
    }
    // The same caller and idempotency key cannot replay a write with read access.
    expect_error(stop("reader"), 403, "forbidden").await?;

    // The process owner and the scheduler use the same outbound connection.
    clients.commerce.organization_plan(org).await?;
    let (connection, request) = commerce.next().await;
    assert_eq!(request.uri().path(), subscription);
    expect_error(create(writer), 429, "resource_exhausted").await?;
    queue.check_absent(&clients.cache).await?;
    for expected in ["/plan", &subscription] {
        let (id, request) = commerce.next().await;
        assert_eq!(request.uri().path(), expected);
        assert_eq!(id, connection);
    }
    // Cross one limit by a single millicore, MiB or GiB.
    for (cpus, memory, disk) in [(1.001, 6144, 12), (1.0, 6145, 12), (1.0, 6144, 13)] {
        let id = Uuid::new_v4().to_string();
        let request = build_create(writer, &id, cpus, memory, disk);
        expect_error(request, 429, "resource_exhausted").await?;
        Queue::new(&namespace, org, "member", &id, &pod)?
            .check_absent(&clients.cache)
            .await?;
        assert_eq!(calls.hold.load(Ordering::Relaxed), 0);
        assert_eq!(calls.submit.load(Ordering::Relaxed), 0);
    }
    let request = build_create("unverified", &create_id, 1.0, 1024, 10);
    expect_error(request, 503, "commerce_unavailable").await?;
    assert_eq!(
        commerce.next().await.1.uri().path(),
        format!("/organization/{other}/plan")
    );
    let entitlement = Key::Entitlements(&other).name(&namespace)?;
    assert_eq!(ttl(&clients.cache, &entitlement).await?, -2);
    Queue::new(&namespace, &other, "member", &create_id, &pod)?
        .check_absent(&clients.cache)
        .await?;
    assert_eq!(calls.hold.load(Ordering::Relaxed), 0);
    assert_eq!(calls.submit.load(Ordering::Relaxed), 0);

    let digest = format!("{:x}", Sha256::digest(b"reader"));
    let credential = Key::Credential(&digest).name(&namespace)?;
    check_credential_fill(&clients.cache, &credential, started, finished).await?;
    let key_ttl = ttl(&clients.cache, &credential).await?;
    let limit_ttl = ttl(&clients.cache, &limits).await?;
    let reader_expiry = deadline(&clients.cache, &credential, 120_000).await?;
    let limit_expiry = deadline(&clients.cache, &limits, 30_000).await?;
    assert!((1..=120_000).contains(&key_ttl));
    assert!((1..=30_000).contains(&limit_ttl));
    let original_expiry = reader_expiry
        .elapsed_at(key_ttl)
        .max(limit_expiry.elapsed_at(limit_ttl));
    sqlx::query(r#"DELETE FROM api_key WHERE "keyHash"=$1"#)
        .bind(digest)
        .execute(db)
        .await?;
    sqlx::query("UPDATE organization SET max_cpu_per_box=2 WHERE id=$1::text::uuid")
        .bind(org)
        .execute(db)
        .await?;
    // A delayed cache write can leave bytes on the shard past the embedded expiry.
    account(db, "delayed", org, "member", "{}", Some(3000)).await?;
    // Config can be public. A key without delete permission must authenticate
    // before the protected operation returns forbidden, without scheduling.
    expect_error(delete("delayed"), 403, "forbidden").await?;
    assert_eq!(config("delayed").send().await?.status(), 200);
    let delayed = credential_key(&namespace, "delayed")?;
    let delayed_expiry = deadline(&clients.cache, &delayed, 3_000).await?;
    let extend = redis::cmd("PEXPIRE").arg(&delayed).arg(15_000).clone();
    let extended = clients.cache.pipeline(vec![extend], Effect::Write).await?;
    assert_eq!(redis::from_redis_value::<i64>(&extended[0])?, 1);
    account(db, "short", org, "member", "{}", Some(3000)).await?;
    expect_error(delete("short"), 403, "forbidden").await?;
    assert_eq!(config("short").send().await?.status(), 200);
    let short_hash = format!("{:x}", Sha256::digest(b"short"));
    let short = Key::Credential(&short_hash).name(&namespace)?;
    let primary_expiry: i64 = sqlx::query_scalar(
        r#"SELECT floor(extract(epoch FROM "expiresAt") * 1000)::bigint FROM api_key WHERE "keyHash"=$1"#,
    )
    .bind(&short_hash)
    .fetch_one(db)
    .await?;
    let short_expiry = deadline(&clients.cache, &short, 3_000).await?;
    assert_eq!(short_expiry.embedded, u64::try_from(primary_expiry)?);
    let short_ttl = ttl(&clients.cache, &short).await?;
    assert!((1..=3000).contains(&short_ttl));
    let expires = short_expiry.elapsed_at(short_ttl);
    // Hits must preserve both deadlines, even after the primary has changed.
    sleep(Wait::from_secs(1)).await;
    for key in ["reader", "short"] {
        expect_error(delete(key), 403, "forbidden").await?;
        assert_eq!(config(key).send().await?.status(), 200);
    }
    assert_eq!(
        deadline(&clients.cache, &short, 3_000).await?.embedded,
        short_expiry.embedded
    );
    assert!((1..short_ttl).contains(&ttl(&clients.cache, &short).await?));
    expect_error(create(writer), 429, "resource_exhausted").await?;
    queue.check_absent(&clients.cache).await?;
    let key_left = ttl(&clients.cache, &credential).await?;
    let limit_left = ttl(&clients.cache, &limits).await?;
    assert_eq!(
        deadline(&clients.cache, &credential, 120_000)
            .await?
            .embedded,
        reader_expiry.embedded
    );
    assert_eq!(
        deadline(&clients.cache, &limits, 30_000).await?.embedded,
        limit_expiry.embedded
    );
    assert!((1..key_ttl).contains(&key_left));
    assert!((1..limit_ttl).contains(&limit_left));
    sleep_until(expires).await;
    check_expired(&clients.cache, &short, short_expiry).await?;
    expect_error(delete("short"), 401, "unauthorized").await?;
    assert_eq!(ttl(&clients.cache, &short).await?, -2);
    let (now, remaining) = cache_time_and_ttl(&clients.cache, &delayed).await?;
    assert!(crate::now() >= delayed_expiry.embedded);
    assert!(now >= delayed_expiry.physical && remaining > 0);
    expect_error(delete("delayed"), 401, "unauthorized").await?;

    // Exercise the cached one-CPU policy while the primary already allows two.
    for (cpus, milli, memory, disk) in [
        (0.999, 999, 1024, 10),
        (1.0, 1000, 1024, 10),
        (0.5, 500, 6143, 10),
        (0.5, 500, 6144, 10),
        (0.5, 500, 1024, 11),
        (0.5, 500, 1024, 12),
    ] {
        let id = Uuid::new_v4().to_string();
        let request = build_create(writer, &id, cpus, memory, disk);
        let queued = Queue::new(&namespace, org, "member", &id, &pod)?
            .check_waiter(&clients.cache, request, &pod)
            .await?;
        assert_eq!(queued.cpu_milli, milli);
        assert_eq!(queued.memory_mib, u64::from(memory));
        assert_eq!(queued.disk_bytes, disk << 30);
        assert_eq!(
            deadline(&clients.cache, &limits, 30_000).await?.embedded,
            limit_expiry.embedded
        );
    }

    // Each request must reach the scheduler and record its own lifecycle intent.
    // There is no Runner to start a Box or accept a Stop or Delete.
    for (key, id, desired) in [
        (writer, "000000000001", "STARTED"),
        (writer, "000000000002", "STOPPED"),
        ("remover", "000000000003", "DESTROYED"),
        ("admin", "000000000004", "STARTED"),
        ("admin", "000000000005", "STOPPED"),
        ("admin", "000000000006", "DESTROYED"),
    ] {
        let url = format!("{api}/boxes/{id}");
        let (request, code) = match desired {
            "STARTED" => (http.post(format!("{url}/start")), "no_capacity"),
            "STOPPED" => (http.post(format!("{url}/stop")), "scheduler_unavailable"),
            _ => (http.delete(url), "scheduler_unavailable"),
        };
        let before = calls.bind.load(Ordering::Relaxed);
        let request = request.bearer_auth(key).timeout(Wait::from_secs(7));
        expect_error(request, 503, code).await?;
        assert_eq!(calls.bind.load(Ordering::Relaxed), before + 1);
        let intent: String = sqlx::query_scalar(
            "SELECT desired_state FROM box_lifecycle_intent WHERE org_id=$1::text::uuid AND box_id=$2",
        )
        .bind(org)
        .bind(id)
        .fetch_one(db)
        .await?;
        assert_eq!(intent, desired);
    }
    sleep_until(original_expiry).await;
    check_expired(&clients.cache, &credential, reader_expiry).await?;
    check_expired(&clients.cache, &limits, limit_expiry).await?;
    expect_error(delete("reader"), 401, "unauthorized").await?;
    expect_error(delete("short"), 401, "unauthorized").await?;
    // A fresh account limit admits the original two-CPU request.
    let admin = Queue::new(&namespace, org, "operator", &create_id, &pod)?;
    for (grant, key) in [(&queue, writer), (&admin, "admin")] {
        let before = calls.schedule.load(Ordering::Relaxed);
        grant
            .check_waiter(&clients.cache, create(key), &pod)
            .await?;
        assert!(calls.schedule.load(Ordering::Relaxed) > before);
    }
    assert_eq!(calls.submit.load(Ordering::Relaxed), 0);

    // The service verifier and the public invalidation entry point share
    // the same local credential cache.
    account(db, "revoked", org, "member", "{}", None).await?;
    expect_error(delete("revoked"), 403, "forbidden").await?;
    let revoked = format!("{:x}", Sha256::digest(b"revoked"));
    sqlx::query(r#"DELETE FROM api_key WHERE "keyHash"=$1"#)
        .bind(&revoked)
        .execute(db)
        .await?;
    expect_error(delete("revoked"), 403, "forbidden").await?;
    boxes.invalidate_api_key(&revoked).await?;
    expect_error(delete("revoked"), 401, "unauthorized").await?;

    // Queue waits can outlive the credential used for admission. Establish
    // a fresh hit before closing both transports to check the local path.
    expect_error(delete(writer), 403, "forbidden").await?;
    let before = calls.bind.load(Ordering::Relaxed);
    let scheduled = calls.schedule.load(Ordering::Relaxed);
    let cold = credential_key(&namespace, "cold")?;
    assert_eq!(ttl(&clients.cache, &cold).await?, -2);
    clients.db.close().await?;
    expect_error(delete(writer), 403, "forbidden").await?;
    assert_eq!(config(writer).send().await?.status(), 200);
    expect_error(create("cold"), 503, "scheduler_unavailable").await?;
    assert_eq!(ttl(&clients.cache, &cold).await?, -2);
    assert_eq!(calls.bind.load(Ordering::Relaxed), before);
    assert_eq!(calls.schedule.load(Ordering::Relaxed), scheduled);
    assert_eq!(calls.hold.load(Ordering::Relaxed), 0);
    assert_eq!(calls.submit.load(Ordering::Relaxed), 0);
    clients.cache.close().await?;
    // A local hit still enforces permissions when both clients are closed.
    expect_error(delete(writer), 403, "forbidden").await?;
    expect_error(delete("cold"), 503, "scheduler_unavailable").await?;
    drop(servers);
    boxes.shutdown().await;
    // Each outbound handle shares its own shutdown state with the process owner.
    assert_eq!(transport.plans().await?[0].id, "basic");
    assert_eq!(transport.billing_states().await?[0].organization_id, org);
    clients.shutdown().await?;
    use cp_common::error::Kind;
    assert_eq!(transport.plans().await.unwrap_err().kind(), Kind::Rejected);
    assert_eq!(
        transport.billing_states().await.unwrap_err().kind(),
        Kind::Rejected
    );

    // A failed cold lookup must not poison the next process's shared cache.
    let mut restored = local(dir.path())?;
    restored.db = schema.url.clone();
    restored.pool.env = namespace.clone();
    restored.settings.environment = namespace.clone();
    restored.public = commerce.url.clone();
    restored.internal = balances.url.clone();
    let clients = Clients::connect(&restored).await?;
    let (boxes, ingress) = restored.boxes(&clients)?;
    let servers = Listeners::bind(&boxes, ingress).await?;
    let http = ca.http(servers.https_addr())?;
    let api = format!("https://{API}:{}/v1", servers.https_addr().port());
    let fresh = Uuid::new_v4().to_string();
    account(clients.db.pool(), &fresh, org, "member", "{}", None).await?;
    for key in ["cold", &fresh] {
        let credential = credential_key(&namespace, key)?;
        assert_eq!(ttl(&clients.cache, &credential).await?, -2);
        let request = http
            .delete(format!("{api}/boxes/000000000001"))
            .bearer_auth(key);
        let started = crate::now();
        expect_error(request, 403, "forbidden").await?;
        let finished = crate::now();
        assert_eq!(
            http.get(format!("{api}/config"))
                .bearer_auth(key)
                .send()
                .await?
                .status(),
            200
        );
        check_credential_fill(&clients.cache, &credential, started, finished).await?;
        assert!((1..=120_000).contains(&ttl(&clients.cache, &credential).await?));
    }
    drop(servers);
    boxes.shutdown().await;
    clients.shutdown().await?;
    schema.cleanup().await
}
