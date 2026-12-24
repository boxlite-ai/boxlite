use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;

mod common;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_serve_historical_port_rewritten_and_reopened() {
    use boxlite::{
        BoxOptions, BoxliteOptions, BoxliteRestOptions, BoxliteRuntime, NetworkSpec, RootfsSpec,
    };
    use boxlite_test_utils::{home::PerTestBoxHome, test_registries};
    use serde_json::{Value, json};

    let home = PerTestBoxHome::new();
    let host = "api.example.com:8443";
    let id = {
        let local = BoxliteRuntime::new(BoxliteOptions {
            home_dir: home.path.clone(),
            image_registries: test_registries(),
            ..Default::default()
        })
        .unwrap();
        let bx = local
            .create(
                BoxOptions {
                    rootfs: RootfsSpec::Image("alpine:latest".into()),
                    network: NetworkSpec::Enabled {
                        allow_net: vec![host.into()],
                    },
                    auto_delete: Some(0),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let id = bx.id().to_string();
        local.shutdown(Some(10)).await.unwrap();
        id
    };
    // Reproduce the on-disk shape of an old Box, without the rule syntax marker.
    let db = rusqlite::Connection::open(home.path.join("db/boxlite.db")).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE box_config SET json=json_remove(json, '$.options.deny_net')
         WHERE id=?1 AND json_type(json, '$.options.deny_net')='array'",
            [&id],
        )
        .unwrap(),
        1
    );
    drop(db);
    let mut serve = common::serve::ServeChild::start_with_home(home, &[], None, None);
    let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new(serve.url())).unwrap();
    let client = reqwest::Client::new();
    let url = format!("{}/v1/boxes/{id}", serve.url());
    let check = async |server: &common::serve::ServeChild, extended: bool| {
        let saved = runtime
            .get_info(&id)
            .await
            .unwrap()
            .unwrap()
            .network
            .unwrap()
            .outbound;
        assert_eq!(saved.allow_net, [host]);
        assert_eq!(saved.deny_net, extended.then(Vec::new));
        let details: Value = client
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let output = server.client(&["inspect", &id]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let inspect: Value = serde_json::from_slice(&output.stdout).unwrap();
        let expected = extended.then(|| json!([]));
        assert_eq!(
            details["network"]["outbound"].get("deny_net"),
            expected.as_ref()
        );
        assert_eq!(
            inspect[0]["Network"]["Outbound"].get("DenyNet"),
            expected.as_ref()
        );
    };
    check(&serve, false).await;
    let bx = runtime.get(&id).await.unwrap().unwrap();
    bx.start().await.unwrap();
    let reply: Value = client
        .put(format!("{url}/network/outbound"))
        .json(&json!({"mode":"enabled","allow_net":[host]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(reply.get("deny_net").is_none());
    check(&serve, true).await;
    bx.stop().await.unwrap();
    serve.restart();
    check(&serve, true).await;
    runtime.remove(&id, true).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_serve_roundtrip() {
    use boxlite::{BoxliteRestOptions, BoxliteRuntime};
    use boxlite_test_utils::outbound::GuestDestination;
    use serde_json::{Value, json};
    let serve = common::serve::ServeChild::start();
    let client = reqwest::Client::new();
    let boxes = format!("{}/v1/boxes", serve.url());
    let blocked = GuestDestination::bind();
    let neighbor = GuestDestination::bind();
    let rules = json!([blocked.rule()]);
    let response = client
        .post(&boxes)
        .json(&json!({
            "image":"alpine:latest", "network":{"outbound":{"mode":"enabled", "deny_net":rules}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let created: Value = response.json().await.unwrap();
    let id = created["box_id"].as_str().unwrap();
    let url = format!("{boxes}/{id}");
    let update = format!("{url}/network/outbound");
    let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new(serve.url())).unwrap();
    let bx = runtime.get(id).await.unwrap().unwrap();
    bx.start().await.unwrap();
    let check = async |mode: &str, clear: bool| {
        let details: Value = client
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let out = serve.client(&["inspect", id]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let display: Value = serde_json::from_slice(&out.stdout).unwrap();
        let net = &display[0]["Network"];
        let expected = (!clear).then_some(&rules);
        assert_eq!(details["network"]["outbound"]["mode"], mode);
        assert_eq!(details["network"]["outbound"].get("deny_net"), expected);
        assert_eq!(net["Outbound"]["Mode"], mode);
        assert_eq!(net["Outbound"].get("DenyNet"), expected);
        assert!(net["Inbound"].get("DenyNet").is_none());
        assert!(details["network"]["inbound"].get("deny_net").is_none());
        blocked.check(&bx, clear).await;
        neighbor.check(&bx, mode == "enabled").await;
    };
    check("enabled", false).await;
    let omitted = client
        .put(&update)
        .json(&json!({"mode":"enabled"}))
        .send()
        .await
        .unwrap();
    assert!(omitted.status().is_client_error());
    for (mode, denies) in [
        ("disabled", rules.clone()),
        ("enabled", rules.clone()),
        ("enabled", json!([])),
    ] {
        let reply: Value = client
            .put(&update)
            .json(&json!({"mode":mode,"deny_net":denies}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["deny_net"], denies);
        check(mode, denies == json!([])).await;
    }
    runtime.remove(id, true).await.unwrap();
}

/// No args and no --latest
#[test]
fn test_inspect_no_args() {
    let ctx = common::boxlite();
    ctx.new_cmd()
        .args(["inspect"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "required arguments were not provided",
        ));
}

#[test]
fn test_inspect_nonexistent() {
    let mut ctx = common::boxlite();
    ctx.cmd
        .args(["inspect", "no-such-box-123"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no such"))
        .stdout(predicate::str::contains("[]"));
}

#[test]
fn test_inspect_by_name() {
    let mut ctx = common::boxlite();
    let name = "inspect-by-name";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();
    let output = ctx.new_cmd().args(["inspect", name]).output().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("inspect output should be valid JSON");
    let arr = v.as_array().expect("inspect output should be a JSON array");
    assert_eq!(arr.len(), 1, "single box => array of one");
    let obj = arr[0].as_object().expect("first element should be object");
    assert!(obj.contains_key("Id"), "JSON should contain Id");
    assert!(obj.contains_key("Image"), "JSON should contain Image");
    assert!(obj.contains_key("Status"), "JSON should contain Status");
    assert_eq!(
        obj.get("Image").and_then(|s| s.as_str()),
        Some("alpine:latest")
    );

    ctx.cleanup_box(name);
}

#[test]
fn test_inspect_by_id() {
    let mut ctx = common::boxlite();
    let create_out = ctx.cmd.args(["create", "alpine:latest"]).output().unwrap();
    assert!(create_out.status.success());
    let id = String::from_utf8(create_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(id.len() >= 12, "id should be at least 12 chars");

    let output = ctx.new_cmd().args(["inspect", &id]).output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("inspect output should be valid JSON");
    let arr = v.as_array().expect("inspect output should be a JSON array");
    assert_eq!(arr.len(), 1);
    let obj = arr[0].as_object().expect("first element should be object");
    assert_eq!(obj.get("Id").and_then(|s| s.as_str()), Some(id.as_str()));

    ctx.cleanup_box(&id);
}

#[test]
fn test_inspect_format_json() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-json";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();
    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "json", name])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let _: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("--format json should produce valid JSON");

    ctx.cleanup_box(name);
}

#[test]
fn test_inspect_format_yaml() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-yaml";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();
    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "yaml", name])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let _: serde_yaml::Value =
        serde_yaml::from_str(stdout.trim()).expect("--format yaml should produce valid YAML");

    ctx.cleanup_box(name);
}

#[test]
fn test_inspect_format_template_state() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-template";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();

    // boxlite inspect --format '{{.State}}' hellobox
    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "{{.State}}", name])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    // State is an object with status, running, pid; output may be JSON or single line
    assert!(
        stdout.contains("running") || stdout.contains("configured") || stdout.contains("stopped"),
        "template {{.State}} output should contain status value; got: {}",
        stdout.trim()
    );

    ctx.cleanup_box(name);
}

/// {{json .State}} outputs JSON (Podman/Docker aligned).
#[test]
fn test_inspect_format_template_json_state() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-json-state";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();

    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "{{json .State}}", name])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap().trim().to_string();
    let v: serde_json::Value =
        serde_json::from_str(&stdout).expect("{{json .State}} should produce valid JSON");
    let obj = v.as_object().expect("should be object");
    assert!(obj.contains_key("Status"));
    assert!(obj.contains_key("Running"));
    assert!(obj.contains_key("Pid"));

    ctx.cleanup_box(name);
}

