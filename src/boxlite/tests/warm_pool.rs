//! Integration tests and cold-vs-warm benchmark for the runtime warm VM pool.

mod common;

use boxlite::runtime::options::{BoxOptions, BoxliteOptions, NetworkSpec, RootfsSpec};
use boxlite::{BoxCommand, BoxliteError, BoxliteRuntime, LiteBox, WarmPoolOptions};
use futures::StreamExt;
use std::path::Path;
use std::time::{Duration, Instant};

const TEST_IMAGE: &str = "alpine:3.21";

fn eligible_box_opts() -> BoxOptions {
    BoxOptions {
        cpus: Some(2.0),
        memory_mib: Some(512),
        rootfs: RootfsSpec::Image(TEST_IMAGE.into()),
        network: NetworkSpec::Enabled {
            allow_net: Vec::new(),
        },
        auto_delete: Some(0),
        ..Default::default()
    }
}

async fn exec_stdout(handle: &LiteBox, cmd: BoxCommand) -> String {
    let mut execution = handle.exec(cmd).await.expect("exec failed");
    let mut stdout = String::new();
    if let Some(mut stream) = execution.stdout() {
        while let Some(chunk) = stream.next().await {
            stdout.push_str(&chunk);
        }
    }
    let result = execution.wait().await.expect("wait failed");
    assert_eq!(result.exit_code, 0, "command exited with non-zero status");
    stdout
}

async fn wait_until<F, Fut>(timeout: Duration, interval: Duration, mut pred: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if pred().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(interval).await;
    }
}

fn dir_entry_names(dir: &Path) -> Vec<String> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read_dir
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

fn find_claimed_carrier_dir(warm_vms_dir: &Path, box_id: &str) -> Option<std::path::PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(warm_vms_dir) else {
        return None;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(path.join(".claimed_by"))
            && content.trim() == box_id
        {
            return Some(path);
        }
    }
    None
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    assert!(!samples.is_empty());
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

// ============================================================================
// NON-VM INTEGRATION TESTS
// ============================================================================

#[tokio::test]
async fn warm_pool_disabled_by_default_zero_regression() {
    let home = boxlite_test_utils::home::PerTestBoxHome::isolated();
    let options = BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    };
    assert_eq!(options.warm_pool, None);

    let runtime = common::non_vm_runtime(options).expect("create runtime with default options");
    assert!(
        !home.path.join("warm_vms").exists(),
        "warm_vms/ must not be created when warm_pool is None"
    );

    let metrics = runtime.metrics().await.expect("query runtime metrics");
    assert_eq!(metrics.warm_pool_hits_total(), 0);
    assert_eq!(metrics.warm_pool_misses_total(), 0);
    assert_eq!(metrics.warm_pool_fallbacks_total(), 0);
    assert_eq!(metrics.warm_pool_size(), 0);
    assert_eq!(metrics.warm_pool_evictions_total(), 0);

    runtime.shutdown(Some(5)).await.expect("shutdown runtime");
    assert!(
        !home.path.join("warm_vms").exists(),
        "warm_vms/ must remain absent after shutdown"
    );
}

#[tokio::test]
async fn warm_pool_invalid_options_rejected_without_creating_home_dir() {
    let temp = tempfile::tempdir().expect("create temp parent");
    let invalid_cases = [
        WarmPoolOptions {
            target_size: 0,
            ..Default::default()
        },
        WarmPoolOptions {
            target_size: 4,
            max_total_size: 2,
            ..Default::default()
        },
        WarmPoolOptions {
            idle_ttl: Duration::ZERO,
            ..Default::default()
        },
        WarmPoolOptions {
            max_concurrent_warms: 0,
            ..Default::default()
        },
    ];

    for (idx, warm_pool) in invalid_cases.into_iter().enumerate() {
        let home_dir = temp.path().join(format!("uncreated-home-{idx}"));
        let err = match common::non_vm_runtime(BoxliteOptions {
            home_dir: home_dir.clone(),
            image_registries: common::test_registries(),
            warm_pool: Some(warm_pool.clone()),
            ..Default::default()
        }) {
            Ok(_) => panic!("invalid warm pool options must fail runtime initialization"),
            Err(err) => err,
        };

        assert!(
            matches!(err, BoxliteError::Config(_)),
            "expected Config error for {warm_pool:?}, got {err:?}"
        );
        assert!(
            !home_dir.exists(),
            "home_dir {} must not be created on invalid warm_pool config",
            home_dir.display()
        );
    }
}

