//! Commerce calls stay on a recorded loopback server. Only the shared-cache test needs Envoy.
#[path = "../../clients/http/tests/support/mod.rs"]
mod support;
use cp_api::commerce::{Allocation, Balance, ClosedPeriod, Commerce, PerBoxLimits, Status};
use cp_common::error::Kind;
use cp_contracts::redis::{Fields, Key};
use cp_valkey::{Effect, Valkey};
use redis::{cmd, from_redis_value};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::{Server, reply};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const CATALOG: &str = r#"[{"id":"free","concurrencyLimit":0},{"id":"pro","concurrencyLimit":7},{"id":"unlimited","concurrencyLimit":null}]"#;
const SUBSCRIPTION: &str = r#"{"plan":{"planId":"pro","entitlements":"active","perBoxLimits":{"maxCpuPerBox":12,"maxMemoryPerBox":16,"maxDiskPerBox":50},"nextPlanId":"free"}}"#;

fn client(server: &Server) -> Commerce {
    Commerce::new(
        &format!("{}/api/", server.url),
        &format!("{}/billing", server.url),
        Arc::new(|| Ok("local-token".into())),
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn shares_catalog_and_entitlements_but_keeps_admin_overrides_local() -> Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let mut server = Server::start(move |request| {
        calls.fetch_add(1, Ordering::SeqCst);
        match request.uri().path() {
            "/api/plan" => reply(200, CATALOG),
            "/api/organization/org%2Fone/plan" => reply(200, SUBSCRIPTION),
            "/api/organization/enterprise/plan" => reply(200, r#"{"plan":{"planId":"unlimited"}}"#),
            "/api/organization/suspended/plan" => reply(
                200,
                r#"{"plan":{"planId":"pro","entitlements":"suspended"}}"#,
            ),
            "/api/organization/basic/plan" => reply(200, "{}"),
            _ => reply(404, "missing"),
        }
    })
    .await;
    let api = client(&server);
    let limits = PerBoxLimits::default();
    let admin = PerBoxLimits {
        max_cpu_per_box: 3,
        ..limits
    };
    let (paid, overridden) = tokio::try_join!(
        api.entitlements("org/one", 3, limits),
        api.entitlements("org/one", 3, admin)
    )?;
    assert_eq!(paid.org_limit, Some(7));
    assert_eq!(paid.per_box_limits.max_cpu_per_box, 12);
    assert_eq!(overridden.per_box_limits, admin);
    assert_eq!(paid.expires_at_ms, overridden.expires_at_ms);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(
        api.entitlements("enterprise", 1, limits).await?.org_limit,
        None
    );
    let suspended = api.entitlements("suspended", 1, limits).await?;
    assert_eq!(suspended.entitlements, Status::Suspended);
    assert_eq!(suspended.org_limit, Some(0));
    assert_eq!(
        api.entitlements("basic", 1, limits).await?.org_limit,
        Some(0)
    );
    assert_eq!(count.load(Ordering::SeqCst), 5);
    for _ in 0..5 {
        assert_eq!(
            server.next().await.1.headers()["authorization"],
            "Bearer local-token"
        );
    }
    api.close().await?;
    Ok(())
}

#[tokio::test]
async fn refreshes_once_then_fails_closed_on_unknown_plan() {
    let count = Arc::new(AtomicUsize::new(0));
    let catalogs = count.clone();
    let server = Server::start(move |request| {
        if request.uri().path() == "/api/plan" {
            catalogs.fetch_add(1, Ordering::SeqCst);
            reply(200, CATALOG)
        } else {
            reply(200, r#"{"plan":{"planId":"negotiated"}}"#)
        }
    })
    .await;
    assert!(
        client(&server)
            .entitlements("org", 1, Default::default())
            .await
            .is_err()
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn malformed_limits_and_missing_auth_never_grant_unlimited() {
    for catalog in [
        "[]",
        r#"[{"id":"pro"}]"#,
        r#"[{"id":"pro","concurrencyLimit":-1}]"#,
        r#"[{"id":"pro","concurrencyLimit":9007199254740992}]"#,
        r#"[{"id":"pro","concurrencyLimit":"tenant-secret"}]"#,
        r#"[{"id":"pro","concurrencyLimit":1},{"id":"pro","concurrencyLimit":null}]"#,
    ] {
        let server = Server::start(move |_| reply(200, catalog)).await;
        let failure = client(&server).plans().await.unwrap_err();
        assert!(!format!("{failure} {failure:?}").contains("tenant-secret"));
    }
    for body in [
        r#"{"tenant":"secret"}"#,
        r#"{"plan":null}"#,
        r#"{"plan":{"planId":"x","perBoxLimits":{}}}"#,
        r#"{"plan":{"planId":"pro","entitlements":"inactive"}}"#,
    ] {
        let server = Server::start(move |_| reply(200, body)).await;
        assert!(client(&server).organization_plan("org").await.is_err());
    }
    let server = Server::start(|_| reply(401, "tenant-secret local-token")).await;
    let error = client(&server).plans().await.unwrap_err();
    assert_eq!(error.kind(), Kind::Rejected);
    assert!(!format!("{error:?}").contains("local-token"));
    let api = Commerce::new(
        &server.url,
        &server.url,
        Arc::new(|| Ok(" ".into())),
        Default::default(),
    )
    .unwrap();
    assert_eq!(api.plans().await.unwrap_err().kind(), Kind::Rejected);
}

fn period() -> ClosedPeriod {
    ClosedPeriod {
        allocation: Allocation {
            organization_id: "org-1".into(),
            box_id: "box-1".into(),
            region: "us".into(),
            start_at_ms: 1_785_542_400_000,
            cpu: 2.0,
            gpu: 0.0,
            mem: 4.0,
            disk: 10.0,
        },
        end_at_ms: 1_785_546_000_000,
    }
}

#[tokio::test]
async fn metering_matches_existing_usage_key_and_preserves_unknown_writes() -> Result<()> {
    const BALANCES: &str = r#"[
        {"organizationId":"org-1","billingState":"NEGATIVE","evaluatedAt":"2026-08-01T00:00:00Z"},
        {"organizationId":"org-2","billingState":"ERROR","errorCode":"HALTED","evaluatedAt":"2026-08-01T00:00:00Z"}
    ]"#;
    let mut server = Server::start(|request| match request.uri().path() {
        "/billing/internal/usage-events" => reply(503, "tenant-secret"),
        "/billing/internal/allocation-snapshot" => reply(204, ""),
        "/billing/internal/billing-states" => reply(200, BALANCES),
        "/billing/internal/organization" => reply(404, "missing"),
        _ => reply(400, "unexpected"),
    })
    .await;
    let api = client(&server);
    let source = period();
    let failed = api
        .publish_usage(std::slice::from_ref(&source))
        .await
        .unwrap_err();
    assert_eq!(failed.kind(), Kind::UnknownWrite);
    let request = server.next().await.1;
    assert_eq!(request.headers()["authorization"], "Bearer local-token");
    assert_eq!(request.method(), "POST");
    let dto: Value = serde_json::from_slice(request.body())?;
    // Pinned by apps/api/src/usage/usage-event.spec.ts.
    assert_eq!(
        dto,
        json!({"events":[{"schemaVersion":1,"eventKey":"168c53bcd9790ed6c8a73a3845353e082d1099839ea13f3a1714d83382e26668",
        "organizationId":"org-1","boxId":"box-1","region":"us","startAt":"2026-08-01T00:00:00.000Z","endAt":"2026-08-01T01:00:00.000Z",
        "cpu":"2","gpu":"0","mem":"4","disk":"10"}]})
    );
    let mut open = source.allocation;
    open.mem = 0.1234565;
    open.cpu = 0.0000001;
    api.publish_snapshot(source.end_at_ms, &[open]).await?;
    let snapshot = server.next().await.1;
    assert_eq!(
        snapshot.uri().path(),
        "/billing/internal/allocation-snapshot"
    );
    let dto: Value = serde_json::from_slice(snapshot.body())?;
    assert_eq!(dto["allocations"][0]["mem"], "0.123457");
    assert_eq!(dto["allocations"][0]["cpu"], "0.0000001");
    assert!(dto["allocations"][0].get("eventKey").is_none());
    let rows = api.billing_states().await?;
    assert_eq!(rows[0].billing_state, Balance::Negative);
    assert_eq!(rows[1].billing_state, Balance::Error);
    assert_eq!(api.referral_organization("abcd234567").await?, None);
    assert_eq!(
        server.next().await.1.uri().path(),
        "/billing/internal/billing-states"
    );
    assert_eq!(
        server.next().await.1.uri().query(),
        Some("referral-code=ABCD234567")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy and Valkey via CP_VALKEY_URL"]
async fn absolute_expiry_and_shared_version_fence() -> Result<()> {
    let endpoint = std::env::var("CP_VALKEY_URL")?;
    let addr: SocketAddr = endpoint
        .strip_prefix("redis://")
        .ok_or("expected redis endpoint")?
        .parse()?;
    assert!(addr.ip().is_loopback() && addr.port() != 0);
    let cache = Arc::new(Valkey::connect(&endpoint, &Default::default()).await?);
    let env = uuid::Uuid::new_v4().to_string();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let server = Server::start(move |request| {
        calls.fetch_add(1, Ordering::SeqCst);
        if request.uri().path() == "/api/plan" {
            reply(200, CATALOG)
        } else {
            reply(200, SUBSCRIPTION)
        }
    })
    .await;
    let instance = || client(&server).with_shared_cache(cache.clone(), &env);
    let key = Key::Entitlements("org").name(&env)?;
    let quota = Key::Quota("07", "org").name(&env)?;
    cache
        .pipeline(
            vec![cmd("HSET").arg(&quota).arg("used").arg(4).clone()],
            Effect::Write,
        )
        .await?;
    let first = instance()?
        .entitlements("org", 8, Default::default())
        .await?;
    let other = instance()?;
    let shared = other.entitlements("org", 8, Default::default()).await?;
    assert_eq!(first, shared);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        instance()?
            .entitlements("org", 7, Default::default())
            .await
            .is_err()
    );
    let upgraded = other.entitlements("org", 9, Default::default()).await?;
    assert_eq!(upgraded.expires_at_ms, first.expires_at_ms);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let values = cache
        .pipeline(
            vec![
                cmd("HGETALL").arg(&key).clone(),
                cmd("HGET").arg(&quota).arg("used").clone(),
                cmd("HGET")
                    .arg(Key::Plans.name(&env)?)
                    .arg("expires_at_ms")
                    .clone(),
            ],
            Effect::Read,
        )
        .await?;
    let fields: Fields = from_redis_value(&values[0])?;
    assert_eq!(fields["quota_version"], "9");
    assert_eq!(from_redis_value::<u64>(&values[2])?, first.expires_at_ms);
    assert_eq!(fields["expires_at_ms"], first.expires_at_ms.to_string());
    assert_eq!(fields["unlimited"], "0");
    assert_eq!(from_redis_value::<i64>(&values[1])?, 4);

    reject_delayed_loader(&cache, &env, &other).await?;
    let latest = instance()?
        .entitlements("org", 11, Default::default())
        .await?;
    assert_eq!(latest.quota_version, 11);
    assert_eq!(latest.expires_at_ms, first.expires_at_ms);
    assert_eq!(count.load(Ordering::SeqCst), 4);
    cache
        .pipeline(
            vec![
                cmd("DEL").arg(key).clone(),
                cmd("DEL").arg(quota).clone(),
                cmd("DEL").arg(Key::Plans.name(&env)?).clone(),
            ],
            Effect::Write,
        )
        .await?;
    cache.close().await?;
    Ok(())
}

/// Hold the v10 response until a concurrent reader publishes v11.
async fn reject_delayed_loader(cache: &Arc<Valkey>, env: &str, current: &Commerce) -> Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::{Duration, timeout},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let delayed = Commerce::new(
        &url,
        &url,
        Arc::new(|| Ok("local-token".into())),
        Default::default(),
    )?
    .with_shared_cache(cache.clone(), env)?;
    let old = delayed.entitlements("org", 10, Default::default());
    let upgrade = async {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert_eq!(line, "GET /organization/org/plan HTTP/1.1\r\n");
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await?, 0);
        }
        let latest = current.entitlements("org", 11, Default::default()).await?;
        assert_eq!(latest.quota_version, 11);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{SUBSCRIPTION}",
            SUBSCRIPTION.len()
        );
        reader.into_inner().write_all(response.as_bytes()).await?;
        Result::Ok(())
    };
    let (old, upgrade) = tokio::join!(old, timeout(Duration::from_secs(3), upgrade));
    upgrade??;
    assert_eq!(old.unwrap_err().kind(), Kind::Rejected);
    Ok(())
}
