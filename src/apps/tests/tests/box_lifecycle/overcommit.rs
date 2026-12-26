use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn tag_multipliers_apply_to_net_capacity_and_preserve_existing_boxes_on_reduction() -> Test {
    let rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 2049,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(2),
    )
    .await?;
    // The fixed host sample consumes 500 mCPU and 512 MiB. With the tag
    // multipliers the limits are 3000 mCPU and floor(1537 × 1.5) = 2305 MiB.
    queue::grant_each_slice(&rig, 0).await?;
    let mut cfg = rig.cfg.clone();
    cfg.overcommit = cp_api::Overcommit {
        cpu_bps: 20_000,
        memory_bps: 15_000,
    };
    let (api, http) = rig.peer(cfg).await?;
    let url = format!("http://{}/v1/boxes", http.addr());
    let post = |path: &str| rig.client.post(format!("{url}{path}")).bearer_auth("owner");
    let create = |cpus: f64, mib: u32| {
        post("").json(&json!({"image":"alpine","cpus":cpus,"memory_mib":mib}))
    };
    response(create(2., 1024), 503).await?;
    response(create(1., 2049), 503).await?;
    let first = response(create(1.5, 1152), 201).await?;
    let a = first["box_id"].as_str().unwrap();
    response(create(1.501, 1153), 503).await?;
    response(create(1.5, 1154), 503).await?;
    let second = response(create(1.5, 1153), 201).await?;
    let b = second["box_id"].as_str().unwrap();
    response(post(&format!("/{a}/stop")), 200).await?;
    response(post(&format!("/{a}/start")), 200).await?;
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["allocated_cpu_milli"], "3000");
    assert_eq!(ledger["allocated_mem_mib"], "2305");
    assert_eq!(ledger["holds"], "0");
    http.shutdown().await?;
    api.shutdown().await;

    // Resume scheduling the same pool at 1×. Its current allocation already
    // exceeds the reduced budget, but both instances can still release it.
    let read = rig
        .client
        .get(format!("{}/{a}", rig.url()))
        .bearer_auth("owner");
    assert_eq!(response(read, 200).await?["status"], "running");
    let new_box = || rig.post("").json(&json!({"image":"alpine"}));
    response(new_box(), 503).await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "3000");
    response(rig.post(&format!("/{a}/stop")), 200).await?;
    let destroy = rig
        .client
        .delete(format!("{}/{b}?force=true", rig.url()))
        .bearer_auth("owner");
    response(destroy, 204).await?;
    assert_eq!(rig.ledger().await?["allocated_cpu_milli"], "0");
    response(new_box(), 201).await?;
    assert_eq!(rig.ledger().await?["allocated_mem_mib"], "1024");
    rig.shutdown().await
}
