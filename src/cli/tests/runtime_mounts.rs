#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod common;

use std::path::Path;
use std::time::Duration;

use boxlite::experimental::{ExperimentalFeatures, RuntimeBuilder, custom_kernel, native_vmm};
use boxlite::{BoxOptions, BoxliteOptions, BoxliteRuntime, NetworkSpec, RootfsSpec};
use boxlite_test_utils::home::PerTestBoxHome;
use common::serve::ServeChild;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::timeout;

const FEATURES: &str = "native-vmm,custom-kernel";
const TARGET: &str = "/mnt/runtime + mount & \u{fffd}";

async fn run(home: &Path, url: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boxlite"));
    command
        .env("BOXLITE_EXPERIMENTAL", FEATURES)
        .env_remove("BOXLITE_REST_URL")
        .env_remove("BOXLITE_REST_PATH_PREFIX")
        .arg("--home")
        .arg(home)
        .kill_on_drop(true);
    if let Some(url) = url {
        command.args(["--url", url]);
    } else {
        command.args(["--context", "embedded"]);
    }
    timeout(Duration::from_secs(60), command.args(args).output())
        .await
        .unwrap_or_else(|_| panic!("{args:?}: CLI process did not exit"))
        .unwrap()
}

async fn output(home: &Path, url: Option<&str>, args: &[&str]) -> Vec<u8> {
    let result = run(home, url, args).await;
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

async fn assert_mounts(home: &Path, url: Option<&str>, id: &str, source: &Path, state: &str) {
    let expected = json!({
        "source": source,
        "target": TARGET,
        "read_only": true,
        "state": state,
    });
    let inspected: Value = serde_json::from_slice(
        &output(
            home,
            url,
            &[
                "mount",
                "inspect",
                id,
                "--box-path",
                TARGET,
                "--format",
                "json",
            ],
        )
        .await,
    )
    .unwrap();
    assert_eq!(inspected, expected);
    let listed: Value =
        serde_json::from_slice(&output(home, url, &["mount", "ls", id, "--format", "json"]).await)
            .unwrap();
    assert_eq!(listed, json!([expected]));
}

fn local_runtime(home: &PerTestBoxHome) -> BoxliteRuntime {
    RuntimeBuilder::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: boxlite_test_utils::test_registries(),
        ..Default::default()
    })
    .with_features(ExperimentalFeatures::parse(FEATURES).unwrap())
    .build()
    .unwrap()
}

/// A stopped native box that stays after its command exits.
async fn native_box(home: &PerTestBoxHome) -> String {
    let mut options = BoxOptions {
        rootfs: RootfsSpec::Image("alpine:latest".into()),
        network: NetworkSpec::Disabled,
        detach: true,
        auto_delete: Some(0),
        cmd: Some(vec!["sleep".into(), "300".into()]),
        ..Default::default()
    };
    native_vmm::configure(&mut options);
    custom_kernel::configure(
        &mut options,
        custom_kernel::KernelOptions::new(std::env::var_os("VMM_KERNEL").expect("VMM_KERNEL"))
            .with_format(custom_kernel::KernelFormat::Elf),
    );
    local_runtime(home)
        .create(options, None)
        .await
        .unwrap()
        .id()
        .to_string()
}

/// A local volume named `name` whose payload holds `probe`.
async fn local_volume(home: &PerTestBoxHome, name: &str) -> String {
    let volume = local_runtime(home)
        .volumes()
        .unwrap()
        .create(Some(name))
        .await
        .unwrap();
    let payload = home.path.join("volumes").join(&volume.id).join("_data");
    std::fs::write(payload.join("probe"), "from host\n").unwrap();
    volume.id
}

