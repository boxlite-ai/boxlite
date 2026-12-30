use super::*;

#[tokio::test]
async fn cancelled_refresh_releases_the_slot_for_one_waiter() {
    let slot = Slot::<u64, u64>::default();
    let cached = |value: &mut Option<u64>, _| Ok(*value);
    let mut first = Box::pin(slot.get_or_load(1, cached, async || std::future::pending().await));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(slot.0.try_lock().is_ok());
    let mut next = Box::pin(slot.get_or_load(1, cached, async || Ok(7)));
    let mut last = Box::pin(slot.get_or_load(1, cached, async || panic!("duplicate refresh")));
    assert!(futures::poll!(&mut next).is_pending());
    assert!(futures::poll!(&mut last).is_pending());
    drop(first);
    assert_eq!(next.await.unwrap(), 7);
    assert_eq!(last.await.unwrap(), 7);
    assert!(slot.0.try_lock().unwrap().loading.is_none());
}

#[tokio::test]
async fn matching_stale_reports_accept_a_shared_recheck_of_the_same_version() {
    let api = Commerce::new(
        "http://127.0.0.1/",
        "http://127.0.0.1/",
        Arc::new(|| panic!("unexpected HTTP request")),
        Default::default(),
    )
    .unwrap();
    let cell = api.local.organization("org").await.unwrap();
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(cell.get_or_load(
        GrantRead::Current {
            stale_version: Some(7),
        },
        |_, _| Ok(None),
        async || Ok(recv.await.unwrap()),
    ));
    let current = |version| api.current("org", PerBoxLimits::default(), Some(version));
    let mut same = Box::pin(current(7));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut same).is_pending());
    send.send(Entitlement {
        plan_id: "pro".into(),
        entitlements: Status::Active,
        org_limit: Some(3),
        per_box_limits: Default::default(),
        quota_version: 7,
        expires_at_ms: now() + TTL_MS,
    })
    .unwrap();
    let value = first.await.unwrap();
    assert_eq!(same.await.unwrap(), value);
    assert_eq!(current(6).await.unwrap(), value);
    // A later report must invalidate the matching entry again. This client
    // has no shared cache from which to obtain a fresh version.
    assert!(current(7).await.is_err());
}

#[tokio::test]
async fn failed_refresh_does_not_poison_another_version_or_a_later_request() {
    let slot = Slot::<u64, u64>::default();
    let miss = |_: &mut Option<u64>, _| Ok(None);
    let (send, recv) = tokio::sync::oneshot::channel();
    let mut first = Box::pin(slot.get_or_load(1, miss, async || {
        recv.await.unwrap();
        Err(stale())
    }));
    let mut same = Box::pin(slot.get_or_load(1, miss, async || panic!("unexpected retry")));
    let mut other = Box::pin(slot.get_or_load(2, miss, async || Ok(2)));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut same).is_pending());
    assert!(futures::poll!(&mut other).is_pending());
    send.send(()).unwrap();
    assert_eq!(first.await.unwrap_err().kind(), Kind::Rejected);
    assert_eq!(slot.get_or_load(1, miss, async || Ok(1)).await.unwrap(), 1);
    assert_eq!(same.await.unwrap_err().kind(), Kind::Rejected);
    assert_eq!(other.await.unwrap(), 2);
}

#[tokio::test]
async fn hot_hit_does_not_wait_for_another_version_or_prepare_a_load() {
    let slot = Slot::<u64, u64>::default();
    assert_eq!(
        slot.get_or_load(1, |_, _| Ok(None), async || Ok(1))
            .await
            .unwrap(),
        1
    );
    let mut refresh =
        Box::pin(slot.get_or_load(2, |_, _| Ok(None), async || std::future::pending().await));
    assert!(futures::poll!(&mut refresh).is_pending());
    assert!(slot.0.try_lock().is_ok());
    let mut hit = Box::pin(slot.get_or_load(
        1,
        |value, _| Ok(*value),
        async || panic!("hot hit prepared a request"),
    ));
    assert!(matches!(
        futures::poll!(&mut hit),
        std::task::Poll::Ready(Ok(1))
    ));
}