// ============================================================================
// REAL KVM E2E TESTS (RUN ON LINUX/KVM HOSTS)
// ============================================================================

#[tokio::test]
async fn warm_pool_hit_env_isolation_outbound_and_persistence() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        warm_pool: Some(WarmPoolOptions {
            target_size: 1,
            max_total_size: 2,
            idle_ttl: Duration::from_secs(300),
            max_concurrent_warms: 1,
        }),
        ..Default::default()
    })
    .expect("create runtime with warm pool");

    runtime
        .images()
        .expect("images handle")
        .pull(TEST_IMAGE)
        .await
        .expect("pull test image");

    // 1. First eligible start misses the empty pool and triggers background warming.
    let warmup = runtime
        .create(eligible_box_opts(), None)
        .await
        .expect("create warmup box");
    warmup.start().await.expect("start warmup box");
    let metrics = runtime.metrics().await.expect("metrics after warmup");
    assert_eq!(
        metrics.warm_pool_misses_total(),
        1,
        "first start should record exactly 1 warm pool miss"
    );
    assert_eq!(
        metrics.warm_pool_hits_total(),
        0,
        "first start must not record a hit"
    );
    let warmup_id = warmup.id().clone();
    warmup.stop().await.expect("stop warmup box");
    runtime
        .remove(warmup_id.as_str(), false)
        .await
        .expect("remove warmup box");

    // 2. Wait for background warming to populate at least one idle warm VM.
    let warmed = wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let rt = &runtime;
        async move {
            rt.metrics()
                .await
                .map(|m| m.warm_pool_size() >= 1)
                .unwrap_or(false)
        }
    })
    .await;
    assert!(warmed, "warm pool should populate at least 1 idle warm VM");

    // 3. Second eligible start claims the warm VM with business env injected in Stage 2.
    let mut hit_opts = eligible_box_opts();
    hit_opts.env = vec![("WARM_POOL_SECRET_ENV".into(), "hello-stage2".into())];
    let hit_box = runtime
        .create(hit_opts, None)
        .await
        .expect("create hit box");
    let hit_id = hit_box.id().clone();
    hit_box.start().await.expect("start hit box");

    let metrics = runtime.metrics().await.expect("metrics after hit");
    assert_eq!(
        metrics.warm_pool_hits_total(),
        1,
        "second start should record exactly 1 warm pool hit"
    );
    assert_eq!(
        metrics.warm_pool_misses_total(),
        1,
        "second start must not add another miss"
    );
    assert_eq!(
        metrics.warm_pool_fallbacks_total(),
        0,
        "eligible warm hit must not increment fallbacks"
    );

    // Verify business env is visible inside the container and absent from /proc/cmdline.
    let env_val = exec_stdout(
        &hit_box,
        BoxCommand::new("sh").args(["-c", "printf '%s' \"$WARM_POOL_SECRET_ENV\""]),
    )
    .await;
    assert_eq!(env_val, "hello-stage2");

    let cmdline = exec_stdout(&hit_box, BoxCommand::new("cat").arg("/proc/cmdline")).await;
    assert!(
        !cmdline.contains("WARM_POOL_SECRET_ENV") && !cmdline.contains("hello-stage2"),
        "business env must not leak into kernel /proc/cmdline: {cmdline}"
    );

    // Verify runtime carrier directory exists under warm_vms/ while box disk is not archived yet.
    let warm_vms_dir = home.path.join("warm_vms");
    let claimed_carrier = find_claimed_carrier_dir(&warm_vms_dir, hit_id.as_str())
        .expect("running warm-hit box must have a claimed carrier under warm_vms/");
    let archived_disk = home
        .path
        .join("boxes")
        .join(hit_id.as_str())
        .join("disks")
        .join("disk.qcow2");
    assert!(
        !archived_disk.exists(),
        "boxes/{{id}}/disks/disk.qcow2 must not exist before stop-time archival"
    );

    // Write a persistent file inside the container before stopping.
    exec_stdout(
        &hit_box,
        BoxCommand::new("sh").args([
            "-c",
            "printf 'persisted-across-stop' > /root/warm-pool-persist.txt && sync",
        ]),
    )
    .await;

    // 4. Stop box and verify disk archival and claimed carrier cleanup.
    hit_box.stop().await.expect("stop hit box");
    assert!(
        archived_disk.exists(),
        "stop() must archive disk.qcow2 into boxes/{{id}}/disks/"
    );
    assert!(
        !claimed_carrier.exists(),
        "claimed carrier {} must be removed after stop-time archival",
        claimed_carrier.display()
    );

    // 5. Restart the stopped box and confirm persistent data survived archival.
    let restarted = runtime
        .get(hit_id.as_str())
        .await
        .expect("get stopped box")
        .expect("box should still exist after stop");
    restarted.start().await.expect("restart archived box");
    let persisted = exec_stdout(
        &restarted,
        BoxCommand::new("cat").arg("/root/warm-pool-persist.txt"),
    )
    .await;
    assert_eq!(persisted, "persisted-across-stop");

    restarted.stop().await.expect("stop restarted box");
    runtime
        .remove(hit_id.as_str(), false)
        .await
        .expect("remove hit box");

    // Ensure at least one idle warm VM is replenished before shutdown so drain is exercised.
    let replenished = wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let rt = &runtime;
        async move {
            rt.metrics()
                .await
                .map(|m| m.warm_pool_size() >= 1)
                .unwrap_or(false)
        }
    })
    .await;
    assert!(
        replenished,
        "warm pool should replenish before shutdown drain verification"
    );

    let pre_shutdown = runtime.metrics().await.expect("metrics before shutdown");
    let size_before_shutdown = pre_shutdown.warm_pool_size();
    let evictions_before_shutdown = pre_shutdown.warm_pool_evictions_total();
    assert!(size_before_shutdown >= 1);

    runtime.shutdown(Some(10)).await.expect("shutdown runtime");
    let post_shutdown = runtime.metrics().await.expect("metrics after shutdown");
    assert_eq!(post_shutdown.warm_pool_size(), 0);
    assert_eq!(
        post_shutdown.warm_pool_evictions_total(),
        evictions_before_shutdown + size_before_shutdown,
        "shutdown drain must evict all remaining idle warm VMs"
    );
    assert!(
        dir_entry_names(&warm_vms_dir).is_empty(),
        "warm_vms/ must be empty after runtime shutdown"
    );
}

