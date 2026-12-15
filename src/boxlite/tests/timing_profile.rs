//! Boot timing instrumentation test (diagnostic, not run in CI).
//!
//! Reads shim.stderr after VM start to display the full boot timeline,
//! breaking the ~2.2s guest_connect wait into measurable sub-phases:
//! - Shim subprocess init (config parsing, gvproxy, engine FFI)
//! - VM kernel boot (irreducible libkrun/kernel time)
//! - Guest agent startup (tracing, tmpfs, gRPC bind, host notify)
//!
//! Run manually with:
//! ```sh
//! BOXLITE_SHIM_TIMING=1 cargo test -p boxlite --test timing_profile -- --nocapture
//! ```

mod common;

use boxlite::BoxliteRuntime;
use boxlite::runtime::options::{BoxOptions, BoxliteOptions};
use std::time::Instant;

/// Print timing lines from shim.stderr, returning counts per prefix.
fn print_timing_lines(content: &str) -> (usize, usize, usize) {
    let mut shim_count = 0;
    let mut guest_count = 0;
    let mut krun_count = 0;

    for line in content.lines() {
        if line.starts_with("[shim]") {
            println!("{}", line);
            shim_count += 1;
        } else if line.starts_with("[guest]") {
            println!("{}", line);
            guest_count += 1;
        } else if line.starts_with("[krun]") {
            println!("{}", line);
            krun_count += 1;
        }
    }

    (shim_count, guest_count, krun_count)
}

