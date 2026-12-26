//! Keep the REST runtime and its dependencies out of the short-client benchmark.
#![cfg(feature = "rest")]

#[path = "common/telemetry.rs"]
mod support;

use boxlite::{BoxliteRestOptions, BoxliteRuntime};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{env, fs, os::unix::fs::PermissionsExt};
use support::{advance_deadline, child, isolated_client, only, receive_all, upload};

// Exercise the public API without contacting a live backend.
async fn list_server() -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = BufReader::new(&mut stream).lines();
            assert_eq!(
                request.next_line().await.unwrap().unwrap(),
                "GET /v1/boxes HTTP/1.1"
            );
            while request
                .next_line()
                .await
                .unwrap()
                .is_some_and(|line| !line.is_empty())
            {}
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{\"boxes\":[]}").await.unwrap();
        }
    });
    url
}

#[tokio::test]
async fn user_config_controls_existing_and_future_runtimes_and_uploads() {
    use boxlite::set_telemetry_enabled;
    const CHILD: &str = "BOXLITE_TEST_USER_SETTINGS";
    if env::var_os(CHILD).is_some() {
        let root = boxlite::telemetry::usage::directory().unwrap();
        let config = root.join("config.json");
        let original = fs::read(&config).unwrap();
        let url = list_server().await;
        let runtime = || BoxliteRuntime::rest(BoxliteRestOptions::new(&url)).unwrap();
        let existing = runtime();
        set_telemetry_enabled(false);
        let future = runtime();
        existing.list_info().await.unwrap();
        future.list_info().await.unwrap();
        set_telemetry_enabled(true);
        existing.list_info().await.unwrap();
        future.list_info().await.unwrap();
        drop((existing, future));
        // Closing the last runtime flushed, or discarded, the two enabled calls.
        assert_eq!(fs::read(&config).unwrap(), original);
        if env::var_os("EXPECT_PAUSE").is_some() {
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        }
        return;
    }

    let (_tmp, root, listener, state) = isolated_client();
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let config = state.join("config.json");
    let url = format!("http://{}/v1/sdk-usage", listener.local_addr().unwrap());
    let saved = serde_json::json!({"endpoint":url,"interval":"3h"}).to_string();
    let launch = || {
        let mut cmd = child(
            &root,
            &listener,
            "user_config_controls_existing_and_future_runtimes_and_uploads",
        );
        cmd.env_remove("BOXLITE_TELEMETRY_URL")
            .env_remove("BOXLITE_TELEMETRY_INTERVAL")
            .env("BOXLITE_HOME", "relative")
            .env(CHILD, "1");
        cmd
    };
    let paused = || {
        let status = launch().env("EXPECT_PAUSE", "1").status().unwrap();
        assert!(status.success());
        assert!(listener.accept().is_err());
    };
    for raw in ["{", r#"{"enabled":false}"#] {
        fs::write(&config, raw).unwrap();
        paused();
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
    let first = upload(launch(), &listener, 2, "204 No Content");
    assert_eq!(only(&first, "active_today")["backend"], "self_hosted");
    assert_eq!(only(&first, "usage_counts")[0]["counts"]["box.list"], 2);

    // The saved interval sets the mark.
    let marks: Value =
        serde_json::from_slice(&fs::read(state.join("upload.json")).unwrap()).unwrap();
    let mark = marks.as_object().unwrap().values().next().unwrap();
    let next: DateTime<Utc> = serde_json::from_value(mark["next"].clone()).unwrap();
    let ahead = next - Utc::now();
    assert!(ahead > chrono::Duration::minutes(179) && ahead <= chrono::Duration::hours(3));

    // An opt-out holds even when an upload is due.
    advance_deadline(&state);
    fs::write(&config, r#"{"enabled":false}"#).unwrap();
    assert!(launch().status().unwrap().success());
    assert!(listener.accept().is_err());
    fs::write(&config, saved).unwrap();
    let later = upload(launch(), &listener, 1, "204 No Content");
    assert_eq!(later[0]["installation_id"], first[0]["installation_id"]);
    assert_eq!(only(&later, "usage_counts")[0]["counts"]["box.list"], 2);
    assert!(!later[0].to_string().contains(root.to_str().unwrap()));
}

#[tokio::test]
async fn many_runtimes_share_one_daily_marker_and_one_upload() {
    const NAME: &str = "many_runtimes_share_one_daily_marker_and_one_upload";
    if env::var_os("BOXLITE_MANY_RUNTIMES").is_some() {
        let url = list_server().await;
        let mut runtimes = Vec::new();
        for _ in 0..32 {
            let runtime = BoxliteRuntime::rest(BoxliteRestOptions::new(&url)).unwrap();
            runtime.list_info().await.unwrap();
            runtimes.push(runtime);
        }
        drop(runtimes);
        return;
    }
    let (_tmp, root, listener, _state) = isolated_client();
    let mut proc = child(&root, &listener, NAME)
        .arg("--nocapture")
        .env("BOXLITE_MANY_RUNTIMES", "1")
        .spawn()
        .unwrap();
    let bodies = receive_all(&listener, 2, "204 No Content");
    assert!(proc.wait().unwrap().success());
    assert_eq!(only(&bodies, "active_today")["backend"], "self_hosted");
    assert_eq!(only(&bodies, "usage_counts")[0]["counts"]["box.list"], 32);
    assert!(listener.accept().is_err());
}

#[tokio::test]
async fn a_process_opt_out_discards_the_calls_made_before_it() {
    const NAME: &str = "a_process_opt_out_discards_the_calls_made_before_it";
    if env::var_os("BOXLITE_OPTOUT_CHILD").is_some() {
        let url = list_server().await;
        let rt = BoxliteRuntime::rest(BoxliteRestOptions::new(&url)).unwrap();
        rt.list_info().await.unwrap();
        std::thread::spawn(|| boxlite::set_telemetry_enabled(false))
            .join()
            .unwrap();
        rt.list_info().await.unwrap();
        boxlite::set_telemetry_enabled(true);
        rt.list_info().await.unwrap();
        return;
    }
    let (_tmp, root, listener, _state) = isolated_client();
    let mut proc = child(&root, &listener, NAME)
        .env("BOXLITE_OPTOUT_CHILD", "1")
        .spawn()
        .unwrap();
    let bodies = receive_all(&listener, 2, "204 No Content");
    assert!(proc.wait().unwrap().success());
    // Only the call made after reporting was enabled again is sent.
    assert_eq!(only(&bodies, "usage_counts")[0]["counts"]["box.list"], 1);
    assert!(listener.accept().is_err());
}