#[tokio::test]
async fn warm_pool_incompatible_options_transparent_fallback() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        warm_pool: Some(WarmPoolOptions::default()),
        ..Default::default()
    })
    .expect("create runtime with warm pool");

    runtime
        .images()
        .expect("images handle")
        .pull(TEST_IMAGE)
        .await
        .expect("pull test image");

    let incompatible_cases = [
        (
            "detach=true",
            BoxOptions {
                detach: true,
                ..eligible_box_opts()
            },
        ),
        (
            "network=Disabled",
            BoxOptions {
                network: NetworkSpec::Disabled,
                ..eligible_box_opts()
            },
        ),
        (
            "fractional cpus",
            BoxOptions {
                cpus: Some(1.5),
                ..eligible_box_opts()
            },
        ),
    ];

    for (label, opts) in incompatible_cases {
        let before = runtime
            .metrics()
            .await
            .expect("metrics before")
            .warm_pool_fallbacks_total();
        let handle = runtime
            .create(opts, None)
            .await
            .unwrap_or_else(|e| panic!("create {label}: {e}"));
        let box_id = handle.id().clone();
        handle
            .start()
            .await
            .unwrap_or_else(|e| panic!("start {label}: {e}"));

        let after = runtime
            .metrics()
            .await
            .expect("metrics after")
            .warm_pool_fallbacks_total();
        assert_eq!(
            after,
            before + 1,
            "{label} should transparently fall back and increment warm_pool_fallbacks_total"
        );

        exec_stdout(&handle, BoxCommand::new("true")).await;
        handle.stop().await.expect("stop box");
        runtime
            .remove(box_id.as_str(), false)
            .await
            .expect("remove box");
    }

    runtime.shutdown(Some(10)).await.expect("shutdown runtime");
}