#[rstest::rstest]
#[case::canonical(true)]
#[case::legacy(false)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires native runtime, KVM and VMM_KERNEL"]
async fn runtime_mounts_round_trip_across_cli_processes(#[case] canonical: bool) {
    let home = PerTestBoxHome::new();
    let id = native_box(&home).await;
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().canonicalize().unwrap().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("value"), "from host\n").unwrap();
    let target_flag = if canonical { "--target" } else { "--box-path" };
    let mut add = vec![
        "mount",
        "add",
        &id,
        "--source",
        source.to_str().unwrap(),
        target_flag,
        TARGET,
        "--read-only",
    ];
    if canonical {
        add.extend(["--type", "bind"]);
    }
    let remove = ["mount", "rm", &id, target_flag, TARGET];
    let inspect = [
        "mount",
        "inspect",
        &id,
        target_flag,
        TARGET,
        "--format",
        "json",
    ];

    // Each invocation reopens the local runtime without starting the box.
    let added = output(&home.path, None, &add).await;
    assert!(String::from_utf8(added).unwrap().contains("configured"));
    assert_mounts(&home.path, None, &id, &source, "configured").await;
    output(&home.path, None, &remove).await;
    assert_eq!(output(&home.path, None, &inspect).await, b"null\n");

    let home_path = home.path.clone();
    let mut serve = ServeChild::start_with_home(home, &[], None, Some(FEATURES));
    let url = serve.url();
    let remote = Some(url.as_str());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let endpoint = format!("{url}/v1/boxes/{id}");
    let lifecycle = async || -> Value {
        let info: Value = client
            .get(&endpoint)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        json!([info["status"], info["pid"]])
    };
    let idle = lifecycle().await;
    assert_eq!(idle, json!(["configured", null]));

    output(&home_path, remote, &add).await;
    assert_mounts(&home_path, remote, &id, &source, "configured").await;
    assert_eq!(lifecycle().await, idle);
    serve.restart();
    assert_mounts(&home_path, remote, &id, &source, "configured").await;
    assert_eq!(lifecycle().await, idle);

    output(&home_path, remote, &["start", &id]).await;
    assert_mounts(&home_path, remote, &id, &source, "mounted").await;
    let file = format!("{TARGET}/value");
    assert_eq!(
        output(&home_path, remote, &["exec", &id, "--", "cat", &file]).await,
        b"from host\n"
    );
    output(&home_path, remote, &remove).await;
    assert_eq!(output(&home_path, remote, &inspect).await, b"null\n");

    // Add through the same CLI while the VM is already running.
    let added = output(&home_path, remote, &add).await;
    assert!(String::from_utf8(added).unwrap().contains("mounted"));
    assert_mounts(&home_path, remote, &id, &source, "mounted").await;
    assert_eq!(
        output(&home_path, remote, &["exec", &id, "--", "cat", &file]).await,
        b"from host\n"
    );
    output(&home_path, remote, &remove).await;
    assert_eq!(output(&home_path, remote, &inspect).await, b"null\n");
    let listed: Value = serde_json::from_slice(
        &output(
            &home_path,
            remote,
            &["mount", "ls", &id, "--format", "json"],
        )
        .await,
    )
    .unwrap();
    assert_eq!(listed, json!([]));
    assert!(!run(&home_path, remote, &remove).await.status.success());
    output(&home_path, remote, &["rm", "--force", &id]).await;
}

#[rstest::rstest]
#[case::canonical(true)]
#[case::legacy(false)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires native runtime, KVM and VMM_KERNEL"]
async fn rest_mounts_deliver_a_local_volume_by_name(#[case] canonical: bool) {
    let home = PerTestBoxHome::new();
    let volume = local_volume(&home, "data").await;
    let id = native_box(&home).await;
    let home_path = home.path.clone();
    let serve = ServeChild::start_with_home(home, &[], None, Some(FEATURES));
    let url = serve.url();
    let remote = Some(url.as_str());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    output(&home_path, remote, &["start", &id]).await;

    let mounts = format!("{url}/v1/boxes/{id}/mounts");
    let request = if canonical {
        json!({"type": "volume", "source": "data", "target": "/data"})
    } else {
        json!({"managed_volume": "data", "target": "/data"})
    };
    let response = client.post(&mounts).json(&request).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let added: Value = response.json().await.unwrap();
    assert_eq!(
        added,
        json!({
            "managed_volume": volume,
            "source": "",
            "target": "/data",
            "read_only": false,
            "state": "mounted",
        })
    );
    assert_eq!(
        output(
            &home_path,
            remote,
            &["exec", &id, "--", "cat", "/data/probe"]
        )
        .await,
        b"from host\n"
    );
    let listed: Value = client
        .get(&mounts)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, json!({"mounts": [added]}));
    let removed = client
        .delete(format!("{mounts}/by-target?target=%2Fdata"))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), reqwest::StatusCode::NO_CONTENT);
    let empty = json!({"mounts": []});
    let listed: Value = client
        .get(&mounts)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, empty);

    for (body, status, code) in [
        (
            json!({"source": "/srv/data", "target": "/both", "managed_volume": "data"}),
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"type": "volume", "source": "data", "target": "/mixed", "managed_volume": "data"}),
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"type": "Volume", "source": "data", "target": "/unknown"}),
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"target": "/neither"}),
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"target": "/sub", "managed_volume": "data", "sub_path": "team"}),
            reqwest::StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
        (
            json!({"target": "/missing", "managed_volume": "missing"}),
            reqwest::StatusCode::NOT_FOUND,
            "not_found",
        ),
    ] {
        let response = client.post(&mounts).json(&body).send().await.unwrap();
        let seen = response.status();
        let error: Value = response.json().await.unwrap();
        assert_eq!(
            (seen, error["error"]["code"].as_str()),
            (status, Some(code)),
            "{body}: {error}"
        );
    }
    let listed: Value = client
        .get(&mounts)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, empty);
    output(&home_path, remote, &["rm", "--force", &id]).await;
}

