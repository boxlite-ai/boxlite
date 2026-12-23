//! Read the release compiler's actual output with the service's production parser.
use cp_autoscaler::service::Settings;
use std::process::Command;

#[test]
fn published_next_pool_settings_load_without_cloud_access() {
    let compiler = r#"
from test_components import EXAMPLE, stacks
from jobs.regions import canonical, compile_pool
import json
for env, stage in json.loads(EXAMPLE.read_bytes())["stages"].items():
    print(canonical(compile_pool(env, stage["deploy"], stacks(env), 7)))
"#;
    let out = Command::new("python3")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy"))
        .env("PYTHONPATH", "tests")
        .args(["-B", "-c", compiler])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let mut envs = vec![];
    for line in text.lines() {
        let mut loaded: Settings = cp_common::config::parse(line.as_bytes()).unwrap();
        assert_eq!(loaded.pool.config_version, 7);
        assert_eq!(loaded.mode, "observe");
        assert!(!loaded.test_scale_in);
        loaded.test_scale_in = true;
        assert!(loaded.policy().is_err());
        envs.push(loaded.gcp.environment);
    }
    envs.sort();
    assert_eq!(envs, ["dev", "prod", "stage"]);
}

#[test]
fn accelerated_policy_requires_an_isolated_mock_release() {
    let compiler = r#"
from test_ultra import EXAMPLE, stacks
from jobs.regions import canonical, compile_pool
import json
deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
print(canonical(compile_pool("ultra", deploy, stacks(), 7)))
"#;
    let out = Command::new("python3")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../deploy"))
        .env("PYTHONPATH", ".:tests:..")
        .args(["-B", "-c", compiler])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let settings: Settings = cp_common::config::parse(&out.stdout).unwrap();
    assert_eq!(settings.gcp.environment, "ultra");
    assert_eq!(settings.gcp.project, "boxlite-dev-project");
    assert_eq!(settings.gcp.bucket, "ultra-mock-artifacts");
    assert_eq!(settings.mode, "observe");
    assert!(settings.test_scale_in && settings.policy().is_ok());
    assert_eq!(settings.pool.max_instances, 4);
    assert_eq!(settings.pool.regions[0].max_instances, 4);
    let mut oversized = settings.clone();
    oversized.pool.max_instances = 5;
    oversized.pool.regions[0].max_instances = 5;
    assert!(oversized.policy().is_err());
    let mut normal = settings;
    normal.gcp.bucket = "ultra-artifacts".into();
    assert!(normal.policy().is_err());
    normal.test_scale_in = false;
    assert!(normal.policy().is_ok());
}

#[test]
fn missing_configuration_exits_before_clients_start() {
    let out = Command::new(env!("CARGO_BIN_EXE_autoscaler-next"))
        .env_clear()
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("CP_SCALER_CONFIG required")
    );
}