#[tokio::test]
async fn warm_pool_ttl_eviction_and_shutdown_drain() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        warm_pool: Some(WarmPoolOptions {
            target_size: 1,
            max_total_size: 2,
            idle_ttl: Duration::from_secs(2),
            max_concurrent_warms: 1,
        }),
        ..Default::default()
    })
    .expect("create runtime with short TTL warm pool");

    runtime
        .images()
        .expect("images handle")
        .pull(TEST_IMAGE)
        .await
        .expect("pull test image");

    // Trigger warming via an eligible start.
    let warmup = runtime
        .create(eligible_box_opts(), None)
        .await
        .expect("create warmup box");
    let warmup_id = warmup.id().clone();
    warmup.start().await.expect("start warmup box");
    warmup.stop().await.expect("stop warmup box");
    runtime
        .remove(warmup_id.as_str(), false)
        .await
        .expect("remove warmup box");

    let warmed = wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let rt = &runtime;
        async move {
            rt.metrics()
                .await
                .map(|m| m.warm_pool_size() >= 1)
                .unwrap_or(false)
        }
    })
    .await;
    assert!(warmed, "warm pool should warm at least 1 idle VM");

    // Wait for TTL reaper to evict the expired idle carrier.
    let evicted = wait_until(Duration::from_secs(20), Duration::from_millis(200), || {
        let rt = &runtime;
        async move {
            rt.metrics()
                .await
                .map(|m| m.warm_pool_evictions_total() >= 1)
                .unwrap_or(false)
        }
    })
    .await;
    assert!(
        evicted,
        "short idle_ttl should trigger eviction and increment warm_pool_evictions_total"
    );

    runtime.shutdown(Some(10)).await.expect("shutdown runtime");
    assert_eq!(
        runtime.metrics().await.expect("metrics").warm_pool_size(),
        0,
        "warm_pool_size must be 0 after shutdown"
    );
    assert!(
        dir_entry_names(&home.path.join("warm_vms")).is_empty(),
        "warm_vms/ must be empty after shutdown"
    );
}

