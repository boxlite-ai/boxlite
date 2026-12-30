use super::*;
use cp_valkey::Valkey;
use std::{env, fs, io, path::PathBuf, sync::Arc};
use tokio::time::{Duration, sleep};

type Test = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn evict(cache: &Cache, key: Key<'_>) -> Test {
    let cmd = redis::cmd("DEL").arg(cache.key(key)?).clone();
    let replies = cache.db.pipeline(vec![cmd], Effect::Write).await?;
    assert_eq!(redis::from_redis_value::<i64>(&replies[0])?, 1);
    Ok(())
}

mod schema;

const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../migrations");

// The empty-schema control and the full account fixture must exercise the
// same candidate, including migrations with a shared numeric prefix.
pub(crate) fn candidate_migrations() -> io::Result<Vec<PathBuf>> {
    let mut files = fs::read_dir(MIGRATIONS)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    files.retain(|path| path.extension().is_some_and(|ext| ext == "sql"));
    files.sort();
    assert!(
        files
            .iter()
            .any(|path| path.ends_with("0005_runner_certificate.sql"))
    );
    Ok(files)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn key_scope_expiry_and_organization_are_checked_against_the_primary() -> Test {
    let url = env::var("CP_DATABASE_URL")?;
    let kv = env::var("CP_VALKEY_URL")?;
    for endpoint in [&url, &kv] {
        assert_eq!(url::Url::parse(endpoint)?.host_str(), Some("127.0.0.1"));
    }
    // Temporary tables are confined to this test's one connection.
    let db = Database::connect(
        &url,
        &cp_database::Config {
            max_connections: 1,
            ..Default::default()
        },
    )
    .await?;
    let valkey = Arc::new(Valkey::connect(&kv, &Default::default()).await?);
    let accounts = Accounts::new(
        db.clone(),
        Cache::new(
            valkey.clone(),
            Uuid::new_v4().simple().to_string(),
            "local".into(),
            1,
        )?,
    );
    for ddl in [
        r#"CREATE TEMP TABLE "user"(id text PRIMARY KEY, role text)"#,
        r#"CREATE TEMP TABLE organization(id uuid PRIMARY KEY, suspended bool,
           max_cpu_per_box int, max_memory_per_box int, max_disk_per_box int)"#,
        r#"CREATE TEMP TABLE organization_user("organizationId" uuid, "userId" text)"#,
        r#"CREATE TEMP TABLE api_key("organizationId" uuid, "userId" text, "keyHash" text UNIQUE,
           permissions text[], "expiresAt" timestamp)"#,
        r#"INSERT INTO "user" VALUES('caller','user'), ('outsider','user'), ('root','admin')"#,
    ] {
        sqlx::query(ddl).execute(db.pool()).await?;
    }
    let org = Uuid::new_v4().to_string();
    let suspended = Uuid::new_v4().to_string();
    for (id, blocked) in [(&org, false), (&suspended, true)] {
        sqlx::query("INSERT INTO organization VALUES($1::text::uuid,$2,8,12,40)")
            .bind(id)
            .bind(blocked)
            .execute(db.pool())
            .await?;
        sqlx::query(
            "INSERT INTO organization_user VALUES($1::text::uuid,'caller'),($1::text::uuid,'root')",
        )
        .bind(id)
        .execute(db.pool())
        .await?;
    }
    for (key, id, user, permission, life) in [
        ("mutate", &org, "caller", "write:boxes", None),
        ("admin", &org, "root", "read:images", None),
        ("read", &org, "caller", "read:images", None),
        ("remove", &org, "caller", "delete:boxes", None),
        ("expired", &org, "caller", "write:boxes", Some(-60_000i32)),
        ("paused", &suspended, "caller", "write:boxes", None),
        ("unknown-member", &org, "outsider", "write:boxes", None),
        ("short", &org, "caller", "write:boxes", Some(1500)),
    ] {
        sqlx::query(r#"INSERT INTO api_key VALUES ($1::text::uuid,$2,encode(sha256(convert_to($3,'UTF8')),'hex'),
              ARRAY[$4::text], (now() AT TIME ZONE 'UTC') + $5::int * interval '1 millisecond')"#)
            .bind(id).bind(user).bind(key).bind(permission).bind(life)
            .execute(db.pool()).await?;
    }
    let short = accounts.authenticate("short").await?;
    assert_eq!(short.org_id, org);
    let hash = format!("{:x}", Sha256::digest(b"short"));
    let ttl: i64 = accounts
        .cache
        .read(redis::cmd("PTTL").arg(accounts.cache.key(Key::Credential(&hash))?))
        .await?;
    assert!((1..=1500).contains(&ttl));
    for key in ["", "missing", "expired", "paused", "unknown-member"] {
        assert_eq!(accounts.authenticate(key).await.unwrap_err().status, 401);
    }
    assert_eq!(accounts.limits(&org).await?.max_cpu_per_box, 8);
    sqlx::query("UPDATE organization SET max_cpu_per_box=9 WHERE id=$1::text::uuid")
        .bind(&org)
        .execute(db.pool())
        .await?;
    assert_eq!(accounts.limits(&org).await?.max_cpu_per_box, 8);
    evict(&accounts.cache, Key::BoxLimits(&org)).await?;
    assert_eq!(accounts.limits(&org).await?.max_cpu_per_box, 9);
    assert!(accounts.limits(&suspended).await.is_err());
    let started = now();
    let owner = accounts.authenticate("mutate").await?;
    let verified = now();
    let reader = accounts.authenticate("read").await?;
    assert!(accounts.authenticate("admin").await?.permissions.delete);
    let remover = accounts.authenticate("remove").await?;
    assert_eq!(owner.caller_id, reader.caller_id);
    let hash = format!("{:x}", Sha256::digest(b"mutate"));
    let peer = Accounts::new(
        db.clone(),
        Cache::new(
            valkey.clone(),
            accounts.cache.env.clone(),
            "local".into(),
            1,
        )?,
    );
    assert!(peer.authenticate("mutate").await?.permissions.write);
    assert!(peer.authenticate("admin").await?.permissions.delete);
    let key = accounts.cache.key(Key::Credential(&hash))?;
    for token in ["mutate", "admin"] {
        let digest = format!("{:x}", Sha256::digest(token.as_bytes()));
        let ttl: i64 = accounts
            .cache
            .read(redis::cmd("PTTL").arg(accounts.cache.key(Key::Credential(&digest))?))
            .await?;
        assert!((115_000..=120_000).contains(&ttl));
    }
    let raw = accounts.cache.read(redis::cmd("GET").arg(&key)).await?;
    let principal = Credential::read(key, raw).principal.unwrap();
    let mut local = LocalCredentials::default();
    let before = local.lookup(&hash, now()).unwrap_err();
    local.invalidate(&hash);
    local.remember(hash.clone(), before, &principal);
    assert!(local.lookup(&hash, now()).is_err());
    for replica in [&accounts, &peer] {
        let local = replica.cache.credentials.lock().unwrap();
        assert!(local.lookup(&hash, started + 119_999).is_ok());
        assert!(local.lookup(&hash, verified + 120_000).is_err());
        assert!(local.lookup(&hash, principal.expires - 1).is_ok());
        assert!(local.lookup(&hash, principal.expires).is_err());
    }
    for action in [Action::Create, Action::Start, Action::Stop] {
        Accounts::authorize(&owner, action)?;
        assert_eq!(
            Accounts::authorize(&reader, action).unwrap_err().status,
            403
        );
        assert_eq!(
            Accounts::authorize(&remover, action).unwrap_err().status,
            403
        );
    }
    Accounts::authorize(&reader, Action::Get)?;
    let store =
        crate::store::lifecycle::LifecycleStore::new(db.clone(), accounts.cache.clone(), 8)?;
    let credential = |key: &str| {
        crate::BoxCredential::ApiKeyDigest(format!("{:x}", Sha256::digest(key.as_bytes())))
    };
    let access = |key: &str, prefix: Option<Uuid>, write| {
        store.authorize(credential(key), prefix, "missing", write)
    };
    let runners = crate::store::runner::RunnerStore {
        private_port: None,
        exits: tokio::sync::mpsc::channel(1).0,
        catalog: crate::store::catalog::Catalog::new(),
        cache: accounts.cache.clone(),
        overcommit: Default::default(),
        minimum_score: 1,
    };
    let cached = |token: &str, prefix, route| {
        store.cached_access(
            &runners,
            format!("{:x}", Sha256::digest(token.as_bytes())),
            prefix,
            "000000000001",
            true,
            route,
        )
    };
    assert_eq!(access("mutate", None, true).await?.who.org_id, org);
    assert_eq!(access("read", None, false).await?.who.org_id, org);
    for (key, status) in [
        ("read", 403),
        ("unknown-member", 403),
        ("paused", 403),
        ("expired", 401),
    ] {
        assert_eq!(access(key, None, true).await.err().unwrap().status, status);
    }
    let other_org = Uuid::new_v4();
    sqlx::query("INSERT INTO organization (id,suspended) VALUES ($1::text::uuid,false)")
        .bind(other_org.to_string())
        .execute(db.pool())
        .await?;
    for route in [false, true] {
        // A cached administrator keeps its home identity while a selected
        // organization is checked independently against the primary.
        assert_eq!(cached("admin", None, route).await?.who.org_id, org);
        assert_eq!(
            cached("admin", Some(other_org), route).await?.who.org_id,
            other_org.to_string()
        );
        assert_eq!(
            cached("admin", Some(Uuid::parse_str(&suspended)?), route)
                .await
                .err()
                .unwrap()
                .status,
            403
        );
        assert_eq!(
            cached("mutate", Some(other_org), route)
                .await
                .err()
                .unwrap()
                .status,
            403
        );
        assert_eq!(accounts.authenticate("admin").await?.org_id, org);
    }
    assert_eq!(
        access("mutate", Some(other_org), true)
            .await
            .err()
            .unwrap()
            .status,
        403
    );
    sqlx::query("UPDATE \"user\" SET role='admin' WHERE id='outsider'")
        .execute(db.pool())
        .await?;
    assert_eq!(
        access("unknown-member", Some(other_org), true)
            .await?
            .who
            .org_id,
        other_org.to_string()
    );
    assert_eq!(
        access("unknown-member", Some(Uuid::parse_str(&suspended)?), true)
            .await
            .err()
            .unwrap()
            .status,
        403
    );
    sqlx::query("UPDATE \"user\" SET role='user' WHERE id='outsider'")
        .execute(db.pool())
        .await?;
    assert_eq!(
        access("unknown-member", Some(other_org), true)
            .await
            .err()
            .unwrap()
            .status,
        403
    );
    Accounts::authorize(&remover, Action::Delete)?;
    assert_eq!(
        Accounts::authorize(&owner, Action::Delete)
            .unwrap_err()
            .status,
        403
    );
    // Same token in another environment must miss. Only expired entries
    // re-read the primary, and a miss during a primary outage fails closed.
    sqlx::query("DELETE FROM organization_user")
        .execute(db.pool())
        .await?;
    let other = Accounts::new(
        db.clone(),
        Cache::new(
            valkey.clone(),
            Uuid::new_v4().simple().to_string(),
            "local".into(),
            1,
        )?,
    );
    assert!(other.authenticate("mutate").await.is_err());
    assert!(accounts.authenticate("mutate").await?.permissions.write);
    assert_eq!(
        access("mutate", None, true).await.err().unwrap().status,
        403
    );
    store.close().await;
    sleep(Duration::from_millis(ttl as u64 + 25)).await;
    assert_eq!(
        accounts.authenticate("short").await.unwrap_err().status,
        401
    );
    evict(&accounts.cache, Key::Credential(&hash)).await?;
    let key = accounts.cache.key(Key::Credential(&hash))?;
    let raw = accounts.cache.read(redis::cmd("GET").arg(&key)).await?;
    let delayed = Credential::read(key, raw);
    // Losing the shared entry must not force a second read on this replica.
    assert!(accounts.authenticate("mutate").await?.permissions.write);
    assert!(peer.authenticate("mutate").await?.permissions.write);
    Accounts::invalidate(&accounts.cache, &hash.to_uppercase()).await?;
    assert!(!delayed.fill(&accounts.cache, &principal).await?);
    assert_eq!(
        accounts.authenticate("mutate").await.unwrap_err().status,
        401
    );
    db.close().await?;
    assert_eq!(
        accounts.authenticate("uncached").await.unwrap_err().status,
        503
    );
    assert!(!accounts.authenticate("read").await?.permissions.write);
    assert_eq!(accounts.limits(&org).await?.max_cpu_per_box, 9);
    valkey.close().await?;
    assert!(accounts.authenticate("admin").await?.permissions.write);
    assert!(!accounts.authenticate("read").await?.permissions.write);
    assert_eq!(
        accounts.authenticate("missing").await.unwrap_err().status,
        503
    );
    Ok(())
}
