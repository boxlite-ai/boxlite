//! Management works offline, including when a server owns the runtime home.
use assert_cmd::Command;
use predicates::str::contains;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn state(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.with_extension("user")
            .join("Library/Application Support/BoxLite/telemetry")
    } else {
        home.with_extension("state").join("boxlite/telemetry")
    }
}

fn config(home: &Path) -> PathBuf {
    let root = state(home);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .unwrap();
    root.join("config.json")
}

fn cli(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boxlite"));
    command
        .env("BOXLITE_HOME", home)
        .env("XDG_STATE_HOME", home.with_extension("state"))
        .env("HOME", home.with_extension("user"))
        .env_remove("DO_NOT_TRACK")
        .env_remove("BOXLITE_TELEMETRY")
        .env_remove("BOXLITE_TELEMETRY_URL")
        .env_remove("BOXLITE_TELEMETRY_INTERVAL")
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
        fs::read_to_string(config(&home)).unwrap(),
        r#"{"enabled":false}"#
    );
    cli(&home).arg("enable").assert().success();
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (user setting)"));
    assert!(!home.exists());
    assert_eq!(
        fs::metadata(state(&home)).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(config(&home)).unwrap().permissions().mode() & 0o777,
        0o600
    );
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
    let home = &dir.path().join("runtime");
    let file = config(home);
    fs::write(
        &file,
        serde_json::json!({"endpoint": saved, "interval":"3h"}).to_string(),
    )
    .unwrap();
    cli(home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("enabled (default)"))
        .stdout(contains(format!("{saved} (config.json)")));
    for (action, enabled) in [("disable", false), ("enable", true)] {
        cli(home)
            .env("BOXLITE_TELEMETRY_URL", override_url)
            .env("BOXLITE_TELEMETRY_INTERVAL", "8h")
            .arg(action)
            .assert()
            .success();
        let config: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            config,
            serde_json::json!({"enabled": enabled, "endpoint": saved, "interval":"3h"})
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
            .stdout(contains("Usage interval: 3h"))
            .stdout(contains(format!("{saved} (config.json)")));
    }
}

#[test]
fn telemetry_invalid_destination_does_not_fall_back_or_print_credentials() {
    let dir = tempdir().unwrap();
    let home = &dir.path().join("runtime");
    let file = config(home);
    fs::write(&file, r#"{"enabled":true,"endpoint":"ftp://test.invalid"}"#).unwrap();
    cli(home)
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("config.json"));
    cli(home)
        .env("BOXLITE_TELEMETRY_URL", "https://test.invalid/events")
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("config.json"));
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
fn telemetry_help_lists_only_reporting_controls() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("not-created");
    let help = cli(&home).arg("--help").assert().success();
    let output = String::from_utf8_lossy(&help.get_output().stdout);
    for action in ["status", "enable", "disable"] {
        assert!(
            output
                .lines()
                .any(|line| line.split_whitespace().next() == Some(action))
        );
    }
    assert!(!output.contains("preview"));
    cli(&home).arg("preview").assert().code(2).stdout("");
    assert!(!home.exists());
}

#[test]
fn telemetry_reports_a_broken_preference_and_can_replace_it() {
    let user = tempdir().unwrap();
    let home = &user.path().join("runtime");
    let file = config(home);
    fs::write(&file, "invalid json").unwrap();
    cli(home)
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("paused"));
    cli(home).arg("disable").assert().success();
    assert_eq!(fs::read_to_string(file).unwrap(), r#"{"enabled":false}"#);
}

#[test]
fn telemetry_preserves_an_unreplaceable_setting() {
    let dir = tempdir().unwrap();
    let broken = dir.path().join("blocked");
    let original = config(&broken);
    fs::create_dir_all(&original).unwrap();
    cli(&broken)
        .arg("enable")
        .assert()
        .failure()
        .stderr(contains("saving telemetry preference"));
    assert!(original.is_dir());
    assert!(!broken.exists());
    cli(&broken)
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("paused"));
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

#[test]
fn telemetry_controls_ignore_runtime_config_and_share_one_user_directory() {
    let user = tempdir().unwrap();
    let home = user.path().join("absent");
    let invalid = user.path().join("broken.json");
    fs::write(&invalid, "{").unwrap();
    for action in ["disable", "status", "enable"] {
        cli(&home)
            .args([action, "--home", "relative", "--config"])
            .arg(&invalid)
            .assert()
            .success();
        if action == "disable" {
            cli(&home)
                .env("BOXLITE_HOME", user.path().join("other"))
                .arg("status")
                .assert()
                .success()
                .stdout(contains("disabled (user setting)"));
        }
    }
    assert!(!home.exists());
}

