//! Hardware acceptance: run `make test:fractional-cpus:acceptance` with CPU cgroup delegation.
#![cfg(target_os = "linux")]

mod common;

use boxlite::{BoxCommand, BoxOptions, BoxliteOptions, CloneOptions, ExportOptions};
use common::box_test::BoxTestBase;
use futures::StreamExt;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

async fn cgroup(bx: &boxlite::LiteBox) -> PathBuf {
    let pid = bx.info().await.unwrap().pid.unwrap();
    let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let relative = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .unwrap();
    assert!(relative.ends_with(&format!("/boxlite/{}", bx.id())));
    PathBuf::from("/sys/fs/cgroup").join(relative.trim_start_matches('/'))
}

fn stats(path: &std::path::Path) -> HashMap<String, u64> {
    std::fs::read_to_string(path.join("cpu.stat"))
        .unwrap()
        .lines()
        .map(|line| {
            let (key, value) = line.split_once(' ').unwrap();
            (key.to_string(), value.parse().unwrap())
        })
        .collect()
}

async fn assert_quota(bx: &boxlite::LiteBox, cpus: f64, quota_us: u64) {
    let group = cgroup(bx).await;
    assert_eq!(
        std::fs::read_to_string(group.join("cpu.max"))
            .unwrap()
            .trim(),
        format!("{quota_us} 100000")
    );
    assert_eq!(bx.info().await.unwrap().cpus, cpus);
}

#[tokio::test]
#[ignore = "requires KVM and a writable delegated cgroup v2 CPU controller"]
async fn fractional_cpus_enforces_shared_budget_and_survives_restart_snapshot_clone_import() {
    let t = BoxTestBase::with_options(BoxOptions {
        cpus: Some(0.125),
        ..common::alpine_opts()
    })
    .await;
    t.bx.start().await.unwrap();
    assert_quota(&t.bx, 0.125, 12_500).await;
    assert_eq!(t.exec_stdout("nproc", &[]).await.trim(), "1");

    for workers in [1, 2] {
        // No output pipes can fill; each yes is killed and reaped by its parent shell.
        let load = t.bx.exec(BoxCommand::new("sh").args(["-c", &format!(
            "pids=''; for i in $(seq 1 {workers}); do yes >/dev/null & pids=\"$pids $!\"; done; sleep 6; kill $pids; wait; exit 0"
        )])).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let group = cgroup(&t.bx).await;
        let before = stats(&group);
        let started = Instant::now();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let elapsed = started.elapsed().as_secs_f64();
        let after = stats(&group);
        let used_cores =
            (after["usage_usec"] - before["usage_usec"]) as f64 / 1_000_000.0 / elapsed;
        eprintln!(
            "{workers} worker(s): {used_cores:.3} cores, {} throttled periods",
            after["nr_throttled"] - before["nr_throttled"]
        );
        assert!(
            (0.075..=0.175).contains(&used_cores),
            "expected aggregate 0.125 CPU, measured {used_cores}"
        );
        assert!(after["nr_throttled"] > before["nr_throttled"]);
        assert_eq!(load.wait().await.unwrap().exit_code, 0);
    }

    t.bx.snapshots()
        .create(Default::default(), "limited")
        .await
        .unwrap();
    t.bx.stop().await.unwrap();
    let restored = t.runtime.get(t.bx.id().as_str()).await.unwrap().unwrap();
    restored.snapshots().restore("limited").await.unwrap();
    restored.start().await.unwrap();
    assert_quota(&restored, 0.125, 12_500).await;

    // Stop invalidates the handle; reconnect reads the saved configuration.
    restored.stop().await.unwrap();
    let reconnected = t.runtime.get(t.bx.id().as_str()).await.unwrap().unwrap();
    reconnected.start().await.unwrap();
    assert_quota(&reconnected, 0.125, 12_500).await;
    reconnected.stop().await.unwrap();

    let source = t.runtime.get(t.bx.id().as_str()).await.unwrap().unwrap();
    let cloned = source
        .clone_box(CloneOptions::default(), None)
        .await
        .unwrap();
    cloned.start().await.unwrap();
    assert_quota(&cloned, 0.125, 12_500).await;
    cloned.stop().await.unwrap();
    let archive_dir = tempfile::tempdir().unwrap();
    let archive = source
        .export(ExportOptions::default(), archive_dir.path())
        .await
        .unwrap();
    let imported = t.runtime.import_box(archive, None).await.unwrap();
    imported.start().await.unwrap();
    assert_quota(&imported, 0.125, 12_500).await;
    imported.stop().await.unwrap();
    t.runtime
        .remove(imported.id().as_str(), true)
        .await
        .unwrap();
    t.runtime.remove(cloned.id().as_str(), true).await.unwrap();
}