/// Invalid format (e.g. xml, foo)
#[test]
fn test_inspect_format_invalid() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-invalid";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();

    for bad_format in ["xml", "foo", "XML"] {
        let output = ctx
            .new_cmd()
            .args(["inspect", "--format", bad_format, name])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "format {:?} should fail",
            bad_format
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Unknown format") || stderr.contains("Valid formats"),
            "stderr should mention unknown/valid format; got: {}",
            stderr
        );
    }

    ctx.cleanup_box(name);
}

#[test]
fn test_inspect_format_table_rejected() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-table";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();

    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "table", name])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("inspect does not support table format"),
        "stderr should say table not supported; got: {}",
        stderr
    );

    ctx.cleanup_box(name);
}

/// Template '{{"\n"}}' must not choke
#[test]
fn test_inspect_format_template_newline() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-newline";
    let _ = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output();

    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", r#"{{"\n"}}"#, name])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.trim().is_empty(),
        "template newline should produce empty output; got: {:?}",
        stdout
    );

    ctx.cleanup_box(name);
}

/// Single-field template {{.Id}}
#[test]
fn test_inspect_format_template_single_field_id() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-id";
    let create_out = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output()
        .unwrap();
    assert!(create_out.status.success());
    let expected_id = String::from_utf8(create_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    let output = ctx
        .new_cmd()
        .args(["inspect", "--format", "{{.Id}}", name])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let got = String::from_utf8(output.stdout).unwrap().trim().to_string();
    assert_eq!(got, expected_id, "{{.Id}} should match create output id");

    ctx.cleanup_box(name);
}

