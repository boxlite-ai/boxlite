use assert_cmd::Command;
use predicates::str::contains;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use tempfile::tempdir;

fn cli() -> Command {
    Command::new(assert_cmd::cargo::cargo_bin!("boxlite"))
}

#[test]
fn cloud_app_reports_the_installed_boxlite_version() {
    let version = env!("CARGO_PKG_VERSION");
    cli()
        .arg("--version")
        .assert()
        .success()
        .stdout(format!("boxlite {version}\n"));
    cli()
        .env("BOXLITE_CLI_VERSION", "0.0.0")
        .args(["app", "--version"])
        .assert()
        .success()
        .stdout(format!("boxlite app {version}\n"));
}

#[test]
fn cloud_app_help_and_reference_work_without_a_context() {
    let dir = tempdir().unwrap();
    for (args, expected) in [
        (vec!["--help"], "Usage: boxlite app [OPTIONS]"),
        (vec!["db", "proxy", "--help"], "Usage: boxlite app db proxy"),
        (vec!["docs", "reference", "deploy"], "boxlite app deploy"),
    ] {
        cli()
            .current_dir(dir.path())
            .env("BOXLITE_CONTEXT", "absent")
            .arg("--home")
            .arg(dir.path())
            .arg("app")
            .args(args)
            .assert()
            .success()
            .stdout(contains(expected));
    }
    cli()
        .args(["help", "app", "db", "proxy"])
        .assert()
        .success()
        .stdout(contains("Usage: boxlite app db proxy"));
}

#[test]
fn cloud_app_preserves_a_leading_option_terminator() {
    cli()
        .args(["app", "--", "--version"])
        .assert()
        .code(1)
        .stderr(contains("unrecognized subcommand '--version'"));
}

#[test]
fn app_parse_errors_use_the_json_error_contract() {
    let result = cli()
        .args(["app", "--json", "does-not-exist"])
        .assert()
        .code(1)
        .stdout("");
    let body: Value = serde_json::from_slice(&result.get_output().stderr).unwrap();
    assert_eq!(body["error"]["code"], "usage");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does-not-exist")
    );
}

#[test]
fn cloud_app_preview_streams_the_selected_environments_bytes_to_stdout() {
    let dir = tempdir().unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/api/v1/org", server.local_addr().unwrap());
    let jpeg = [0xff, 0xd8, 0x00, 0x83, 0xff, 0xd9];
    let request = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        let mut request_line = String::new();
        BufReader::new(&stream)
            .read_line(&mut request_line)
            .unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
            jpeg.len()
        )
        .unwrap();
        stream.write_all(&jpeg).unwrap();
        request_line
    });
    cli()
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", dir.path())
        .env("BOXLITE_API_URL", api)
        .env("BOXLITE_API_KEY", "test-key")
        .args([
            "app", "--app", "shop", "preview", "--env", "staging", "-o", "-",
        ])
        .assert()
        .success()
        .stdout(jpeg.to_vec())
        .stderr("");
    assert_eq!(
        request.join().unwrap(),
        "GET /api/v1/org/apps/shop/preview?env=staging HTTP/1.1\r\n"
    );
}

#[test]
fn cloud_app_check_preserves_json_stderr_and_exit_code() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("boxlite.toml"), "[unexpected]\nkey = 2\n").unwrap();
    let result = cli()
        .current_dir(dir.path())
        .args(["app", "--json", "check"])
        .assert()
        .code(7)
        .stdout("");
    let err: Value = serde_json::from_slice(&result.get_output().stderr).unwrap();
    assert_eq!(err["error"]["code"], "invalid_manifest");
    assert!(
        err["error"]["next"]
            .as_str()
            .unwrap()
            .contains("boxlite app check")
    );
}