#[tokio::test]
async fn boot_timing_profile() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .expect("create runtime");

    let handle = runtime.create(common::alpine_opts(), None).await.unwrap();
    let box_id = handle.id().clone();

    // Measure handle.start() — this includes the full guest_connect wait
    let start = Instant::now();
    handle.start().await.unwrap();
    let start_elapsed = start.elapsed();

    let stderr_path = home
        .path
        .join("boxes")
        .join(box_id.as_str())
        .join("shim.stderr");

    println!("\n============================================================");
    println!("  BOOT TIMING PROFILE");
    println!("============================================================");
    println!("handle.start() total: {:?}\n", start_elapsed);

    let console_log_path = home
        .path
        .join("boxes")
        .join(box_id.as_str())
        .join("logs")
        .join("console.log");

    // Read shim.stderr right after start (shim lines should be there)
    println!("--- shim.stderr (after start) ---");
    let (shim_count, guest_count, krun_count) = match std::fs::read_to_string(&stderr_path) {
        Ok(content) => print_timing_lines(&content),
        Err(e) => {
            println!(
                "Could not read shim.stderr at {}: {}",
                stderr_path.display(),
                e
            );
            (0, 0, 0)
        }
    };

    // Read console.log for guest-side kernel/init output
    println!("\n--- console.log (guest kernel + init) ---");
    match std::fs::read_to_string(&console_log_path) {
        Ok(content) => {
            let line_count = content.lines().count();
            for line in content.lines().take(80) {
                println!("  {}", line);
            }
            if line_count > 80 {
                println!("  ... ({} more lines)", line_count - 80);
            }
            println!("(total {} lines)", line_count);
        }
        Err(e) => {
            println!(
                "Could not read console.log at {}: {}",
                console_log_path.display(),
                e
            );
        }
    }

    // Print pipeline stage metrics from the handle
    println!("\n--- Pipeline Stage Metrics ---");
    if let Ok(metrics) = handle.metrics().await {
        println!(
            "  total_create_duration:   {:>6}ms",
            metrics.total_create_duration_ms.unwrap_or(0)
        );
        println!(
            "  stage_filesystem_setup:  {:>6}ms",
            metrics.stage_filesystem_setup_ms.unwrap_or(0)
        );
        println!(
            "  stage_image_prepare:     {:>6}ms",
            metrics.stage_image_prepare_ms.unwrap_or(0)
        );
        println!(
            "  stage_guest_rootfs:      {:>6}ms",
            metrics.stage_guest_rootfs_ms.unwrap_or(0)
        );
        println!(
            "  stage_box_spawn:         {:>6}ms",
            metrics.stage_box_spawn_ms.unwrap_or(0)
        );
        println!(
            "  stage_container_init:    {:>6}ms",
            metrics.stage_container_init_ms.unwrap_or(0)
        );
    }

    // Stop the box — this flushes VM buffers and may surface guest lines
    handle.stop().await.unwrap();

    // Re-read after stop to capture any guest output flushed during shutdown
    if guest_count == 0 {
        println!("\n--- shim.stderr (after stop, checking for guest lines) ---");
        if let Ok(content) = std::fs::read_to_string(&stderr_path) {
            let (_, guest_after, _) = print_timing_lines(&content);

            if guest_after == 0 {
                // Print full stderr for debugging
                println!("\n--- Full shim.stderr ({} bytes) ---", content.len());
                for line in content.lines().take(80) {
                    println!("  {}", line);
                }
                if content.lines().count() > 80 {
                    println!("  ... ({} more lines)", content.lines().count() - 80);
                }
            }
        }
    }

    println!("\n--- Summary ---");
    println!("Shim timing lines: {}", shim_count);
    println!("Guest timing lines (after start): {}", guest_count);
    println!("Krun timing lines: {}", krun_count);
    println!("============================================================\n");

    // Cleanup
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// Same profile but with jailer disabled — isolates sandbox-exec overhead.
#[tokio::test]
async fn boot_timing_profile_no_jailer() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .expect("create runtime");

    let mut advanced = boxlite::AdvancedBoxOptions::default();
    advanced.security = boxlite::SecurityOptions {
        jailer_enabled: false,
        ..Default::default()
    };
    let opts = BoxOptions {
        rootfs: boxlite::runtime::options::RootfsSpec::Image("alpine:latest".into()),
        auto_delete: Some(0),
        advanced,
        ..Default::default()
    };

    let handle = runtime.create(opts, None).await.unwrap();
    let box_id = handle.id().clone();

    let start = Instant::now();
    handle.start().await.unwrap();
    let start_elapsed = start.elapsed();

    let stderr_path = home
        .path
        .join("boxes")
        .join(box_id.as_str())
        .join("shim.stderr");

    println!("\n============================================================");
    println!("  BOOT TIMING PROFILE (NO JAILER)");
    println!("============================================================");
    println!("handle.start() total: {:?}\n", start_elapsed);

    println!("--- shim.stderr ---");
    if let Ok(content) = std::fs::read_to_string(&stderr_path) {
        print_timing_lines(&content);
    }

    if let Ok(metrics) = handle.metrics().await {
        println!("\n--- Pipeline Stage Metrics ---");
        println!(
            "  total_create_duration:   {:>6}ms",
            metrics.total_create_duration_ms.unwrap_or(0)
        );
        println!(
            "  stage_box_spawn:         {:>6}ms",
            metrics.stage_box_spawn_ms.unwrap_or(0)
        );
        println!(
            "  stage_container_init:    {:>6}ms",
            metrics.stage_container_init_ms.unwrap_or(0)
        );
    }
    println!("============================================================\n");

    handle.stop().await.unwrap();
    runtime.remove(box_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;
}

