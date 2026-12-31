use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn an_expired_drain_cannot_stop_an_accepting_runner() -> Test {
    let rig = runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut writer = executor(&target, &ready);
    plan(&rig, &target, &writer.authority).await?;
    expire_plan(&rig, &target).await?;
    writer
        .requests
        .push(("drain/stop".into(), serde_json::to_vec(&target)?));
    let (boxes, api) = peer(&rig, writer.clone()).await?;
    response(
        api.post("drain/stop")
            .bearer_auth(&writer.token)
            .json(&target),
        409,
    )
    .await?;
    assert_eq!(
        rig.runner.progress().control.control_version,
        ready.0.control_rev
    );
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn the_primary_plan_and_the_live_runner_must_both_match() -> Test {
    let rig = runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut writer = executor(&target, &ready);
    let mut wrong = target.clone();
    wrong.runner_process_id = Uuid::new_v4().to_string();
    for input in [&target, &wrong] {
        writer
            .requests
            .push(("drain/stop".into(), serde_json::to_vec(input)?));
    }
    let (boxes, api) = peer(&rig, writer.clone()).await?;
    let request = || api.post("drain/stop").bearer_auth(&writer.token);
    response(request().json(&target), 409).await?;
    plan(&rig, &target, &writer.authority).await?;
    response(request().json(&wrong), 409).await?;
    let mut original = json!(target);
    for bad in [
        None,
        Some(json!(false)),
        Some(json!(1)),
        Some(json!("true")),
        Some(Value::Null),
    ] {
        if let Some(value) = bad {
            original["empty_only"] = value;
        }
        sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb WHERE plan_id=$2")
            .bind(original.to_string())
            .bind(&target.plan_id)
            .execute(rig.db.pool())
            .await?;
        response(request().json(&target), 409).await?;
    }
    original["empty_only"] = json!(true);
    for mark in [
        json!(false),
        json!(true),
        json!(1),
        json!("true"),
        Value::Null,
    ] {
        original["automatic"] = mark;
        sqlx::query("UPDATE scaling_plan SET request_spec=$1::text::jsonb WHERE plan_id=$2")
            .bind(original.to_string())
            .bind(&target.plan_id)
            .execute(rig.db.pool())
            .await?;
        response(request().json(&target), 409).await?;
    }
    sqlx::query("UPDATE scaling_plan SET request_spec=request_spec-'automatic' WHERE plan_id=$1")
        .bind(&target.plan_id)
        .execute(rig.db.pool())
        .await?;
    sqlx::query("UPDATE pool_control SET writer_term=$1 WHERE env=$2")
        .bind(Uuid::new_v4().to_string())
        .bind(&rig.cfg.environment)
        .execute(rig.db.pool())
        .await?;
    response(request().json(&target), 409).await?;
    assert_eq!(
        rig.fields(Key::Registration(&target.runner_id)).await?["control_rev"],
        "1"
    );
    assert_eq!(rig.runner.progress().event_seq, 0);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn box_credentials_never_authorize_private_runner_operations() -> Test {
    let rig = runner().await?;
    let api = Endpoint::start(&rig.api, &format!("api.{}.internal", rig.cfg.environment)).await?;
    let registration = Key::Registration(&rig.inventory.runner.runner_id);
    let before = rig.fields(registration).await?;
    let mut statuses = Vec::new();
    for action in [
        "drain/stop",
        "drain/inspect",
        "drain/resume",
        "drain/retire",
        "drain/removed",
        "release/inventory",
        "release/capacity",
        "release/stop",
        "release/probe",
        "release/resume",
        "release/verify-image",
    ] {
        let post = || api.post(action).json(&json!({}));
        response(post(), 401).await?;
        response(post().bearer_auth("owner").bearer_auth("owner"), 401).await?;
        let reply = post().bearer_auth("owner").send().await?;
        let status = reply.status().as_u16();
        let error: Value = reply.json().await?;
        statuses.push((status, error["code"].clone()));
    }
    assert_eq!(statuses, vec![(403, json!("plan_forbidden")); 11]);
    let after = rig
        .fields(Key::Registration(&rig.inventory.runner.runner_id))
        .await?;
    for field in ["control_rev", "draining", "drain_plan_id", "retiring"] {
        assert_eq!(before.get(field), after.get(field));
    }
    assert_eq!(rig.ledger().await?["holds"], "0");
    drop(api);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_grant_cannot_change_the_route_or_the_target_shape() -> Test {
    let (rig, _) = paused_runner().await?;
    let ready = native::observe(&rig, |(i, s, l)| {
        i.can_create(s, l, now()) && s.accepting_start
    })
    .await?;
    let target = Target::new(&Uuid::new_v4().to_string(), "host", &ready.0)?;
    let mut caller = executor(&target, &ready);
    plan(&rig, &target, &caller.authority).await?;
    let valid = serde_json::to_vec(&target)?;
    caller.requests.push(("drain/stop".into(), valid.clone()));
    let mut invalid = Vec::new();
    for (field, value) in [
        ("control_rev", json!("1")),
        ("control_rev", json!(0)),
        ("control_rev", json!(cp_contracts::types::MAX_LUA + 1)),
        ("vm_instance_id", json!("01")),
        ("operation_id", json!("injected")),
        ("delete_request_id", json!(target.plan_id)),
        ("empty_only", json!(true)),
        ("stage", json!("deleting")),
    ] {
        let mut v = json!(target);
        v[field] = value;
        invalid.push(serde_json::to_vec(&v)?);
    }
    let mut missing = json!(target);
    missing.as_object_mut().unwrap().remove("operation_id");
    invalid.push(serde_json::to_vec(&missing)?);
    let mut duplicate = valid[..valid.len() - 1].to_vec();
    duplicate.extend_from_slice(br#","control_rev":1}"#);
    invalid.push(duplicate);
    invalid.push(b"[]".to_vec());
    for body in &invalid {
        caller.requests.push(("drain/stop".into(), body.clone()));
    }
    let (boxes, api) = peer(&rig, caller.clone()).await?;
    let request = || api.post("drain/stop").bearer_auth(&caller.token);
    for body in invalid {
        response(
            request()
                .header("content-type", "application/json")
                .body(body),
            400,
        )
        .await?;
    }
    response(
        request().header("content-encoding", "gzip").json(&target),
        415,
    )
    .await?;
    response(
        request()
            .header("content-type", "text/plain")
            .body(valid.clone()),
        415,
    )
    .await?;
    response(
        request()
            .header("content-type", "application/json")
            .header("content-type", "application/json")
            .body(valid),
        400,
    )
    .await?;
    response(request().query(&[("mode", "other")]).json(&target), 400).await?;
    response(
        api.client
            .get(format!("{}/internal/runner/drain/stop", api.url))
            .bearer_auth(&caller.token),
        400,
    )
    .await?;
    for action in ["drain/resume", "release/stop", "drain/removed"] {
        response(
            api.post(action).bearer_auth(&caller.token).json(&target),
            403,
        )
        .await?;
    }
    assert_eq!(
        rig.fields(Key::Registration(&target.runner_id)).await?["control_rev"],
        "1"
    );
    assert_eq!(rig.ledger().await?["holds"], "0");
    assert_eq!(rig.runner.progress().event_seq, 0);
    let reply = response(request().json(&target), 200).await?;
    assert_eq!(reply["control_rev"], 2);
    drop(api);
    boxes.shutdown().await;
    rig.shutdown().await
}
