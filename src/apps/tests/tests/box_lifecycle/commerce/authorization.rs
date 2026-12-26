use super::*;

async fn totals(rig: &Rig, version: u64) -> Test<(u64, u64, u64)> {
    let mut total = (0, 0, 0);
    for slice in queue_slices() {
        let row = rig.fields(Key::Quota(&slice, &rig.inventory.org)).await?;
        assert_eq!(row["quota_version"], version.to_string());
        assert_eq!(row["frozen"], "0");
        total.0 += row["granted"].parse::<u64>()?;
        total.1 += row["used"].parse::<u64>()?;
        total.2 += row["held"].parse::<u64>()?;
    }
    Ok(total)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn changing_the_plan_fences_an_old_pod_and_preserves_owners_across_slices() -> Test {
    let rig = pool().await?;
    entitlement(&rig, 9, 2).await?;
    let key = |slice| keys(&rig, slice).next().unwrap();
    let create = |url: String, k: String| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", k)
            .json(&json!({"image":"alpine"}))
    };
    let a = response(create(rig.url(), key("09")), 201).await?;
    let b = response(create(rig.url(), key("02")), 201).await?;
    assert_eq!(totals(&rig, 9).await?, (2, 2, 0));
    entitlement(&rig, 10, 1).await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let url = format!("http://{}/v1/boxes", http.addr());
    response(create(url.clone(), key("00")), 429).await?;
    assert_eq!(totals(&rig, 10).await?, (0, 2, 0));
    // The old Pod still has version 9 in process. It can only replay a winner.
    assert_eq!(response(create(rig.url(), key("09")), 201).await?, a);
    let remove = |v: &Value| {
        rig.client
            .delete(format!(
                "{}/{}?force=true",
                rig.url(),
                v["box_id"].as_str().unwrap()
            ))
            .bearer_auth("owner")
    };
    response(remove(&a), 204).await?;
    response(create(rig.url(), key("05")), 429).await?;
    assert_eq!(totals(&rig, 10).await?, (0, 1, 0));
    response(remove(&b), 204).await?;
    response(create(url, key("06")), 201).await?;
    assert_eq!(totals(&rig, 10).await?, (1, 1, 0));
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cold_pods_allocating_the_same_small_plan_cannot_multiply_the_grant() -> Test {
    let rig = pool().await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    entitlement(&rig, 9, 1).await?;
    let request = |url: String, k: &str| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", keys(&rig, k).next().unwrap())
            .json(&json!({"image":"alpine"}))
    };
    let (a, b) = tokio::try_join!(
        request(rig.url(), "01").send(),
        request(format!("http://{}/v1/boxes", http.addr()), "14").send(),
    )?;
    let mut codes = [a.status().as_u16(), b.status().as_u16()];
    codes.sort();
    assert_eq!(codes, [201, 429]);
    assert_eq!(totals(&rig, 9).await?, (1, 1, 0));
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn cold_subscriptions_converge_on_the_published_version() -> Test {
    let rig = pool().await?;
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    // No entitlement, catalog or slices. Both APIs have to load the plan.
    let request = |url: String, k: &str| {
        rig.client
            .post(url)
            .bearer_auth("owner")
            .header("Idempotency-Key", keys(&rig, k).next().unwrap())
            .json(&json!({"image":"alpine"}))
    };
    let (a, b) = tokio::try_join!(
        request(rig.url(), "02").send(),
        request(format!("http://{}/v1/boxes", http.addr()), "13").send(),
    )?;
    assert_eq!([a.status().as_u16(), b.status().as_u16()], [201, 201]);
    let row = rig.fields(Key::Entitlements(&rig.inventory.org)).await?;
    let control = format!(
        "{}:authorization",
        Key::Quota("00", &rig.inventory.org).name(&rig.cfg.environment)?
    );
    let mut cache = rig.redis.clone();
    let state: cp_contracts::redis::Fields = cache.hgetall(control).await?;
    assert_eq!(state.get("issued"), Some(&row["quota_version"]));
    assert_eq!(state.get("version"), Some(&row["quota_version"]));
    assert_eq!(
        totals(&rig, row["quota_version"].parse()?).await?,
        (1000, 2, 0)
    );
    http.shutdown().await?;
    peer.shutdown().await;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn late_http_loader_reads_the_authorization_published_by_a_peer() -> Test {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    let mut rig = pool().await?;
    let cache = rig
        .commerce
        .clone()
        .with_shared_cache(rig.cache.clone(), &rig.cfg.environment)?;
    cache.plans().await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let delayed = cp_api::commerce::Commerce::new(
        &format!("http://{}", listener.local_addr()?),
        &rig.plans.url,
        std::sync::Arc::new(|| Ok("loopback".into())),
        Default::default(),
    )?;
    let primary = std::mem::replace(&mut rig.commerce, delayed);
    let (peer, http) = rig.peer(rig.cfg.clone()).await?;
    let create = rig
        .client
        .post(format!("http://{}/v1/boxes", http.addr()))
        .bearer_auth("owner")
        .json(&json!({"image":"alpine"}))
        .send();
    let version = cp_contracts::types::MAX_LUA - 1;
    let publish = async {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert!(line.starts_with("GET /organization/"));
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await?, 0);
        }
        entitlement(&rig, version, 0).await?;
        let payload = r#"{"plan":{"planId":"pro","entitlements":"active"}}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        reader.into_inner().write_all(reply.as_bytes()).await?;
        Test::Ok(())
    };
    let (reply, done) = tokio::join!(
        create,
        tokio::time::timeout(Duration::from_secs(3), publish)
    );
    done??;
    assert_eq!(reply?.status().as_u16(), 429);
    assert_eq!(totals(&rig, version).await?, (0, 0, 0));
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 0);
    http.shutdown().await?;
    peer.shutdown().await;
    primary.close().await?;
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn five_cold_pods_exhaust_small_plans_across_disjoint_slices() -> Test {
    for free in [0u64, 1, 2] {
        let rig = pool().await?;
        entitlement(&rig, 9, free).await?;
        let mut peers = Vec::new();
        let mut urls = vec![rig.url()];
        for _ in 1..5 {
            let pair = rig.peer(rig.cfg.clone()).await?;
            urls.push(format!("http://{}/v1/boxes", pair.1.addr()));
            peers.push(pair);
        }
        // Grants cannot satisfy two of these slices on the first distribution.
        let requests = urls
            .into_iter()
            .zip(["00", "03", "06", "09", "12"])
            .map(|(url, slice)| {
                rig.client
                    .post(url)
                    .bearer_auth("owner")
                    .header("Idempotency-Key", keys(&rig, slice).next().unwrap())
                    .json(&json!({"image":"alpine"}))
                    .send()
            });
        let replies = futures::future::try_join_all(requests).await?;
        let mut codes = replies
            .iter()
            .map(|r| r.status().as_u16())
            .collect::<Vec<_>>();
        codes.sort();
        let expected = (0..5)
            .map(|i| if i < free { 201 } else { 429 })
            .collect::<Vec<_>>();
        assert_eq!(codes, expected, "limit {free}");
        assert_eq!(totals(&rig, 9).await?, (free, free, 0));
        assert_eq!(rig.runtime.starts.load(Ordering::Relaxed) as u64, free);
        for (api, http) in peers {
            http.shutdown().await?;
            api.shutdown().await;
        }
        rig.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn resuming_an_interrupted_publication_repairs_an_already_open_slice() -> Test {
    let rig = pool().await?;
    entitlement(&rig, 9, 1).await?;
    let create = |bucket| {
        rig.post("")
            .header("Idempotency-Key", keys(&rig, bucket).next().unwrap())
            .json(&json!({"image":"alpine"}))
    };
    response(create("10"), 201).await?;
    let quota = |bucket| Key::Quota(bucket, &rig.inventory.org).name(&rig.cfg.environment);
    let mut cache = rig.redis.clone();
    // All grants were installed, but the publisher exited before finish.
    let control = format!("{}:authorization", quota("00")?);
    cache.hset::<_, _, _, ()>(&control, "ready", 0).await?;
    assert_eq!(cache.hdel::<_, _, u64>(quota("10")?, "used").await?, 1);
    response(create("11"), 429).await?;
    assert_eq!(totals(&rig, 9).await?, (1, 1, 0));
    assert_eq!(cache.hget::<_, _, u64>(&control, "ready").await?, 1);
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 1);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn four_disjoint_slices_can_admit_four_candidates() -> Test {
    let rig = pool().await?;
    entitlement(&rig, 9, 4).await?;
    // Requests land four slices apart. A distribution can serve all of
    // them even if the first publisher has only one local candidate.
    let post = |slice| {
        rig.post("")
            .header("Idempotency-Key", keys(&rig, slice).next().unwrap())
            .json(&json!({"image":"alpine"}))
            .send()
    };
    let (a, b, c, d) = tokio::try_join!(post("00"), post("04"), post("08"), post("12"))?;
    assert_eq!([a, b, c, d].map(|r| r.status().as_u16()), [201; 4]);
    assert_eq!(totals(&rig, 9).await?, (4, 4, 0));
    assert_eq!(rig.runtime.starts.load(Ordering::Relaxed), 4);
    rig.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn every_autoscaler_slice_can_settle_and_return_the_last_grant() -> Test {
    let rig = pool().await?;
    entitlement(&rig, 9, 1).await?;
    for slice in queue_slices() {
        let key = keys(&rig, &slice).next().unwrap();
        let id = operation_id(&rig.inventory.org, "owner", Some(&key))?;
        let created = response(
            rig.post("")
                .header("Idempotency-Key", key)
                .json(&json!({"image":"alpine"})),
            201,
        )
        .await?;
        let record = rig.fields(Key::Operation(&slice, &id)).await?;
        assert!(!record.is_empty(), "missing operation in slice {slice}");
        check_counts(&rig, &slice, 1, 0).await?;
        let box_id = created["box_id"].as_str().unwrap();
        response(
            rig.client
                .delete(format!("{}/{box_id}?force=true", rig.url()))
                .bearer_auth("owner"),
            204,
        )
        .await?;
        check_counts(&rig, &slice, 0, 0).await?;
    }
    assert_eq!(totals(&rig, 9).await?, (1, 0, 0));
    rig.shutdown().await
}
