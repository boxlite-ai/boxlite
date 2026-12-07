use super::*;

#[tokio::test]
async fn recovered_shims_publish_exit_codes_with_and_without_a_box_handle() {
    let (first, home) = create_test_runtime();
    let start_shim = || {
        let config = test_box_config_in_layout(true, &first);
        let layout = first.layout.box_layout(config.id.as_str(), false).unwrap();
        let shim = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = shim.id().unwrap();
        write_pid_file_with_fingerprint(&layout.pid_file_path(), pid);
        let exit_file = layout.container_exit_file(config.container.id.as_str());
        first
            .box_manager
            .add_box(&config, &running_state(pid))
            .unwrap();
        (config.id, exit_file, shim)
    };
    let (unopened_id, unopened_exit, unopened_shim) = start_shim();
    let (opened_id, opened_exit, opened_shim) = start_shim();
    drop(first);

    let options = BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    };
    let runtime = std::thread::spawn(move || crate::BoxliteRuntime::new_for_test(options))
        .join()
        .unwrap()
        .unwrap();
    let running = runtime.list_info().await.unwrap();
    assert_eq!(running.len(), 2);
    assert!(running.iter().all(|b| b.status == BoxStatus::Running));
    let _handle = runtime.get(opened_id.as_str()).await.unwrap().unwrap();

    for (path, shim, exit_code) in [
        (unopened_exit, unopened_shim, 9),
        (opened_exit, opened_shim, 17),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        boxlite_shared::layout::ExitRecord { exit_code }
            .write(&path)
            .unwrap();
        // Closing the pipe lets this stand-in exit naturally on EOF.
        drop(shim);
    }

    let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let boxes = runtime.list_info().await.unwrap();
            if boxes.len() == 2 && boxes.iter().all(|b| b.status == BoxStatus::Stopped) {
                break boxes;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both recovered shims must report Stopped, including the box nobody opened");
    for (id, code) in [(unopened_id, 9), (opened_id, 17)] {
        assert_eq!(
            stopped.iter().find(|b| b.id == id).unwrap().exit_code,
            Some(code)
        );
    }
}
