use super::*;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn runner_certificate_proof_plan_and_reports_must_all_agree() -> crate::service::tests::Test {
    use crate::recorder::{Server, reply};
    use crate::service::{
        Clients, Listeners,
        tests::{self, API, Issuer},
    };
    use cp_common::error::Kind;
    use cp_contracts::dispatch::{
        CapacityEvent, CapacityEventKind, ControlPlaneRequest, ReportCapacityEventsRequest,
        ReportImageDigestRequest, control_plane_request::Msg as Q,
        control_plane_response::Msg as R,
    };
    use cp_rpc::DispatchClient;
    use std::sync::Arc;
    let ca = Issuer::new()?;
    let dir = ca.api(120, 120)?;
    let mut config = tests::local(dir.path())?;
    let schema = tests::accounts::isolated_schema(&mut config).await?;
    let commerce = Server::start(|req| match req.uri().path() {
        "/plan" => reply(200, r#"[{"id":"basic","concurrencyLimit":32}]"#),
        "/internal/billing-states" => reply(200, "[]"),
        _ => reply(404, "{}"),
    })
    .await;
    config.public = commerce.url.clone();
    config.internal = commerce.url.clone();
    let id = Uuid::new_v4().as_u64_pair().0.to_string();
    let (mut google, port, key, claims) = google_server(&id).await;
    let (create, mut created) = tokio::sync::mpsc::unbounded_channel();
    let (inspect, mut inspected) = tokio::sync::mpsc::unbounded_channel();
    config.cloud_probe = Some(tests::CloudProbe {
        port,
        created: create,
        inspected: inspect,
    });
    let mut r = registration();
    r.runner_id = runner_id(&config.pool.env, PROJECT, ZONE, &id);
    r.identity_proof = sign(&key, &claims);
    let clients = Clients::connect(&config).await?;
    let original = created.try_recv()?;
    assert!(original.ptr_eq(&Arc::downgrade(&clients.cloud)));
    assert!(created.try_recv().is_err());
    // Both listeners run against the same isolated schema and unmodified pool.
    let job = Uuid::new_v4().to_string();
    let db = clients.db.pool();
    let mut spec = batch(&r);
    spec["request_id"] = json!(job);
    sqlx::query("INSERT INTO scaling_plan(plan_id,request_id,region_id,target_count,status,revision,env,pool_id,action,config_version,request_spec)
        VALUES('job',$1,$2,1,'submitting',1,'ultra',$3,'create',7,$4::text::jsonb)")
        .bind(job).bind(REGION).bind(pool().id()).bind(spec.to_string()).execute(db).await?;
    let mut peer = tests::local(dir.path())?;
    peer.pod = config.pod;
    peer.db = config.db.clone();
    peer.public = config.public.clone();
    peer.internal = config.internal.clone();
    assert_eq!(Arc::strong_count(&clients.cloud), 1);
    let (mut boxes, ingress) = config.boxes(&clients)?;
    assert_eq!(Arc::strong_count(&clients.cloud), 2);
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    boxes.observed = Some(tx);
    let servers = Listeners::bind(&boxes, ingress).await?;
    let http = ca.http(servers.https_addr())?;
    let api = format!("https://{API}:{}/v1", servers.https_addr().port());
    let request = http
        .delete(format!("{api}/boxes/000000000001"))
        .bearer_auth(&schema.writer);
    tests::accounts::expect_error(request, 403, "forbidden").await?;
    let https = seen.try_recv()?;
    assert!(Arc::ptr_eq(&https, boxes.test_core()));
    let (primary, cache, transport) = https.ops.test_quota().test_clients();
    assert!(Arc::ptr_eq(
        &primary.pool().connect_options(),
        &db.connect_options()
    ));
    assert!(Arc::ptr_eq(cache, &clients.cache));
    let connect = |name: &str| -> tests::Test<DispatchClient<ControlPlaneRequest>> {
        Ok(DispatchClient::authenticated(
            servers.reports_addr(),
            Default::default(),
            ca.client(name)?,
            API.into(),
        )?)
    };
    let call = |msg| ControlPlaneRequest { msg: Some(msg) };
    let register = || call(Q::RegisterRunner(r.clone()));
    let other = runner_id("ultra", PROJECT, ZONE, "991");
    for wrong in [
        API.into(),
        format!("{}.runner.stage.internal", r.runner_id),
        format!("{other}.runner.ultra.internal"),
    ] {
        assert!(connect(&wrong)?.call(register()).await.is_err());
    }
    let name = format!("{}.runner.ultra.internal", r.runner_id);
    let client = connect(&name)?;
    // The certificate and envelope match, but the valid signed proof is for another VM.
    let mut another = claims.clone();
    another["google"]["compute_engine"]["instance_id"] = json!("991");
    let mut mixed = r.clone();
    mixed.identity_proof = sign(&key, &another);
    let result = client.call(call(Q::RegisterRunner(mixed))).await?.msg;
    assert!(matches!(result,Some(R::Error(ref code)) if code=="runner_forbidden"));
    assert!(original.ptr_eq(&inspected.try_recv()?));
    assert_eq!(google.next().await.1.uri().path(), "/keys");
    let result = client.call(register()).await?.msg;
    assert!(
        matches!(result,Some(R::RegisterRunner(ref response)) if response.runner_id==r.runner_id),
        "{result:?}"
    );
    assert_eq!(google.next().await.1.uri().path(), "/keys");
    assert_eq!(google.next().await.1.uri().path(), "/token");
    assert!(original.ptr_eq(&inspected.try_recv()?));
    assert!(inspected.try_recv().is_err());
    assert!(created.try_recv().is_err());
    assert_eq!(
        google.next().await.1.uri().path(),
        "/projects/example-ultra/zones/us-east5-a/instances/ultra-next-job-0001"
    );
    // Even the first message after reconnect must match the certificate.
    // A gap can be reported but cannot advance the durable cursor.
    let report = |outer: &str, inner: &str| {
        call(Q::ReportCapacityEvents(ReportCapacityEventsRequest {
            runner_id: outer.into(),
            runner_process_id: r.runner_process_id.clone(),
            stream_epoch: 1,
            from_seq: 2,
            events: vec![CapacityEvent {
                event_seq: 2,
                runner_id: inner.into(),
                runner_process_id: r.runner_process_id.clone(),
                stream_epoch: 1,
                ledger_epoch: 1,
                org_id: Uuid::new_v4().to_string(),
                box_id: "0123456789ab".into(),
                operation_id: Uuid::new_v4().to_string(),
                attempt_no: 1,
                kind: CapacityEventKind::Occupy as i32,
                resources: r.physical,
                ..Default::default()
            }],
        }))
    };
    let renewed = connect(&name)?;
    assert!(renewed.call(report(&other, &other)).await.is_err());
    assert!(renewed.call(report(&r.runner_id, &other)).await.is_err());
    let result = renewed.call(report(&r.runner_id, &r.runner_id)).await?.msg;
    assert!(matches!(result,Some(R::ReportCapacityEvents(response))
        if response.ok && response.position.unwrap().acked_seq==0));
    let rpc = seen.try_recv()?;
    assert!(Arc::ptr_eq(&https, &rpc));
    assert!(std::ptr::eq(&https.scheduler, &rpc.scheduler));
    assert!(seen.try_recv().is_err());
    let response = http
        .get(format!("{api}/config"))
        .bearer_auth(&schema.writer)
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    // Equal Pod IDs and access to the same records cannot prove shared ownership.
    let duplicate = Clients::connect(&peer).await?;
    assert!(!Arc::ptr_eq(&duplicate.cache, &clients.cache));
    assert!(!Arc::ptr_eq(&duplicate.cloud, &clients.cloud));
    assert!(!Arc::ptr_eq(
        &duplicate.db.pool().connect_options(),
        &db.connect_options()
    ));
    // Identical endpoints and responses must not couple the two owners' shutdown.
    let independent = duplicate.commerce.client.clone();
    assert_eq!(independent.plans().await?[0].id, "basic");
    assert!(independent.billing_states().await?.is_empty());
    duplicate.shutdown().await?;
    assert_eq!(
        independent.plans().await.unwrap_err().kind(),
        Kind::Rejected
    );
    assert_eq!(
        independent.billing_states().await.unwrap_err().kind(),
        Kind::Rejected
    );
    assert_eq!(transport.plans().await?[0].id, "basic");
    assert!(transport.billing_states().await?.is_empty());
    let (second, _) = peer.boxes(&clients)?;
    assert!(!Arc::ptr_eq(&https, second.test_core()));
    assert!(!std::ptr::eq(
        &https.scheduler,
        &second.test_core().scheduler
    ));
    second.shutdown().await;
    let digest = |runner_id: String| {
        call(Q::ReportImageDigest(ReportImageDigestRequest {
            runner_id,
            runner_process_id: r.runner_process_id.clone(),
            image_digest: r.image_digest.clone(),
            ..Default::default()
        }))
    };
    assert!(renewed.call(digest(other)).await.is_err());
    // A matching peer reaches the service, which requires a current route.
    assert!(
        matches!(renewed.call(digest(r.runner_id.clone())).await?.msg,Some(R::Error(ref code)) if code=="scheduler_unavailable")
    );
    drop(servers);
    boxes.shutdown().await;
    clients.shutdown().await?;
    schema.cleanup().await?;
    Ok(())
}