/// Compare cold `start()` against two-phase `boot_vm()` (Stage 1) + `start_container(None)` (Stage 2)
/// + first `exec_sync("true")` under the same pre-warmed image cache.
#[tokio::test]
#[ignore = "manual boot timing benchmark; run with cargo test -p boxlite --test timing_profile split_boot_timing_profile -- --ignored --nocapture"]
async fn split_boot_timing_profile() {
    let home = boxlite_test_utils::home::PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .expect("create runtime");

    // Pre-warm image cache so both cold and split runs measure steady-state boot latency.
    let warmup = runtime.create(common::alpine_opts(), None).await.unwrap();
    let warmup_id = warmup.id().clone();
    warmup.start().await.unwrap();
    warmup.stop().await.unwrap();
    runtime.remove(warmup_id.as_str(), false).await.unwrap();

    // 1. Cold single-phase start() + first exec_sync("true")
    let cold = runtime.create(common::alpine_opts(), None).await.unwrap();
    let cold_id = cold.id().clone();
    let cold_t0 = Instant::now();
    cold.start().await.unwrap();
    let cold_start_ms = cold_t0.elapsed().as_millis();
    let cold_exec_t0 = Instant::now();
    let cold_exec = cold
        .exec_sync(boxlite::BoxCommand::new("true"))
        .await
        .unwrap();
    assert_eq!(cold_exec.exit_code, 0);
    let cold_first_exec_ms = cold_exec_t0.elapsed().as_millis();
    let cold_metrics = cold.metrics().await.unwrap();
    cold.stop().await.unwrap();
    runtime.remove(cold_id.as_str(), false).await.unwrap();

    // 2. Two-phase split boot: Stage 1 boot_vm() + Stage 2 start_container(None) + first exec_sync("true")
    let split = runtime.create(common::alpine_opts(), None).await.unwrap();
    let split_id = split.id().clone();
    let stage1_t0 = Instant::now();
    split.boot_vm().await.unwrap();
    let stage1_boot_vm_ms = stage1_t0.elapsed().as_millis();

    let stage2_t0 = Instant::now();
    split.start_container(None).await.unwrap();
    let stage2_start_container_ms = stage2_t0.elapsed().as_millis();

    let split_exec_t0 = Instant::now();
    let split_exec = split
        .exec_sync(boxlite::BoxCommand::new("true"))
        .await
        .unwrap();
    assert_eq!(split_exec.exit_code, 0);
    let split_first_exec_ms = split_exec_t0.elapsed().as_millis();
    let split_metrics = split.metrics().await.unwrap();

    split.stop().await.unwrap();
    runtime.remove(split_id.as_str(), false).await.unwrap();
    let _ = runtime.shutdown(Some(common::TEST_SHUTDOWN_TIMEOUT)).await;

    let saved_ms: i128 = cold_start_ms as i128 - stage2_start_container_ms as i128;
    let speedup_str = if stage2_start_container_ms > 0 {
        format!(
            "{:.2}x speedup",
            cold_start_ms as f64 / stage2_start_container_ms as f64
        )
    } else {
        "N/A (0ms Stage 2)".to_string()
    };

    println!("\n============================================================");
    println!("  SPLIT BOOT TIMING PROFILE (WARM IMAGE CACHE)");
    println!("============================================================");
    println!(
        "  Cold start() total:                {:>6}ms (guest_boot: {:>6}ms, first exec: {:>4}ms)",
        cold_start_ms,
        cold_metrics.guest_boot_duration_ms.unwrap_or(0),
        cold_first_exec_ms
    );
    println!(
        "    cold stages: image_prepare={}ms, box_spawn={}ms, guest_boot={}ms, container_init={}ms",
        cold_metrics.stage_image_prepare_ms.unwrap_or(0),
        cold_metrics.stage_box_spawn_ms.unwrap_or(0),
        cold_metrics.guest_boot_duration_ms.unwrap_or(0),
        cold_metrics.stage_container_init_ms.unwrap_or(0),
    );
    println!(
        "  Split Stage 1 boot_vm():           {:>6}ms (guest_boot: {:>6}ms)",
        stage1_boot_vm_ms,
        split_metrics.guest_boot_duration_ms.unwrap_or(0)
    );
    println!(
        "  Split Stage 2 start_container():   {:>6}ms (first exec: {:>4}ms)",
        stage2_start_container_ms, split_first_exec_ms
    );
    println!("  ------------------------------------------------------------");
    println!(
        "  Net latency saved at Stage 2:      {:>+6}ms ({})",
        saved_ms, speedup_str
    );
    println!("============================================================\n");
}
