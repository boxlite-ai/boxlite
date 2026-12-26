use super::*;
use crate::BoxIDMint;
use tempfile::tempdir;

#[test]
fn environment_controls_override_saved_settings_before_storage() {
    const CHILD: &str = "BOXLITE_TEST_USAGE_CONTROL";
    if std::env::var_os(CHILD).is_some() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let state = usage::directory().unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("config.json"),
            r#"{"enabled":true,"interval":"3h"}"#,
        )
        .unwrap();
        assert!(config::allowed(&state).unwrap().is_none());
        let client = usage::Usage::test(home, Sdk::Python);
        client.operation(usage::Operation::Create(
            &BoxIDMint::mint(),
            &["box.create"],
        ));
        assert!(!home.join("test-state").exists());
        assert_eq!(std::fs::read_dir(state).unwrap().count(), 1);
        return;
    }
    for (name, value) in [("DO_NOT_TRACK", "1"), ("BOXLITE_TELEMETRY", "off")] {
        let user = tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "telemetry::tests::environment_controls_override_saved_settings_before_storage",
            ])
            .env_remove("BOXLITE_TELEMETRY")
            .env_remove("DO_NOT_TRACK")
            .env(name, value)
            .env("HOME", user.path())
            .env("XDG_STATE_HOME", user.path())
            .env(CHILD, name)
            .env("BOXLITE_TELEMETRY_INTERVAL", "6h")
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn environment_controls_are_read_once_per_process() {
    const CHILD: &str = "BOXLITE_TEST_USAGE_ENVIRONMENT";
    if std::env::var_os(CHILD).is_some() {
        let state = usage::directory().unwrap();
        assert!(config::allowed(&state).unwrap().is_some());
        // SAFETY: this child runs one test and no other thread reads the environment.
        unsafe {
            std::env::set_var("BOXLITE_TELEMETRY", "off");
            std::env::set_var("BOXLITE_TELEMETRY_INTERVAL", "6h");
        }
        let later = config::allowed(&state).unwrap().unwrap();
        assert_eq!(later.interval_hours, 24);
        return;
    }
    let user = tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "telemetry::tests::environment_controls_are_read_once_per_process",
        ])
        .env_remove("BOXLITE_TELEMETRY")
        .env_remove("BOXLITE_TELEMETRY_INTERVAL")
        .env_remove("DO_NOT_TRACK")
        .env("HOME", user.path())
        .env("XDG_STATE_HOME", user.path())
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success());
}

fn saved(raw: &str) -> std::io::Result<Option<config::Settings>> {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("config.json"), raw).unwrap();
    config::allowed(dir.path())
}

#[test]
fn a_saved_config_sets_the_receiver_the_interval_and_the_switch() {
    let dir = tempdir().unwrap();
    let defaults = config::allowed(dir.path()).unwrap().unwrap();
    assert_eq!(defaults.endpoint.as_str(), ENDPOINT);
    assert_eq!(defaults.interval_hours, 24);

    let custom = saved(r#"{"endpoint":"http://127.0.0.1:9/v1/sdk-usage","interval":"3h"}"#);
    let custom = custom.unwrap().unwrap();
    assert_eq!(custom.endpoint.as_str(), "http://127.0.0.1:9/v1/sdk-usage");
    assert_eq!(custom.interval_hours, 3);

    assert!(saved(r#"{"enabled":false}"#).unwrap().is_none());
    // An opt-out holds even beside a receiver that would be rejected.
    let disabled = saved(r#"{"enabled":false,"endpoint":"not a url"}"#);
    assert!(disabled.unwrap().is_none());
    assert!(saved(r#"{"enabled":true}"#).unwrap().is_some());
}

#[test]
fn an_invalid_saved_config_is_an_error_and_never_a_default() {
    for raw in [
        "{",
        "[]",
        r#"{"enabled":null}"#,
        r#"{"unknown":1}"#,
        r#"{"interval":"25h"}"#,
        r#"{"interval":"0h"}"#,
        r#"{"endpoint":"ftp://example.org/v1"}"#,
        r#"{"endpoint":"https://user:secret@example.org/v1"}"#,
        r#"{"endpoint":"https://example.org/v1?key=1"}"#,
    ] {
        let error = saved(raw).err().unwrap_or_else(|| panic!("accepted {raw}"));
        assert!(!error.to_string().contains("secret"), "{raw}");
    }
}
