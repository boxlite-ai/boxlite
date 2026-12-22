//! Management works offline, including when a server owns the runtime home.
use assert_cmd::Command;
use predicates::str::contains;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boxlite"));
    command
        .env("BOXLITE_HOME", home)
        .env("XDG_STATE_HOME", home.with_extension("state"))
        .env("HOME", home.with_extension("user"))
        .env_remove("DO_NOT_TRACK")
        .env_remove("BOXLITE_TELEMETRY")
        .env_remove("BOXLITE_TELEMETRY_URL")
        .env("BOXLITE_REST_URL", "http://127.0.0.1:1")
        .arg("telemetry");
    command
}

#[test]
fn telemetry_setting_survives_new_processes_and_isolates_users() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("one");
    let other = dir.path().join("two");
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (default)"))
        .stdout(contains(
            "https://telemetry.boxlite.ai/v1/sdk-usage (default)",
        ));
    assert!(!home.exists());
    for _ in 0..2 {
        cli(&home)
            .env("BOXLITE_HOME", &other)
            .arg("disable")
            .arg("--home")
            .arg(&home)
            .assert()
            .success();
    }
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("disabled (user setting)"));
    cli(&other)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (default)"));
    assert_eq!(
        fs::read_to_string(home.join("telemetry.json")).unwrap(),
        r#"{"enabled":false}"#
    );
    cli(&home).arg("enable").assert().success();
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (user setting)"));
    assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
}

#[test]
fn telemetry_url_override_never_replaces_the_saved_destination_or_enables_reporting() {
    let secure = "https://reports.example.org:8443/team/events";
    let local = "http://127.0.0.1:4318/v1/events";
    check_url_override(secure, "https://staging.example.org/ingest");
    check_url_override(secure, local);
    check_url_override(local, secure);
}

fn check_url_override(saved: &str, override_url: &str) {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let file = home.join("telemetry.json");
    fs::write(&file, serde_json::json!({"endpoint": saved}).to_string()).unwrap();
    cli(home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (default)"))
        .stdout(contains(format!("{saved} (telemetry.json)")));
    for (action, enabled) in [("disable", false), ("enable", true)] {
        cli(home)
            .env("BOXLITE_TELEMETRY_URL", override_url)
            .arg(action)
            .assert()
            .success();
        let config: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            config,
            serde_json::json!({"enabled": enabled, "endpoint": saved})
        );
        let state = if enabled { "enabled" } else { "disabled" };
        cli(home)
            .env("BOXLITE_TELEMETRY_URL", override_url)
            .arg("status")
            .assert()
            .success()
            .stdout(contains(format!("Telemetry: {state} (user setting)")))
            .stdout(contains(format!("{override_url} (BOXLITE_TELEMETRY_URL)")));
        cli(home)
            .arg("status")
            .assert()
            .success()
            .stdout(contains(format!("{saved} (telemetry.json)")));
    }
}

#[test]
fn telemetry_invalid_destination_does_not_fall_back_or_print_credentials() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let file = home.join("telemetry.json");
    fs::write(&file, r#"{"enabled":true,"endpoint":"ftp://test.invalid"}"#).unwrap();
    cli(home)
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("telemetry.json"));
    cli(home)
        .env("BOXLITE_TELEMETRY_URL", "https://test.invalid/events")
        .arg("status")
        .assert()
        .success()
        .stdout(contains("https://test.invalid/events"));
    fs::write(
        &file,
        r#"{"enabled":true,"endpoint":"https://local.example.org/events"}"#,
    )
    .unwrap();
    for value in [
        "",
        "bad-url",
        "ftp://test.invalid",
        "http:test.invalid",
        "http://user:private@test.invalid/events",
        "https://user:private@test.invalid/events",
    ] {
        let result = cli(home)
            .env("BOXLITE_TELEMETRY_URL", value)
            .arg("status")
            .assert()
            .failure()
            .stderr(contains("BOXLITE_TELEMETRY_URL"));
        let output = result.get_output();
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("private"));
        }
    }
}

#[test]
fn telemetry_preview_is_offline_and_contains_only_examples() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("not-created");
    let preview = || {
        let result = cli(&home).arg("preview").assert().success();
        serde_json::from_slice::<serde_json::Value>(&result.get_output().stdout).unwrap()
    };
    let body = preview();
    assert_eq!(body.as_array().unwrap().len(), 3);
    for request in body.as_array().unwrap() {
        assert_eq!(request["v"], 1);
        assert_eq!(request["installation_id"], body[0]["installation_id"]);
        assert_eq!(request.as_object().unwrap().len(), 3);
    }
    assert_eq!(body[0]["active_today"]["os"], "linux");
    assert_eq!(body[0]["active_today"]["arch"], "x86_64");
    assert_eq!(body[0]["active_today"]["timezone"], "Etc/UTC");
    assert_eq!(body[0]["active_today"]["wsl2"], true);
    assert_eq!(body[1]["pending_days"][0]["counts"]["box.start"], 1);
    assert_eq!(body[2]["events"][0]["event"], "box.start");
    assert_eq!(body, preview());
    assert!(!home.exists());
}

#[test]
fn telemetry_reports_a_broken_preference_and_can_replace_it() {
    let home = tempdir().unwrap();
    let file = home.path().join("telemetry.json");
    fs::write(&file, "invalid json").unwrap();
    cli(home.path())
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("paused"));
    cli(home.path()).arg("disable").assert().success();
    assert_eq!(fs::read_to_string(file).unwrap(), r#"{"enabled":false}"#);
}

#[test]
fn telemetry_uses_config_home_and_preserves_an_unreplaceable_setting() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("from-config");
    let config = dir.path().join("boxlite.json");
    fs::write(&config, serde_json::json!({"home_dir":home}).to_string()).unwrap();
    Command::new(env!("CARGO_BIN_EXE_boxlite"))
        .env("XDG_STATE_HOME", home.with_extension("state"))
        .env("HOME", home.with_extension("user"))
        .env_remove("BOXLITE_HOME")
        .arg("--config")
        .arg(config)
        .args(["telemetry", "disable"])
        .assert()
        .success();
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("disabled (user setting)"));

    let broken = dir.path().join("blocked");
    let original = broken.join("telemetry.json");
    fs::create_dir_all(&original).unwrap();
    cli(&broken)
        .arg("enable")
        .assert()
        .failure()
        .stderr(contains("saving telemetry preference"));
    assert!(original.is_dir());
    assert_eq!(fs::read_dir(&broken).unwrap().count(), 1);
}

#[test]
fn telemetry_disable_covers_other_homes_for_the_same_user() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("home-a");
    let b = dir.path().join("home-b");
    cli(&a).arg("disable").assert().success();
    cli(&a)
        .env("BOXLITE_HOME", &b)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("disabled (user setting)"));
}
