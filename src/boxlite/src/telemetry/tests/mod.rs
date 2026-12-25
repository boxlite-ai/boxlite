use super::*;
use crate::BoxIDMint;
use tempfile::tempdir;

#[test]
fn environment_controls_override_saved_settings_before_storage() {
    const CHILD: &str = "BOXLITE_TEST_USAGE_CONTROL";
    if let Ok(name) = std::env::var(CHILD) {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let state = usage::directory().unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("config.json"),
            r#"{"enabled":true,"interval":"3h"}"#,
        )
        .unwrap();
        let config = settings().unwrap();
        assert_eq!(config.disabled_by, Some(name.as_str()));
        assert_eq!(config.interval_hours, 6);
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
        assert_eq!(settings().unwrap().disabled_by, None);
        // SAFETY: this child runs one test and no other thread reads the environment.
        unsafe {
            std::env::set_var("BOXLITE_TELEMETRY", "off");
            std::env::set_var("BOXLITE_TELEMETRY_INTERVAL", "6h");
        }
        let later = settings().unwrap();
        assert_eq!(later.disabled_by, None);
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
