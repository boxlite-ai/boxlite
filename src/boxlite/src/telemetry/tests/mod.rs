use super::*;
use crate::BoxIDMint;
use tempfile::tempdir;

#[test]
fn environment_controls_override_saved_settings_before_storage() {
    const CHILD: &str = "BOXLITE_TEST_USAGE_CONTROL";
    if let Ok(name) = std::env::var(CHILD) {
        let dir = tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("telemetry.json"),
            r#"{"enabled":true,"interval":"3h"}"#,
        )
        .unwrap();
        let config = settings(home).unwrap();
        assert_eq!(config.disabled_by, Some(name.as_str()));
        assert_eq!(config.interval_hours, 6);
        let collector = Telemetry(usage::Usage::test(home, Sdk::Python));
        collector.record(Kind::Create, Some(&BoxIDMint::mint()), true, None);
        assert_eq!(std::fs::read_dir(home).unwrap().count(), 1);
        return;
    }
    for (name, value) in [("DO_NOT_TRACK", "1"), ("BOXLITE_TELEMETRY", "off")] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "telemetry::tests::environment_controls_override_saved_settings_before_storage",
            ])
            .env_remove("BOXLITE_TELEMETRY")
            .env_remove("DO_NOT_TRACK")
            .env(name, value)
            .env(CHILD, name)
            .env("BOXLITE_TELEMETRY_INTERVAL", "6h")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