#[test]
fn telemetry_status_keeps_the_destination_visible_when_disabled() {
    let user = tempdir().unwrap();
    cli(&user.path().join("runtime"))
        .env("DO_NOT_TRACK", "1")
        .env("BOXLITE_TELEMETRY_INTERVAL", "2h")
        .arg("status")
        .assert()
        .success()
        .stdout(contains("disabled (DO_NOT_TRACK)"))
        .stdout(contains("Usage interval: 2h"))
        .stdout(contains(
            "https://telemetry.boxlite.ai/v1/sdk-usage (default)",
        ));
}

#[test]
fn telemetry_invalid_user_config_always_pauses_reporting() {
    let user = tempdir().unwrap();
    let home = user.path().join("runtime");
    let file = config(&home);
    for raw in [
        "[]",
        "null",
        r#"{"enabled":null}"#,
        r#"{"enabled":"true"}"#,
        r#"{"endpoint":2}"#,
        r#"{"interval":null}"#,
        r#"{"interval":"0h"}"#,
        r#"{"interval":"25h"}"#,
        r#"{"enabld":false}"#,
        r#"{"enabled":false,"enabled":true}"#,
    ] {
        fs::write(&file, raw).unwrap();
        cli(&home)
            .env("BOXLITE_TELEMETRY_INTERVAL", "3h")
            .arg("status")
            .assert()
            .failure()
            .stderr(contains("paused"));
    }
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(user.path().join("missing"), &file).unwrap();
    cli(&home)
        .arg("status")
        .assert()
        .failure()
        .stderr(contains("paused"));
}

#[test]
fn telemetry_disable_preserves_identity_and_discards_pending_data() {
    let user = tempdir().unwrap();
    let home = user.path().join("runtime");
    let root = state(&home);
    cli(&home).arg("enable").assert().success();
    let uuid = r#"{"installation_id":"599dfba6-6874-4f83-b22c-61b1d6a5ffbf","salt":"0f8fad5b-d9cb-469f-a165-70867728950e"}"#;
    fs::write(root.join("identity.json"), uuid).unwrap();
    for dir in ["pending", "sending"] {
        let dir = root.join("spool/receiver").join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("trace.jsonl"), "pending").unwrap();
    }
    cli(&home).arg("disable").assert().success();
    assert!(!root.join("spool").exists());
    assert_eq!(
        fs::read_to_string(root.join("identity.json")).unwrap(),
        uuid
    );
    cli(&home)
        .env("BOXLITE_TELEMETRY", "off")
        .arg("enable")
        .assert()
        .success();
    cli(&home)
        .env("BOXLITE_TELEMETRY", "off")
        .arg("status")
        .assert()
        .success()
        .stdout(contains("disabled (BOXLITE_TELEMETRY)"))
        .stdout(contains(root.display().to_string()));
}

#[test]
fn telemetry_interval_defaults_and_environment_boundaries() {
    let user = tempdir().unwrap();
    let home = user.path().join("runtime");
    cli(&home)
        .arg("status")
        .assert()
        .success()
        .stdout(contains("Usage interval: 24h"));
    fs::write(config(&home), r#"{"interval":"6h"}"#).unwrap();
    for (input, expected) in [
        ("1h", 1),
        ("24h", 24),
        ("", 24),
        ("0h", 24),
        ("25h", 24),
        ("6m", 24),
    ] {
        cli(&home)
            .env("BOXLITE_TELEMETRY_INTERVAL", input)
            .arg("status")
            .assert()
            .success()
            .stdout(contains(format!("Usage interval: {expected}h")));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn telemetry_uses_the_user_state_default_without_xdg() {
    let user = tempdir().unwrap();
    let path = user.path().join(".local/state/boxlite/telemetry");
    cli(&user.path().join("unused"))
        .env_remove("XDG_STATE_HOME")
        .env("HOME", user.path())
        .env("BOXLITE_HOME", "relative")
        .arg("status")
        .assert()
        .success()
        .stdout(contains(path.display().to_string()));
    assert!(!path.exists());
}
