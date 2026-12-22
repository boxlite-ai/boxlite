//! Verify the wire protocol against a recorded loopback server.
#[path = "../../http/tests/support/mod.rs"]
mod support;
use cp_commerce::{Allocation, Balance, ClosedPeriod, Commerce};
use cp_common::error::Kind;
use serde_json::{Value, json};
use std::sync::Arc;
use support::{Server, reply};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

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
async fn plan_reads_reflect_latest_response_without_caching_entitlements() -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};

    let revision = AtomicU64::new(0);
    let mut server = Server::start(move |request| match request.uri().path() {
        "/api/plan" => {
            let limit = revision.fetch_add(1, Ordering::SeqCst);
            reply(
                200,
                json!([{"id": "basic", "concurrencyLimit": limit}]).to_string(),
            )
        }
        "/api/organization/org%2Fone/plan" => reply(200, "{}"),
        _ => reply(404, ""),
    })
    .await;
    let client = client(&server);
    assert_eq!(client.plans().await?[0].concurrency_limit, Some(0));
    assert_eq!(client.plans().await?[0].concurrency_limit, Some(1));
    assert!(client.organization_plan("org/one").await?.is_none());
    for _ in 0..3 {
        assert_eq!(
            server.next().await.1.headers()["authorization"],
            "Bearer local-token"
        );
    }
    client.close().await?;
    Ok(())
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
