//! Real Box checks for directory and single-file volume startup.

mod common;

use boxlite::runtime::options::{BoxliteOptions, MountSpec, VolumeSpec};
use boxlite::{BoxCommand, BoxliteResult};
use futures::StreamExt;
use tempfile::TempDir;

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn single_file_volumes_preserve_access_modes() -> BoxliteResult<()> {
    let home = common::home::PerTestBoxHome::new();
    let host = TempDir::new_in("/tmp")?;
    let config = host.path().join("config");
    let data = host.path().join("data");
    let dir = host.path().join("dir");
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join("probe"), "directory")?;
    std::fs::write(&config, "snapshot")?;
    std::fs::write(&data, "host")?;
    let runtime = common::TestRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })?;
    let mut options = common::alpine_opts();
    options.network = boxlite::runtime::options::NetworkSpec::Disabled;
    let mut ro = VolumeSpec::bind_mount(config.to_str().unwrap(), "/mnt/config");
    ro.read_only = true;
    options.volumes.push(ro);
    options
        .volumes
        .push(VolumeSpec::bind_mount(data.to_str().unwrap(), "/mnt/data"));
    options
        .volumes
        .push(VolumeSpec::bind_mount(dir.to_str().unwrap(), "/mnt/dir"));
    let bx = runtime.create(options, None).await?;
    let probe: BoxliteResult<i32> = async {
        bx.start().await?;
        std::fs::write(&config, "updated")?;
        let execution = bx
            .exec(BoxCommand::new("sh").args([
                "-eu",
                "-c",
                r#"
                test "$(cat /mnt/dir/probe)" = directory
                test "$(cat /mnt/config)" = snapshot
                if (printf denied > /mnt/config); then exit 1; fi
                test "$(cat /mnt/data)" = host
                printf guest > /mnt/data
            "#,
            ]))
            .await?;
        Ok(execution.wait().await?.exit_code)
    }
    .await;
    if probe.is_err() {
        let root = home.path.join("boxes").join(bx.id().as_str());
        eprintln!(
            "shim exit: {:?}",
            std::fs::read_to_string(root.join("exit"))
        );
        eprintln!(
            "shim stderr: {:?}",
            std::fs::read_to_string(root.join("shim.stderr"))
        );
    }
    let removed = runtime.remove(bx.id().as_str(), true).await;
    assert_eq!(probe?, 0);
    removed?;
    assert_eq!(std::fs::read_to_string(config)?, "updated");
    assert_eq!(std::fs::read_to_string(data)?, "guest");
    Ok(())
}

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn single_file_retry_clears_old_exports_without_following_links() -> BoxliteResult<()> {
    if std::env::var("BOXLITE_TEST_ENGINE").as_deref() != Ok("native") {
        return Ok(());
    }
    let home = common::home::PerTestBoxHome::new();
    let host = TempDir::new_in("/tmp")?;
    let source = host.path().join("config");
    std::fs::write(&source, "original")?;
    let runtime = common::TestRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })?;
    let mut options = common::alpine_opts();
    options.mounts.push(MountSpec::bind_mount(
        source.to_str().unwrap(),
        "/mnt/config",
    ));
    let bx = runtime.create(options, None).await?;
    let old = home
        .path
        .join("boxes")
        .join(bx.id().as_str())
        .join("shared/user-volumes");
    std::fs::create_dir_all(&old)?;
    let tag = old.join("uservol0");
    let outside = host.path().join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("config"), "untouched")?;
    std::os::unix::fs::symlink(&outside, &tag)?;
    let err = bx.start().await.unwrap_err();
    assert_eq!(
        std::fs::read_to_string(outside.join("config"))?,
        "untouched"
    );
    assert!(err.to_string().contains("user-volumes"), "{err}");
    std::fs::remove_file(&tag)?;
    std::fs::create_dir(&tag)?;
    std::fs::hard_link(&source, tag.join("config"))?;
    bx.start().await?;
    assert!(!tag.join("config").try_exists()?);
    assert_eq!(std::fs::read_to_string(&source)?, "original");
    runtime.remove(bx.id().as_str(), true).await?;
    Ok(())
}

async fn verify_directory_volumes(count: usize) {
    let home = common::home::PerTestBoxHome::new();
    let host = TempDir::new_in("/tmp").expect("create volume roots");
    let runtime = common::TestRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .expect("create selected-engine runtime");

    let mut options = common::alpine_opts();
    for index in 0..count {
        let directory = host.path().join(index.to_string());
        std::fs::create_dir(&directory).expect("create host directory");
        std::fs::write(directory.join("from-host"), index.to_string()).expect("write host input");
        options.volumes.push(VolumeSpec {
            managed_volume: None,
            host_path: directory.to_str().unwrap().to_owned(),
            guest_path: format!("/mnt/volume-{index}"),
            read_only: false,
            ..Default::default()
        });
    }
    let bx = runtime.create(options, None).await.expect("create Box");
    eprintln!(
        "directory volumes={count}, engine={:?}, box={}",
        std::env::var("BOXLITE_TEST_ENGINE"),
        bx.id()
    );

    let probe: BoxliteResult<(i32, String)> = async {
        bx.start().await?;
        let last = (count - 1).to_string();
        let mut execution = bx
            .exec(BoxCommand::new("sh").args([
                "-eu",
                "-c",
                r#"for i in $(seq 0 "$1"); do
    test "$(cat "/mnt/volume-$i/from-host")" = "$i"
    printf '%s' "$i" > "/mnt/volume-$i/from-guest"
done"#,
                "volume-probe",
                last.as_str(),
            ]))
            .await?;
        let mut stderr = String::new();
        if let Some(mut stream) = execution.stderr() {
            while let Some(chunk) = stream.next().await {
                stderr.push_str(&chunk);
            }
        }
        Ok((execution.wait().await?.exit_code, stderr))
    }
    .await;

    if probe.is_err() {
        let console = home
            .path
            .join("boxes")
            .join(bx.id().as_str())
            .join("logs/console.log");
        eprintln!(
            "startup/exec error: {probe:?}; console: {:?}",
            std::fs::read_to_string(console)
        );
    }
    let stopped = bx.stop().await;
    let removed = runtime.remove(bx.id().as_str(), true).await;
    let (exit_code, stderr) = probe.expect("start and access every directory volume");
    assert_eq!(exit_code, 0, "volume probe stderr: {stderr}");
    for index in 0..count {
        let output = host.path().join(index.to_string()).join("from-guest");
        assert_eq!(std::fs::read_to_string(output).unwrap(), index.to_string());
    }
    stopped.expect("stop Box");
    removed.expect("remove Box");
}

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn two_directory_volumes_round_trip() {
    verify_directory_volumes(2).await;
}

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn three_directory_volumes_round_trip() {
    verify_directory_volumes(3).await;
}

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn eight_directory_volumes_round_trip() {
    verify_directory_volumes(8).await;
}

#[tokio::test]
#[ignore = "requires a real VM runtime; run through the explicit-engine matrix"]
async fn thirty_two_directory_volumes_round_trip() {
    verify_directory_volumes(32).await;
}