/// Template alias {{.ID}} and {{.ImageID}} work like {{.Id}} / {{.Image}}.
#[test]
fn test_inspect_format_template_alias_id_and_image() {
    let mut ctx = common::boxlite();
    let name = "inspect-format-alias";
    let create_out = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output()
        .unwrap();
    assert!(create_out.status.success());
    let expected_id = String::from_utf8(create_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    let out_id = ctx
        .new_cmd()
        .args(["inspect", "--format", "{{.ID}}", name])
        .output()
        .unwrap();
    assert!(
        out_id.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_id.stderr)
    );
    assert_eq!(
        String::from_utf8(out_id.stdout).unwrap().trim(),
        expected_id,
        "{{.ID}} should match create output id"
    );

    let out_image = ctx
        .new_cmd()
        .args(["inspect", "--format", "{{.ImageID}}", name])
        .output()
        .unwrap();
    assert!(
        out_image.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_image.stderr)
    );
    assert_eq!(
        String::from_utf8(out_image.stdout).unwrap().trim(),
        "alpine:latest",
        "{{.ImageID}} should output image"
    );

    ctx.cleanup_box(name);
}

/// Multiple IDs
#[test]
fn test_inspect_multiple_ids() {
    let ctx = common::boxlite();
    let name1 = "inspect-multi-1";
    let name2 = "inspect-multi-2";
    let c1 = ctx
        .new_cmd()
        .args(["create", "--name", name1, "alpine:latest"])
        .output()
        .unwrap();
    assert!(
        c1.status.success(),
        "create {}: {}",
        name1,
        String::from_utf8_lossy(&c1.stderr)
    );
    let c2 = ctx
        .new_cmd()
        .args(["create", "--name", name2, "alpine:latest"])
        .output()
        .unwrap();
    assert!(
        c2.status.success(),
        "create {}: {}",
        name2,
        String::from_utf8_lossy(&c2.stderr)
    );

    let output = ctx
        .new_cmd()
        .args(["inspect", name1, name2])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("inspect output should be valid JSON");
    let arr = v.as_array().expect("inspect output should be a JSON array");
    assert_eq!(arr.len(), 2, "inspect id1 id2 => array of two");
    let ids: Vec<&str> = arr
        .iter()
        .filter_map(|o| o.get("Id").and_then(|s| s.as_str()))
        .collect();
    assert_eq!(ids.len(), 2);
    let names: Vec<&str> = arr
        .iter()
        .filter_map(|o| o.get("Name").and_then(|s| s.as_str()))
        .collect();
    assert!(names.contains(&name1));
    assert!(names.contains(&name2));

    ctx.cleanup_box(name1);
    ctx.cleanup_box(name2);
}

/// --latest: inspect the most recently created box.
#[test]
fn test_inspect_latest() {
    let mut ctx = common::boxlite();
    let name = "inspect-latest-box";
    let create_out = ctx
        .cmd
        .args(["create", "--name", name, "alpine:latest"])
        .output()
        .unwrap();
    assert!(create_out.status.success());
    let expected_id = String::from_utf8(create_out.stdout)
        .unwrap()
        .trim()
        .to_string();

    let output = ctx
        .new_cmd()
        .args(["inspect", "--latest"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("inspect --latest output should be valid JSON");
    let arr = v.as_array().expect("inspect output should be a JSON array");
    assert_eq!(arr.len(), 1);
    let obj = arr[0].as_object().expect("first element should be object");
    assert_eq!(
        obj.get("Id").and_then(|s| s.as_str()),
        Some(expected_id.as_str())
    );
    assert_eq!(obj.get("Name").and_then(|s| s.as_str()), Some(name));

    ctx.cleanup_box(name);
}

/// --latest with no boxes: use isolated empty home so there are no boxes
#[test]
fn test_inspect_latest_no_boxes() {
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_boxlite"))
        .timeout(Duration::from_secs(60))
        .arg("--home")
        .arg(temp.path())
        .args(["inspect", "--latest"])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "inspect --latest with no boxes must fail; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no boxes to inspect"),
        "stderr should mention no boxes to inspect; got: {}",
        stderr
    );
}

/// --latest and BOX arguments are mutually exclusive
#[test]
fn test_inspect_latest_and_ref_fail() {
    let ctx = common::boxlite();
    let output = ctx
        .new_cmd()
        .args(["inspect", "--latest", "some-id"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--latest") && stderr.contains("cannot be used with"),
        "stderr should say --latest cannot be used with box arguments; got: {}",
        stderr
    );
}