#[tokio::test]
#[ignore = "KVM cold-vs-warm latency benchmark; run explicitly with --ignored --nocapture"]
async fn warm_pool_cold_vs_warm_benchmark() {
    const ITERATIONS: usize = 10;
    const TARGET_SIZE: usize = 2;

    // ------------------------------------------------------------------------
    // Cold baseline (warm_pool: None)
    // ------------------------------------------------------------------------
    let cold_home = boxlite_test_utils::home::PerTestBoxHome::new();
    let cold_rt = BoxliteRuntime::new(BoxliteOptions {
        home_dir: cold_home.path.clone(),
        image_registries: common::test_registries(),
        warm_pool: None,
        ..Default::default()
    })
    .expect("create cold runtime");
    cold_rt
        .images()
        .expect("images handle")
        .pull(TEST_IMAGE)
        .await
        .expect("pre-pull image for cold baseline");

    // Discard 1 cold warmup run so one-time base disk creation does not skew cold timings.
    let cold_warmup = cold_rt
        .create(eligible_box_opts(), None)
        .await
        .expect("create cold warmup box");
    let cold_warmup_id = cold_warmup.id().clone();
    cold_warmup.start().await.expect("start cold warmup box");
    exec_stdout(&cold_warmup, BoxCommand::new("true")).await;
    cold_warmup.stop().await.expect("stop cold warmup box");
    cold_rt
        .remove(cold_warmup_id.as_str(), false)
        .await
        .expect("remove cold warmup box");

    let mut cold_ms = Vec::with_capacity(ITERATIONS);
    println!("\n=== Cold baseline (warm_pool: None, n={ITERATIONS}, 1 warmup discarded) ===");
    for i in 0..ITERATIONS {
        let handle = cold_rt
            .create(eligible_box_opts(), None)
            .await
            .expect("create cold box");
        let box_id = handle.id().clone();
        let t0 = Instant::now();
        handle.start().await.expect("start cold box");
        exec_stdout(&handle, BoxCommand::new("true")).await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let bm = handle.metrics().await.expect("box metrics");
        println!(
            "  cold[{i:02}]: total={elapsed_ms:7.1}ms | image_prep={}ms guest_boot={}ms container_init={}ms",
            bm.stage_image_prepare_ms.unwrap_or(0),
            bm.guest_boot_duration_ms.unwrap_or(0),
            bm.stage_container_init_ms.unwrap_or(0),
        );
        cold_ms.push(elapsed_ms);
        handle.stop().await.expect("stop cold box");
        cold_rt
            .remove(box_id.as_str(), false)
            .await
            .expect("remove cold box");
    }
    cold_rt.shutdown(Some(10)).await.expect("shutdown cold rt");

    // ------------------------------------------------------------------------
    // Warm pool experiment (target_size: 2)
    // ------------------------------------------------------------------------
    let warm_home = boxlite_test_utils::home::PerTestBoxHome::new();
    let warm_rt = BoxliteRuntime::new(BoxliteOptions {
        home_dir: warm_home.path.clone(),
        image_registries: common::test_registries(),
        warm_pool: Some(WarmPoolOptions {
            target_size: TARGET_SIZE,
            ..Default::default()
        }),
        ..Default::default()
    })
    .expect("create warm runtime");
    warm_rt
        .images()
        .expect("images handle")
        .pull(TEST_IMAGE)
        .await
        .expect("pre-pull image for warm pool");

    // 1 warmup run to populate the spec bucket.
    let warmup = warm_rt
        .create(eligible_box_opts(), None)
        .await
        .expect("create warmup box");
    let warmup_id = warmup.id().clone();
    warmup.start().await.expect("start warmup box");
    exec_stdout(&warmup, BoxCommand::new("true")).await;
    warmup.stop().await.expect("stop warmup box");
    warm_rt
        .remove(warmup_id.as_str(), false)
        .await
        .expect("remove warmup box");
    assert_eq!(
        warm_rt
            .metrics()
            .await
            .expect("metrics")
            .warm_pool_misses_total(),
        1
    );

    let mut warm_ms = Vec::with_capacity(ITERATIONS);
    println!("\n=== Warm pool (target_size={TARGET_SIZE}, n={ITERATIONS}, 1 warmup discarded) ===");
    for i in 0..ITERATIONS {
        // Wait for full replenishment so background Stage 1 warming does not overlap timed hits.
        let ready = wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
            let rt = &warm_rt;
            async move {
                rt.metrics()
                    .await
                    .map(|m| m.warm_pool_size() == TARGET_SIZE as u64)
                    .unwrap_or(false)
            }
        })
        .await;
        assert!(
            ready,
            "warm pool failed to replenish to target_size before iteration {i}"
        );

        let handle = warm_rt
            .create(eligible_box_opts(), None)
            .await
            .expect("create warm box");
        let box_id = handle.id().clone();
        let t0 = Instant::now();
        handle.start().await.expect("start warm box");
        exec_stdout(&handle, BoxCommand::new("true")).await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let bm = handle.metrics().await.expect("box metrics");
        println!(
            "  warm[{i:02}]: total={elapsed_ms:7.1}ms | image_prep={}ms guest_boot={}ms container_init={}ms",
            bm.stage_image_prepare_ms.unwrap_or(0),
            bm.guest_boot_duration_ms.unwrap_or(0),
            bm.stage_container_init_ms.unwrap_or(0),
        );
        warm_ms.push(elapsed_ms);
        handle.stop().await.expect("stop warm box");
        warm_rt
            .remove(box_id.as_str(), false)
            .await
            .expect("remove warm box");
    }

    let final_metrics = warm_rt.metrics().await.expect("final warm metrics");
    assert_eq!(final_metrics.warm_pool_hits_total(), ITERATIONS as u64);
    assert_eq!(final_metrics.warm_pool_misses_total(), 1);

    let cold_p50 = percentile_ms(&cold_ms, 0.50);
    let cold_p95 = percentile_ms(&cold_ms, 0.95);
    let warm_p50 = percentile_ms(&warm_ms, 0.50);
    let warm_p95 = percentile_ms(&warm_ms, 0.95);
    println!("\n=== Summary (n={ITERATIONS}; for n=10, p95 corresponds to max) ===");
    println!("  cold: p50={cold_p50:.1}ms, p95={cold_p95:.1}ms");
    println!("  warm: p50={warm_p50:.1}ms, p95={warm_p95:.1}ms");

    warm_rt.shutdown(Some(10)).await.expect("shutdown warm rt");
    assert_eq!(
        warm_rt
            .metrics()
            .await
            .expect("metrics after shutdown")
            .warm_pool_size(),
        0
    );
    assert!(
        dir_entry_names(&warm_home.path.join("warm_vms")).is_empty(),
        "warm_vms/ must be empty after shutdown"
    );
}
