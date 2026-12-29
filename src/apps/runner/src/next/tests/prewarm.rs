use super::*;

fn peer(images: &[&str]) -> Arc<Peer> {
    Arc::new(Peer {
        curated_image_refs: images.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    })
}

#[tokio::test]
async fn accepted_registration_prewarms_once_without_blocking_recovery() {
    let dir = TempDir::new().unwrap();
    let p = peer(&["blocked", "failed", "example.org/image:v1"]);
    p.stale_registration.store(true, Ordering::SeqCst);
    let api = serve_api(p.clone()).await;
    let client = cp_rpc::DispatchClient::new(api.addr(), Default::default()).unwrap();
    // The first registration hashes the debug test binary before it contacts the API.
    // Keep that disk read outside the assertion on prewarm and recovery.
    tokio::task::spawn_blocking(crate::registration::executable_digest)
        .await
        .unwrap()
        .unwrap();
    let runner = timeout(
        Duration::from_secs(5),
        Runner::register(
            cfg(&dir),
            async { Ok(Arc::new(Runtime(p.clone())) as Arc<dyn InstanceRuntime>) },
            Arc::new(client),
            p.clone(),
            p.clone(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(p.registrations.lock().unwrap().len(), 2);

    tokio::time::pause();
    timeout(Duration::from_secs(46), p.pull_started.notified())
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    tokio::time::resume();
    timeout(Duration::from_secs(3), runner.recover())
        .await
        .unwrap()
        .unwrap();
    assert!(runner.0.ready.load(Ordering::Acquire));
    assert_eq!(*p.pulls.lock().unwrap(), ["blocked"]);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(599) - started.elapsed()).await;
    tokio::task::yield_now().await;
    assert_eq!(*p.pulls.lock().unwrap(), ["blocked"]);
    timeout(Duration::from_secs(2), p.pull_started.notified())
        .await
        .unwrap();
    tokio::time::resume();
    assert!(runner.shutdown().await);
    assert_eq!(*p.pulls.lock().unwrap(), p.curated_image_refs);
    api.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_cancels_a_pending_pull_and_skips_remaining_images() {
    let dir = TempDir::new().unwrap();
    let p = peer(&["blocked", "later"]);
    let runner = open(cfg(&dir), &p).await;
    tokio::time::pause();
    timeout(Duration::from_secs(46), p.pull_started.notified())
        .await
        .unwrap();
    tokio::time::resume();
    assert!(
        timeout(Duration::from_secs(3), runner.shutdown())
            .await
            .unwrap()
    );
    assert_eq!(*p.pulls.lock().unwrap(), ["blocked"]);
}

#[tokio::test]
async fn no_list_and_cancelled_jitter_both_skip_pulls() {
    let dir = TempDir::new().unwrap();
    let p = peer(&[]);
    let runner = open(cfg(&dir), &p).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(46)).await;
    tokio::time::resume();
    let jitter = runner
        .0
        .prewarm(vec!["later".into()], Duration::from_secs(45));
    tokio::pin!(jitter);
    assert!(futures::poll!(&mut jitter).is_pending());
    assert!(runner.shutdown().await);
    timeout(Duration::from_secs(1), jitter).await.unwrap();
    assert!(p.pulls.lock().unwrap().is_empty());
}