#[tokio::test]
#[ignore = "requires KVM and a writable delegated cgroup v2 CPU controller"]
async fn linux_cpu_quota_matches_default_integer_and_fractional_topology() {
    let home = common::home::PerTestBoxHome::new();
    let runtime = common::TestRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .unwrap();
    for (cpus, cap, guest_cpus, quota_us) in [
        (None, None, "1", 100_000),
        (Some(1.0), None, "1", 100_000),
        (Some(2.0), None, "2", 200_000),
        (Some(1.5), None, "2", 150_000),
        (Some(4.5), Some(4), "5", 400_000),
        (Some(0.125), Some(30), "1", 12_500),
    ] {
        let mut options = common::alpine_opts();
        options.cpus = cpus;
        options.advanced.security.resource_limits.max_cpu_time = cap;
        let bx = runtime.create(options, None).await.unwrap();
        bx.start().await.unwrap();
        let mut nproc = bx.exec(BoxCommand::new("nproc")).await.unwrap();
        let mut stdout = nproc.stdout().unwrap();
        let mut output = String::new();
        while let Some(chunk) = stdout.next().await {
            output.push_str(&chunk);
        }
        assert_eq!(nproc.wait().await.unwrap().exit_code, 0);
        assert_eq!(output.trim(), guest_cpus);
        assert_quota(&bx, cpus.unwrap_or(1.0), quota_us).await;
        if cpus == Some(1.5) && cap.is_none() {
            let group = cgroup(&bx).await;
            let load = bx.exec(BoxCommand::new("sh").args(["-c", "yes >/dev/null & p1=$!; yes >/dev/null & p2=$!; sleep 6; kill $p1 $p2; wait; exit 0"])).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let before = stats(&group);
            let started = Instant::now();
            tokio::time::sleep(Duration::from_secs(3)).await;
            let elapsed = started.elapsed().as_secs_f64();
            let after = stats(&group);
            let cores = (after["usage_usec"] - before["usage_usec"]) as f64 / 1_000_000.0 / elapsed;
            eprintln!(
                "two vCPUs: {cores:.3} cores, {} throttled periods",
                after["nr_throttled"] - before["nr_throttled"]
            );
            assert!(
                (1.2..=1.8).contains(&cores),
                "expected aggregate 1.5 CPU, measured {cores}"
            );
            assert!(after["nr_throttled"] > before["nr_throttled"]);
            assert_eq!(load.wait().await.unwrap().exit_code, 0);
        }
        runtime.remove(bx.id().as_str(), true).await.unwrap();
    }
}

#[cfg(all(feature = "native", target_arch = "x86_64"))]
#[tokio::test]
#[ignore = "requires KVM, VMM_KERNEL and a delegated cgroup v2 CPU controller"]
async fn online_cpu_resize_updates_both_quotas() {
    use boxlite::experimental::custom_kernel::{self, KernelFormat, KernelOptions};
    use boxlite::experimental::{ExperimentalFeature, RuntimeBuilder};
    use boxlite::{ResizeOptions, VmmKind};
    use boxlite_test_utils::home::PerTestBoxHome;

    async fn check_allocation(bx: &boxlite::LiteBox, cores: f64, ids: &str, quota: u64) {
        assert_quota(bx, cores, quota).await;
        let probe = r#"cat /sys/devices/system/cpu/online
group=$(sed -n 's/^0:://p' /proc/self/cgroup)
cat "/sys/fs/cgroup$group/cpu.max""#;
        let mut exec = bx
            .exec(BoxCommand::new("sh").args(["-c", probe]))
            .await
            .unwrap();
        let mut stdout = exec.stdout().unwrap();
        let mut output = String::new();
        while let Some(chunk) = stdout.next().await {
            output.push_str(&chunk);
        }
        assert_eq!(exec.wait().await.unwrap().exit_code, 0);
        assert_eq!(output.trim(), format!("{ids}\n{quota} 100000"));
    }

    let home = PerTestBoxHome::new_in("/tmp");
    let runtime = RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .enable(ExperimentalFeature::NativeVmm)
    .enable(ExperimentalFeature::CustomKernel)
    .build()
    .unwrap();
    let mut options = common::alpine_opts();
    options.cpus = Some(1.5);
    options.max_cpus = Some(4);
    options.advanced.security.jailer_enabled = true;
    options.advanced.engine = Some(VmmKind::Native);
    custom_kernel::configure(
        &mut options,
        KernelOptions::new(std::env::var_os("VMM_KERNEL").unwrap()).with_format(KernelFormat::Elf),
    );
    let bx = runtime.create(options, None).await.unwrap();
    bx.start().await.unwrap();
    // The first guest probe also waits for the background container start.
    check_allocation(&bx, 1.5, "0-1", 150_000).await;

    for (cores, ids, quota) in [
        (1.8, "0-1", 180_000),
        (3.5, "0-3", 350_000),
        (0.5, "0", 50_000),
    ] {
        let result = bx
            .resize(ResizeOptions {
                cpus: Some(cores),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.cpus.unwrap().cores(), cores);
        check_allocation(&bx, cores, ids, quota).await;
    }
    bx.stop().await.unwrap();
}
