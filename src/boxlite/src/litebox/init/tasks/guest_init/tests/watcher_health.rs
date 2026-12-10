use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_health_probe_outlives_boot_caller() {
    use crate::litebox::{BoxStatus, HealthState, box_impl::BoxImpl, watcher::HealthProbe};
    use crate::runtime::rt_impl::RuntimeImpl;
    use crate::{BoxOptions, BoxliteOptions, HealthCheckOptions};
    use std::time::Duration;

    let guest_service = guest_that("1.0.0", true);
    let pings = guest_service.ping_calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming =
        tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(boxlite_shared::GuestServer::new(guest_service))
            .serve_with_incoming(incoming)
            .await
            .unwrap()
    });
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let runtime = RuntimeImpl::new_for_test(BoxliteOptions {
        home_dir: home.path().to_owned(),
        ..Default::default()
    })
    .unwrap();
    let handle = runtime
        .create(
            BoxOptions {
                detach: true,
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let bx = handle
        .box_backend
        .clone()
        .as_any_arc()
        .downcast::<BoxImpl>()
        .ok()
        .unwrap();
    {
        let mut state = bx.state.write();
        state.status = BoxStatus::Running;
        state.pid = Some(std::process::id());
        state.mark_started();
        state.init_health_status();
        runtime.box_manager.save_box(bx.id(), &state).unwrap();
    }
    let owner = bx.clone();
    tokio::task::spawn_blocking(move || {
        let caller = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        caller.block_on(async {
            let session = crate::portal::GuestSession::new(boxlite_shared::BoxTransport::tcp(port));
            let mut guest = session.guest().await.unwrap();
            guest.ping().await.unwrap();
            let probe = HealthProbe::new(
                boxlite_shared::BoxTransport::tcp(port),
                HealthCheckOptions {
                    interval: Duration::from_millis(40),
                    timeout: Duration::from_secs(1),
                    retries: 2,
                    start_period: Duration::from_millis(100),
                },
            );
            owner
                .runtime
                .watchers
                .arm(&owner, &owner.state.read(), Some(probe), None)
                .unwrap();
        });
        drop(caller);
    })
    .await
    .unwrap();
    let at_shutdown = pings.load(std::sync::atomic::Ordering::SeqCst);
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = runtime
                .box_manager
                .update_box(bx.id())
                .unwrap()
                .health_status;
            if status.state == HealthState::Unhealthy
                || (status.state == HealthState::Healthy
                    && pings.load(std::sync::atomic::Ordering::SeqCst) > at_shutdown)
            {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let mut check = crate::portal::GuestSession::new(boxlite_shared::BoxTransport::tcp(port))
        .guest()
        .await
        .unwrap();
    check
        .ping()
        .await
        .expect("guest must still answer a fresh connection");
    server.abort();
    assert_eq!(
        status.state,
        HealthState::Healthy,
        "reachable guest, saved health: {status:?}"
    );
}