#[rstest::rstest]
#[case::canonical(true)]
#[case::legacy(false)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires native runtime, KVM and VMM_KERNEL"]
async fn cli_mounts_deliver_a_local_volume_by_name(#[case] canonical: bool) {
    let home = PerTestBoxHome::new();
    let volume = local_volume(&home, "data").await;
    let id = native_box(&home).await;
    output(&home.path, None, &["start", &id]).await;
    // A live add needs the container's init; `exec` returns once it runs.
    output(&home.path, None, &["exec", &id, "--", "true"]).await;

    let target_flag = if canonical { "--target" } else { "--box-path" };
    let mut add = vec!["mount", "add", &id, target_flag, "/data"];
    if canonical {
        add.extend(["--type", "volume", "--source", "data"]);
    } else {
        add.extend(["--volume", "data"]);
    }
    let added = output(&home.path, None, &add).await;
    let added = String::from_utf8(added).unwrap();
    assert!(added.contains("mounted"));
    assert!(added.contains(&format!("volume:{volume}")));
    let listed: Value = serde_json::from_slice(
        &output(&home.path, None, &["mount", "ls", &id, "--format", "json"]).await,
    )
    .unwrap();
    assert_eq!(
        listed,
        json!([{
            "managed_volume": volume,
            "source": "",
            "target": "/data",
            "read_only": false,
            "state": "mounted",
        }])
    );
    assert_eq!(
        output(&home.path, None, &["exec", &id, "--", "cat", "/data/probe"]).await,
        b"from host\n"
    );
    output(
        &home.path,
        None,
        &["mount", "rm", &id, target_flag, "/data"],
    )
    .await;
    assert_eq!(
        output(
            &home.path,
            None,
            &[
                "mount",
                "inspect",
                &id,
                target_flag,
                "/data",
                "--format",
                "json"
            ],
        )
        .await,
        b"null\n"
    );
    assert_eq!(
        output(&home.path, None, &["mount", "ls", &id, "--format", "json"]).await,
        b"[]\n"
    );
    assert!(
        !run(&home.path, None, &["exec", &id, "--", "cat", "/data/probe"])
            .await
            .status
            .success()
    );
    output(&home.path, None, &["rm", "--force", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires native runtime, KVM and VMM_KERNEL"]
async fn cli_mounts_remove_a_creation_time_volume() {
    let home = PerTestBoxHome::new();
    let volume = local_volume(&home, "data").await;
    let kernel = std::env::var("VMM_KERNEL").expect("VMM_KERNEL");
    let created = output(
        &home.path,
        None,
        &[
            "create",
            "--engine",
            "native",
            "--kernel",
            &kernel,
            "--kernel-format",
            "elf",
            "--network",
            "disabled",
            "--volume",
            "data:/data",
            "alpine:latest",
            "sleep",
            "300",
        ],
    )
    .await;
    let id = String::from_utf8(created).unwrap();
    let id = id.trim();
    output(&home.path, None, &["start", id]).await;
    let listed: Value = serde_json::from_slice(
        &output(&home.path, None, &["mount", "ls", id, "--format", "json"]).await,
    )
    .unwrap();
    assert_eq!(
        listed,
        json!([{
            "managed_volume": volume,
            "source": "",
            "target": "/data",
            "read_only": false,
            "state": "mounted",
        }])
    );
    assert_eq!(
        output(&home.path, None, &["exec", id, "--", "cat", "/data/probe"]).await,
        b"from host\n"
    );
    output(
        &home.path,
        None,
        &["mount", "rm", id, "--box-path", "/data"],
    )
    .await;
    assert_eq!(
        output(
            &home.path,
            None,
            &[
                "mount",
                "inspect",
                id,
                "--box-path",
                "/data",
                "--format",
                "json"
            ],
        )
        .await,
        b"null\n"
    );
    assert_eq!(
        output(&home.path, None, &["mount", "ls", id, "--format", "json"]).await,
        b"[]\n"
    );
    assert!(
        !run(&home.path, None, &["exec", id, "--", "cat", "/data/probe"])
            .await
            .status
            .success()
    );
    output(&home.path, None, &["rm", "--force", id]).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires native runtime, KVM and VMM_KERNEL"]
async fn cli_create_selects_the_native_engine() {
    let home = PerTestBoxHome::new();
    let kernel = std::env::var("VMM_KERNEL").expect("VMM_KERNEL");
    let created = output(
        &home.path,
        None,
        &[
            "create",
            "--engine",
            "native",
            "--kernel",
            &kernel,
            "--kernel-format",
            "elf",
            "--network",
            "disabled",
            "alpine:latest",
            "sleep",
            "300",
        ],
    )
    .await;
    let id = String::from_utf8(created).unwrap();
    let id = id.trim();
    output(&home.path, None, &["start", id]).await;
    assert_eq!(
        output(&home.path, None, &["mount", "ls", id, "--format", "json"]).await,
        b"[]\n"
    );
    output(&home.path, None, &["rm", "--force", id]).await;
}
