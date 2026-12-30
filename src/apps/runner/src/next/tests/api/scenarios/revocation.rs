use super::*;
use crate::next::tests::recovery::prewrite;

async fn boot(dir: &TempDir, peer: &Arc<Peer>, granted: bool) -> Host {
    let mut settings = cfg(dir);
    if granted {
        settings
            .registration
            .capabilities
            .push("nested-virtualization".into());
    }
    let local = LocalRuntime::open_for_runner(
        &settings,
        dir.path().join("runtime"),
        std::env::var_os("RUNNER_CGROUP_PARENT").unwrap().into(),
        std::env::var_os("VMM_KERNEL").unwrap().into(),
    );
    let host = Host::register_with(settings, peer, async {
        Ok(Arc::new(local.await?) as Arc<dyn InstanceRuntime>)
    })
    .await;
    host.runner.recover().await.unwrap();
    host
}

pub(in super::super) async fn revocation() {
    use futures::FutureExt;
    let dir = TempDir::new().unwrap();
    let peer = Arc::new(Peer::default());
    let host = boot(&dir, &peer, true).await;
    // Leave one Create between persistence and first launch, and one VM running.
    let (op, mut options) = lifecycle_create("pending", Probe::Nested);
    let pending = prewrite(&host.runner, op).await;
    options.detach = true;
    options.auto_delete = Some(0);
    options.auto_stop = Some(0);
    options.auto_resume = Some(false);
    let (bx, created) = host
        .runner
        .0
        .runtime
        .create(pending.id.clone(), "pending".into(), options)
        .await
        .unwrap();
    assert!(created && matches!(bx.launch_info(1).await, Ok(Launch::Unattempted)));
    drop(bx);
    let (op, _) = lifecycle_create("live", Probe::Nested);
    let all = op.reserved.unwrap();
    let api = host.connect();
    let (live, _) = api.submit_and_wait(&op, 2).await;
    assert_eq!(live.outcome(), ExecutionOutcome::Succeeded, "{live:?}");
    api.confirm_result(&live).await;
    drop(api);
    host.shutdown().await;

    let host = boot(&dir, &peer, false).await;
    let api = host.connect();
    let check = std::panic::AssertUnwindSafe(async {
        let interrupted = api.finished(&pending.item).await;
        api.confirm_result(&interrupted).await;
        let instance = |kind, box_op_seq, epoch| {
            let mut op = target("live", kind, box_op_seq, epoch);
            op.payload = Some(Payload::Target(InstanceTarget {
                instance_id: live.instance_id.clone(),
                run_epoch: epoch,
            }));
            op
        };
        assert!(inventory(&host.runner).await.iter().any(|row| {
            row.instance_id == live.instance_id && row.state() == InstanceState::Started
        }));
        let seq = host.runner.progress().event_seq + 1;
        let (stop, _) = api.submit_and_wait(&instance(Kind::Stop, 2, 1), seq).await;
        assert_eq!(interrupted.error_code, "START_FAILED");
        assert_eq!(
            (interrupted.released, stop.outcome()),
            (Some(all), ExecutionOutcome::Succeeded),
            "pending Create={interrupted:?}, Stop={stop:?}"
        );
        assert!(interrupted.residual.is_none());
        let boxes = dir.path().join("runtime/boxes");
        assert!(!boxes.join(&pending.id).try_exists().unwrap());
        let layout = boxlite::runtime::layout::BoxFilesystemLayout::new(
            boxes.join(&live.instance_id),
            Default::default(),
            false,
        );
        assert!(layout.disk_path().is_file());
        let compute = Resources {
            disk_bytes: 0,
            ..all
        };
        let disk = Resources {
            disk_bytes: all.disk_bytes,
            ..Default::default()
        };
        assert_eq!(stop.released, Some(compute));
        api.confirm_result(&stop).await;
        api.check_inventory(&stop, Some(InstanceState::Stopped), disk)
            .await;
        let (start, _) = api
            .submit_and_wait(&instance(Kind::Start, 3, 1), seq + 1)
            .await;
        assert_eq!(start.error_code, "START_FAILED");
        assert_eq!(start.released, Some(compute));
        assert!(layout.disk_path().is_file());
        let bx = host
            .runner
            .0
            .runtime
            .get(live.instance_id.clone(), false)
            .await
            .unwrap();
        assert!(matches!(bx.launch_info(2).await, Ok(Launch::Unattempted)));
        drop(bx);
        println!("Revoked: pending Create released, running Box stopped, restart rejected");
        api.confirm_result(&start).await;
        api.check_inventory(&start, Some(InstanceState::Stopped), disk)
            .await;
        let (destroy, _) = api
            .submit_and_wait(&instance(Kind::Destroy, 4, 2), seq + 3)
            .await;
        assert_eq!(destroy.outcome(), ExecutionOutcome::Succeeded);
        assert_eq!(destroy.released, Some(disk));
        assert!(!boxes.join(&live.instance_id).try_exists().unwrap());
        assert_eq!(host.runner.progress().allocated, Resources::default());
        balanced(&host.runner);
    })
    .catch_unwind()
    .await;
    if check.is_err() {
        let _ = host.runner.0.runtime.remove(live.instance_id).await;
    }
    host.shutdown().await;
    if let Err(cause) = check {
        std::panic::resume_unwind(cause);
    }
}
