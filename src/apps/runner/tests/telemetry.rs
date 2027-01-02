//! Launch the service without a config file. It must unwind started exporters
//! and preserve the startup error, even on a host without KVM.
use std::process::Command;

#[test]
fn runner_telemetry_follows_the_optional_endpoint() {
    let run = |endpoint: Option<&str>, interval: &str| {
        let mut runner = Command::new(env!("CARGO_BIN_EXE_cp-runner"));
        runner
            .env_remove("CP_OTLP_URL")
            .env("OTEL_METRIC_EXPORT_INTERVAL", interval);
        if let Some(url) = endpoint {
            runner.env("CP_OTLP_URL", url);
        }
        let output = runner.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let usage = "usage: cp-runner CONFIG.json";
    assert!(run(None, "0").contains(usage));
    let endpoint = "http://127.0.0.1:1";
    assert!(run(Some(endpoint), "0").contains("invalid OTEL_METRIC_EXPORT_INTERVAL"));
    assert!(run(Some(endpoint), "5000").contains(usage));
    let error = run(Some("http://user:private@127.0.0.1:1"), "5000");
    assert!(error.contains("invalid OTLP settings"));
    assert!(!error.contains("private"));
}
