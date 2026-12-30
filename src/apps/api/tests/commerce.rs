//! Commerce calls stay on a recorded loopback server. Only the shared-cache test needs Envoy.
#[path = "../../crates/clients/http/tests/support/mod.rs"]
mod support;
use cp_api::commerce::{Commerce, PerBoxLimits, Status};
use cp_common::error::Kind;
use cp_contracts::redis::{Fields, Key};
use cp_valkey::{Effect, Valkey};
use redis::{cmd, from_redis_value};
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
async fn concurrent_failures_are_shared_only_until_the_read_finishes() -> Result<()> {
    let catalogs = Arc::new(AtomicUsize::new(0));
    let grants = Arc::new(AtomicUsize::new(0));
    let (plans, subscriptions) = (catalogs.clone(), grants.clone());
    let server = Server::start(move |req| {
        if req.uri().path() == "/api/plan" {
            return reply(
                200,
                if plans.fetch_add(1, Ordering::SeqCst) == 0 {
                    "[]"
                } else {
                    CATALOG
                },
            );
        }
        reply(
            200,
            if subscriptions.fetch_add(1, Ordering::SeqCst) == 0 {
                "[]"
            } else {
                SUBSCRIPTION
            },
        )
    })
    .await;
    let api = client(&server);
    let (a, b) = tokio::join!(api.plans(), api.plans());
    assert_eq!(catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(a.unwrap_err().kind(), Kind::Permanent);
    assert_eq!(b.unwrap_err().kind(), Kind::Permanent);
    api.plans().await?;
    let read = || api.entitlements("one", 4, Default::default());
    let (a, b) = tokio::join!(read(), read());
    assert_eq!(grants.load(Ordering::SeqCst), 1);
    assert_eq!(a.unwrap_err().kind(), Kind::Permanent);
    assert_eq!(b.unwrap_err().kind(), Kind::Permanent);
    assert_eq!(read().await?.org_limit, Some(7));
    assert_eq!(catalogs.load(Ordering::SeqCst), 2);
    assert_eq!(grants.load(Ordering::SeqCst), 2);
    api.close().await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_a_catalog_reader_lets_a_waiter_finish_the_http_read() -> Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::{Duration, timeout},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let prepared = Arc::new(AtomicUsize::new(0));
    let count = prepared.clone();
    let api = Commerce::new(
        &url,
        &url,
        Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok("local-token".into())
        }),
        Default::default(),
    )?;
    let mut first = Box::pin(api.plans());
    let abandoned = tokio::select! {
        _ = &mut first => panic!("reader finished without a response"),
        accepted = listener.accept() => accepted?.0,
    };
    let mut next = Box::pin(api.plans());
    let mut last = Box::pin(api.plans());
    assert!(futures::poll!(&mut next).is_pending());
    assert!(futures::poll!(&mut last).is_pending());
    assert_eq!(prepared.load(Ordering::SeqCst), 1);
    drop(first);
    drop(abandoned);
    let respond = async {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert_eq!(line, "GET /plan HTTP/1.1\r\n");
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await?, 0);
        }
        reader
            .into_inner()
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{CATALOG}",
                    CATALOG.len()
                )
                .as_bytes(),
            )
            .await?;
        Result::Ok(())
    };
    let (next, last, response) = timeout(Duration::from_secs(3), async {
        tokio::join!(next, last, respond)
    })
    .await?;
    response?;
    assert_eq!(next?, last?);
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
    api.close().await?;
    // A successful local hit does not prepare another request.
    assert_eq!(api.plans().await?.len(), 3);
    assert_eq!(prepared.load(Ordering::SeqCst), 2);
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
