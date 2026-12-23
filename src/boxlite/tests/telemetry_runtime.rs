//! Keep the REST runtime and its dependencies out of the short-client benchmark.
#![cfg(feature = "rest")]

#[path = "common/telemetry.rs"]
mod support;

use serde_json::Value;
use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};
use support::{advance_deadline, child, package_client, receive};

#[test]
fn user_config_controls_existing_and_future_runtimes_and_detached_uploads() {
    use boxlite::{BoxliteRestOptions, BoxliteRuntime, set_telemetry_enabled};
    const CHILD: &str = "BOXLITE_TEST_USER_SETTINGS";
    if env::var_os(CHILD).is_some() {
        let root = boxlite::telemetry::usage::directory().unwrap();
        let config = root.join("config.json");
        let original = fs::read(&config).unwrap();
        let runtime =
            || BoxliteRuntime::rest(BoxliteRestOptions::new("https://api.boxlite.ai")).unwrap();
        let existing = runtime();
        set_telemetry_enabled(false);
        let future = runtime();
        existing.record_sdk_feature("sdk.codebox.run");
        future.record_sdk_feature("sdk.codebox.run");
        assert_eq!(fs::read(&config).unwrap(), original);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        set_telemetry_enabled(true);
        existing.record_sdk_feature("sdk.codebox.run");
        future.record_sdk_feature("sdk.codebox.run");
        assert_eq!(fs::read(&config).unwrap(), original);
        if env::var_os("EXPECT_PAUSE").is_some() {
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        }
        return;
    }

    let (_tmp, root, listener, state) = package_client();
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let config = state.join("config.json");
    let url = format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap());
    let saved = serde_json::json!({"endpoint":url,"interval":"3h"}).to_string();
    let launch = || {
        let mut cmd = child(
            &root,
            &listener,
            "user_config_controls_existing_and_future_runtimes_and_detached_uploads",
        );
        cmd.env_remove("BOXLITE_TELEMETRY_URL")
            .env_remove("BOXLITE_TELEMETRY_INTERVAL")
            .env("BOXLITE_HOME", "relative")
            .env(CHILD, "1");
        cmd
    };
    for raw in ["{", r#"{"enabled":false}"#] {
        fs::write(&config, raw).unwrap();
        assert!(
            launch()
                .env("EXPECT_PAUSE", "1")
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(&config, &saved).unwrap();
    assert!(
        launch()
            .env("DO_NOT_TRACK", "1")
            .env("EXPECT_PAUSE", "1")
            .status()
            .unwrap()
            .success()
    );
    assert!(launch().status().unwrap().success());
    let marker = receive(&listener, "204 No Content");
    assert_eq!(marker["active_today"]["backend"], "cloud");
    advance_deadline(&state);
    let schedule: Value =
        serde_json::from_slice(&fs::read(state.join("schedule.json")).unwrap()).unwrap();
    assert_eq!(
        schedule["periods"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()["interval"],
        3
    );

    let upload = || {
        Command::new(root.join("boxlite-telemetry-upload"))
            .env_clear()
            .env("HOME", &root)
            .env("XDG_STATE_HOME", &root)
            .spawn()
            .unwrap()
    };
    fs::write(&config, r#"{"enabled":false}"#).unwrap();
    assert!(upload().wait().unwrap().success());
    assert!(listener.accept().is_err());
    fs::write(&config, saved).unwrap();
    let mut sender = upload();
    let body = receive(&listener, "204 No Content");
    assert!(sender.wait().unwrap().success());
    assert_eq!(body["installation_id"], marker["installation_id"]);
    assert_eq!(body["pending_days"][0]["counts"]["sdk.codebox.run"], 2);
    assert!(!body.to_string().contains(root.to_str().unwrap()));
}

#[test]
fn many_runtimes_share_one_daily_marker() {
    const NAME: &str = "many_runtimes_share_one_daily_marker";
    if env::var_os("BOXLITE_MANY_RUNTIMES").is_some() {
        let runtimes: Vec<_> = (0..32)
            .map(|_| {
                let runtime = boxlite::BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
                    "https://api.boxlite.ai",
                ))
                .unwrap();
                runtime.record_sdk_feature("sdk.codebox.run");
                runtime
            })
            .collect();
        drop(runtimes);
        return;
    }
    let (_tmp, root, listener, _state) = package_client();
    let mut proc = child(&root, &listener, NAME)
        .arg("--nocapture")
        .env("BOXLITE_MANY_RUNTIMES", "1")
        .spawn()
        .unwrap();
    let marker = receive(&listener, "204 No Content");
    assert!(proc.wait().unwrap().success());
    assert_eq!(marker["active_today"]["backend"], "cloud");
    assert!(listener.accept().is_err());
}

#[test]
fn opt_in_invalidates_cached_deadline() {
    const NAME: &str = "opt_in_invalidates_cached_deadline";
    if let Some(path) = env::var_os("BOXLITE_OPTOUT_CHILD") {
        let root = std::path::Path::new(&path);
        let rt = boxlite::BoxliteRuntime::rest(boxlite::BoxliteRestOptions::new(
            "https://api.boxlite.ai",
        ))
        .unwrap();
        rt.record_sdk_feature("sdk.codebox.run");
        support::until(|| root.join("disable").exists().then_some(()));
        std::thread::spawn(|| boxlite::set_telemetry_enabled(false))
            .join()
            .unwrap();
        rt.record_sdk_feature("sdk.codebox.run");
        fs::write(root.join("disabled"), []).unwrap();
        support::until(|| root.join("resume").exists().then_some(()));
        boxlite::set_telemetry_enabled(true);
        rt.record_sdk_feature("sdk.codebox.run");
        return;
    }
    let (_tmp, root, listener, state) = package_client();
    let mut proc = child(&root, &listener, NAME)
        .env("BOXLITE_OPTOUT_CHILD", &root)
        .spawn()
        .unwrap();
    receive(&listener, "204 No Content");
    fs::write(root.join("disable"), []).unwrap();
    support::until(|| root.join("disabled").exists().then_some(()));
    advance_deadline(&state);
    fs::write(root.join("resume"), []).unwrap();
    assert!(proc.wait().unwrap().success());
    let counts = receive(&listener, "204 No Content");
    assert_eq!(counts["pending_days"][0]["counts"]["sdk.codebox.run"], 2);
}
