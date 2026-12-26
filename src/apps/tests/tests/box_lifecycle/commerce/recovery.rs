use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_lost_counter_rebuilds_both_an_accepted_hold_and_a_stopped_owner() -> Test {
    let rig = pool().await?;
    plan(&rig, "11", 1).await?;
    let org = &rig.inventory.org;
    let name = Key::Quota("11", org).name(&rig.cfg.environment)?;
    let mut ids = keys(&rig, "11");
    let create = |k: String| {
        rig.post("")
            .header("Idempotency-Key", k)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send(true)?;
    let first = tokio::spawn(response(create(ids.next().unwrap()), 201));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let mut cache = rig.redis.clone();
    check_counts(&rig, "11", 0, 1).await?;
    cache.hdel::<_, _, ()>(&name, "held").await?;
    cache.del::<_, ()>(&format!("{name}:held")).await?;
    response(create(ids.next().unwrap()), 429).await?;
    check_counts(&rig, "11", 0, 1).await?;
    // A restored zero is also wrong when the operation receipt survived.
    cache.hset::<_, _, _, ()>(&name, "held", 0).await?;
    cache.del::<_, ()>(&format!("{name}:held")).await?;
    let contender = tokio::spawn(create(ids.next().unwrap()).send());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !contender.is_finished() && rig.runtime.starts.load(Ordering::Relaxed) == 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    rig.runtime.blocked.send(false)?;
    assert_eq!(contender.await??.status().as_u16(), 429);
    let owner = first.await??;
    let id = owner["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    cache.del::<_, ()>(&name).await?;
    cache.del::<_, ()>(&format!("{name}:used")).await?;
    response(create(ids.next().unwrap()), 429).await?;
    check_counts(&rig, "11", 1, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    drop(ids);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn lost_counts_during_settlement_heal_without_a_new_admission() -> Test {
    let rig = pool().await?;
    plan(&rig, "13", 1).await?;
    let name = Key::Quota("13", &rig.inventory.org).name(&rig.cfg.environment)?;
    let key = keys(&rig, "13").next().unwrap();
    rig.runtime.blocked.send(true)?;
    let create = tokio::spawn(response(
        rig.post("")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"})),
        201,
    ));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let mut cache = rig.redis.clone();
    cache.hdel::<_, _, ()>(&name, "held").await?;
    cache.del::<_, ()>(format!("{name}:held")).await?;
    cache
        .del::<_, ()>(Key::Entitlements(&rig.inventory.org).name(&rig.cfg.environment)?)
        .await?;
    rig.runtime.blocked.send(false)?;
    let owner = create.await??;
    let id = owner["box_id"].as_str().unwrap();
    check_counts(&rig, "13", 1, 0).await?;
    cache.del::<_, ()>(&name).await?;
    cache.del::<_, ()>(format!("{name}:used")).await?;
    response(
        rig.client
            .delete(format!("{}/{id}?force=true", rig.url()))
            .bearer_auth("owner"),
        204,
    )
    .await?;
    check_counts(&rig, "13", 0, 0).await?;
    assert!(
        rig.fields(Key::Entitlements(&rig.inventory.org))
            .await?
            .is_empty()
    );
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn missing_operation_evidence_blocks_admission_until_the_hold_is_verified() -> Test {
    let rig = pool().await?;
    plan(&rig, "07", 2).await?;
    let org = &rig.inventory.org;
    let env = &rig.cfg.environment;
    let mut keys = keys(&rig, "07");
    let first = keys.next().unwrap();
    let other = keys.next().unwrap();
    let id = operation_id(org, "owner", Some(&first))?;
    let operation = Key::Operation("07", &id).name(env)?;
    let quota = Key::Quota("07", org).name(env)?;
    let create = |key: &str| {
        rig.post("")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send(true)?;
    let held = tokio::spawn(response(create(&first), 201));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let mut cache = rig.redis.clone();
    let data: String = cache.hget(&operation, "data").await?;
    cache.hdel::<_, _, ()>(&operation, "data").await?;
    cache.hdel::<_, _, ()>(&quota, "held").await?;
    assert_eq!(
        response(create(&other), 503).await?["code"],
        "commerce_unavailable"
    );
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    assert_eq!(
        cache
            .hget::<_, _, String>(
                format!("{quota}:held"),
                serde_json::from_str::<Value>(&data)?["box_id"]
                    .as_str()
                    .unwrap()
            )
            .await?,
        id
    );
    cache.hset::<_, _, _, ()>(&operation, "data", data).await?;
    rig.runtime.blocked.send(false)?;
    held.await??;
    check_counts(&rig, "07", 1, 0).await?;
    response(create(&other), 201).await?;
    check_counts(&rig, "07", 2, 0).await?;
    drop(keys);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn surviving_operation_prevents_reissuing_a_lost_slice() -> Test {
    let rig = pool().await?;
    plan(&rig, "13", 1).await?;
    let org = &rig.inventory.org;
    let env = &rig.cfg.environment;
    let quota = Key::Quota("13", org).name(env)?;
    let mut ids = keys(&rig, "13");
    let key = ids.next().unwrap();
    let op = operation_id(org, "owner", Some(&key))?;
    let create = |key: &str| {
        rig.post("")
            .header("Idempotency-Key", key)
            .json(&json!({"image":"alpine"}))
    };
    rig.runtime.blocked.send(true)?;
    let first = tokio::spawn(create(&key).send());
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let mut cache = rig.redis.clone();
    let pending = format!("{quota}:pending");
    for name in [&quota, &format!("{quota}:held"), &pending] {
        assert_eq!(cache.del::<_, u64>(name).await?, 1);
    }
    assert_eq!(
        rig.fields(Key::Operation("13", &op)).await?["quota_hold_id"],
        op
    );
    let second = tokio::spawn(create(&ids.next().unwrap()).send());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !second.is_finished() && rig.runtime.starts.load(Ordering::Relaxed) == 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    rig.runtime.blocked.send(false)?;
    let (a, b) = tokio::join!(first, second);
    assert_eq!(b??.status().as_u16(), 429);
    assert_eq!(a??.status().as_u16(), 201);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    check_counts(&rig, "13", 1, 0).await?;
    assert_eq!(cache.hlen::<_, u64>(&pending).await?, 0);
    drop(ids);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn partial_index_loss_retains_every_hold_in_the_affected_organization() -> Test {
    let rig = pool().await?;
    plan(&rig, "12", 2).await?;
    let org = &rig.inventory.org;
    let env = &rig.cfg.environment;
    let quota = Key::Quota("12", org).name(env)?;
    let mut ids = keys(&rig, "12");
    let first = ids.next().unwrap();
    let op = operation_id(org, "owner", Some(&first))?;
    let other_key = (1..)
        .map(|n| Uuid::from_u128(n).to_string())
        .find(|k| {
            operation_id(&rig.inventory.other, "other", Some(k))
                .is_ok_and(|v| operation_slice(&v) == "12")
        })
        .unwrap();
    let other_op = operation_id(&rig.inventory.other, "other", Some(&other_key))?;
    let start = |token: &str, key: &str| {
        tokio::spawn(
            rig.client
                .post(rig.url())
                .bearer_auth(token)
                .header("Idempotency-Key", key)
                .json(&json!({"image":"alpine"}))
                .send(),
        )
    };
    rig.runtime.blocked.send(true)?;
    let accepted = [
        start("owner", &first),
        start("owner", &ids.next().unwrap()),
        start("other", &other_key),
    ];
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 3)
        .await?;
    let mut cache = rig.redis.clone();
    let pending = format!("{quota}:pending");
    cache.del::<_, ()>(&quota).await?;
    cache.del::<_, ()>(format!("{quota}:held")).await?;
    assert_eq!(cache.hdel::<_, _, u64>(&pending, &op).await?, 1);
    let operation = Key::Operation("12", &op).name(env)?;
    let other = Key::Operation("12", &other_op).name(env)?;
    let data: String = cache.hget(&operation, "data").await?;
    let unrelated: String = cache.hget(&other, "data").await?;
    cache.hdel::<_, _, ()>(&operation, "data").await?;
    cache.hdel::<_, _, ()>(&other, "data").await?;
    let contender = start("owner", &ids.next().unwrap());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !contender.is_finished() && rig.runtime.starts.load(Ordering::Relaxed) == 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 3);
    assert_eq!(contender.await??.status().as_u16(), 503);
    cache.hset::<_, _, _, ()>(&operation, "data", data).await?;
    assert_eq!(
        start("owner", &ids.next().unwrap())
            .await??
            .status()
            .as_u16(),
        429
    );
    check_counts(&rig, "12", 0, 2).await?;
    assert_eq!(cache.hlen::<_, u64>(&pending).await?, 2);
    cache.hset::<_, _, _, ()>(&other, "data", unrelated).await?;
    rig.runtime.blocked.send(false)?;
    for task in accepted {
        assert_eq!(task.await??.status().as_u16(), 201);
    }
    check_counts(&rig, "12", 2, 0).await?;
    let other_counts = rig.fields(Key::Quota("12", &rig.inventory.other)).await?;
    assert_eq!(other_counts["used"], "1");
    drop(ids);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_restored_zero_cannot_hide_a_committed_owner() -> Test {
    let rig = pool().await?;
    plan(&rig, "10", 1).await?;
    let mut ids = keys(&rig, "10");
    let mut create = || {
        rig.post("")
            .header("Idempotency-Key", ids.next().unwrap())
            .json(&json!({"image":"alpine"}))
    };
    let first = response(create(), 201).await?;
    let id = first["box_id"].as_str().unwrap();
    response(rig.post(&format!("/{id}/stop")), 200).await?;
    let quota = Key::Quota("10", &rig.inventory.org).name(&rig.cfg.environment)?;
    let mut cache = rig.redis.clone();
    assert_eq!(cache.del::<_, u64>(format!("{quota}:used")).await?, 1);
    cache.hset::<_, _, _, ()>(&quota, "used", 0).await?;
    response(create(), 429).await?;
    check_counts(&rig, "10", 1, 0).await?;
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    drop(ids);
    rig.shutdown().await
}
