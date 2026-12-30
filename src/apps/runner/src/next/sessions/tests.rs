use super::*;
use futures::stream;
use tokio::time::advance;

#[derive(Default)]
struct Signals {
    sent: Mutex<Vec<i32>>,
    opened: AtomicBool,
}

impl RunControl for Signals {
    fn open_output(&self) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        Box::pin(async {
            assert!(!self.opened.swap(true, Ordering::SeqCst));
            Ok(())
        })
    }
    fn signal(&self, sig: i32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(sig);
            Ok(())
        })
    }

    fn resize(&self, _: u32, _: u32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
        unreachable!()
    }
}

fn command(budget: &Budget, signals: Arc<Signals>) -> Arc<Process> {
    Arc::new(Process::new(
        "id".into(),
        false,
        false,
        signals,
        mpsc::channel(4).0,
        budget.reserve().unwrap(),
    ))
}

#[tokio::test(start_paused = true)]
async fn cancelled_delete_releases_the_reader_and_success_evicts_the_handle() {
    struct SlowKill;
    impl RunControl for SlowKill {
        fn open_output(&self) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
            unreachable!()
        }
        fn signal(&self, sig: i32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
            assert_eq!(sig, 9);
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(())
            })
        }
        fn resize(&self, _: u32, _: u32) -> BoxFuture<'_, boxlite::BoxliteResult<()>> {
            unreachable!()
        }
    }
    let process = Arc::new(Process::new(
        "id".into(),
        false,
        false,
        Arc::new(SlowKill),
        mpsc::channel(4).0,
        Budget::new().reserve().unwrap(),
    ));
    let mut kill = Box::pin(process.control(SessionAction::Kill(())));
    assert!(futures::poll!(&mut kill).is_pending());
    assert!(matches!(process.claim(), Err("invalid_state")));
    assert_eq!(
        process.control(SessionAction::Kill(())).await,
        Err("invalid_state")
    );
    drop(kill);
    let reader = process.claim().unwrap();
    process.control(SessionAction::Kill(())).await.unwrap();
    assert_eq!(
        process.control(SessionAction::Status(())).await,
        Err("not_found")
    );
    assert!(
        process
            .drain(stream::iter([Ok(RunEvent::Exit(-9))]).boxed())
            .await
    );
    assert_eq!(reader.process.history.lock().unwrap().exit, Some(-9));
    drop(reader);
    assert!(matches!(process.claim(), Err("not_found")));
}

#[tokio::test(start_paused = true)]
async fn retained_exit_expires_after_five_minutes_even_if_read_again() {
    let registry = Registry::default();
    let process = command(&Budget::new(), Arc::default());
    registry
        .entries
        .lock()
        .unwrap()
        .insert(process.id.clone(), process.clone());
    assert!(
        process
            .drain(stream::iter([Ok(RunEvent::Exit(17))]).boxed())
            .await
    );
    let mut retention = Box::pin(registry.retain_exit(&process));
    assert!(futures::poll!(&mut retention).is_pending());
    advance(Duration::from_secs(299)).await;
    assert!(futures::poll!(&mut retention).is_pending());
    let found = registry.find("id").unwrap();
    assert_eq!(found.control(SessionAction::Status(())).await, Ok(Some(17)));
    drop(found.claim().unwrap());
    advance(Duration::from_secs(1)).await;
    assert!(futures::poll!(&mut retention).is_ready());
    assert!(registry.find("id").is_none());
}

#[tokio::test]
async fn slow_reader_can_reconnect_to_bounded_binary_output_and_exit() {
    let budget = Budget::new();
    let initial = budget.0.available_permits();
    let process = command(&budget, Arc::default());
    let stalled = process.claim().unwrap();
    assert!(matches!(process.claim(), Err("invalid_state")));
    let frames = vec![
        RunEvent::Stdout(vec![0; TAIL - 1]),
        RunEvent::Stdout(vec![0xff, 0x00, 0x41]),
        RunEvent::Stderr(vec![9; TAIL + 37]),
        RunEvent::Exit(42),
    ];
    assert!(
        process
            .drain(stream::iter(frames.into_iter().map(Ok)).boxed())
            .await
    );
    let history = process.history.lock().unwrap();
    let [out, err] = &history.streams;
    assert_eq!(out.read(&mut 0, 1).unwrap_err(), "slow reader");
    assert_eq!(out.bytes.len(), TAIL);
    assert_eq!(err.bytes.len(), TAIL);
    drop(history);
    drop(stalled);
    let mut reader = process.claim().unwrap();
    assert_eq!(reader.cursors, [2, 37]);
    let history = process.history.lock().unwrap();
    for (channel, cursor) in reader.cursors.iter_mut().enumerate() {
        let mut bytes = Vec::new();
        while let Some(frame) = history.streams[channel]
            .read(cursor, channel as u8 + 1)
            .unwrap()
        {
            assert_eq!(frame[0], channel as u8 + 1);
            bytes.extend_from_slice(&frame[1..]);
        }
        assert_eq!(bytes.len(), TAIL);
        if channel == 0 {
            assert!(bytes.ends_with(&[0xff, 0, 0x41]));
        } else {
            assert!(bytes.iter().all(|&byte| byte == 9));
        }
    }
    assert_eq!(history.exit, Some(42));
    drop(history);
    drop(reader);
    drop(process);
    assert_eq!(budget.0.available_permits(), initial);
}

#[tokio::test]
async fn recovered_controls_consume_no_output_budget_until_first_attach() {
    let budget = Budget(Arc::new(Semaphore::new(RESERVATION)));
    let signals = Arc::new(Signals::default());
    let process = Arc::new(Process::new(
        "recovered".into(),
        false,
        false,
        signals.clone(),
        mpsc::channel(4).0,
        budget.acquire(ENTRY).unwrap(),
    ));
    assert_eq!(process.control(SessionAction::Status(())).await, Ok(None));
    process.control(SessionAction::Signal(15)).await.unwrap();
    assert_eq!(budget.0.available_permits(), 2 * TAIL);
    let busy = budget.acquire(ENTRY).unwrap();
    let reader = process.claim().unwrap();
    assert_eq!(
        process.open_output(&budget).await,
        Err("resource_exhausted")
    );
    assert!(!signals.opened.load(Ordering::SeqCst));
    drop(reader);
    drop(busy);
    for _ in 0..2 {
        let _reader = process.claim().unwrap();
        process.open_output(&budget).await.unwrap();
        assert!(signals.opened.load(Ordering::SeqCst));
        assert_eq!(budget.0.available_permits(), 0);
    }
    assert!(
        process
            .drain(stream::iter([Ok(RunEvent::Exit(-15))]).boxed())
            .await
    );
    assert_eq!(budget.0.available_permits(), 2 * TAIL);
    assert_eq!(
        process.control(SessionAction::Status(())).await,
        Ok(Some(-15))
    );
}

#[tokio::test]
async fn short_exits_release_unused_tail_reservations() {
    let budget = Budget::new();
    let initial = budget.0.available_permits();
    let process = command(&budget, Arc::default());
    assert_eq!(budget.0.available_permits(), initial - RESERVATION);
    assert!(
        process
            .drain(stream::iter([Ok(RunEvent::Stdout(vec![5; 17])), Ok(RunEvent::Exit(0))]).boxed())
            .await
    );
    assert_eq!(budget.0.available_permits(), initial - ENTRY - 32);
    drop(process);
    assert_eq!(budget.0.available_permits(), initial);
}

#[tokio::test(start_paused = true)]
async fn orphan_escalation_resets_on_reconnect_and_excludes_readers_during_kill() {
    let signals = Arc::new(Signals::default());
    let process = command(&Budget::new(), signals.clone());
    let mut reap = Box::pin(process.reap());
    assert!(futures::poll!(&mut reap).is_pending());
    advance(GRACE).await;
    assert!(futures::poll!(&mut reap).is_pending());
    assert_eq!(*signals.sent.lock().unwrap(), [1]);
    let reader = process.claim().unwrap();
    advance(GRACE).await;
    assert!(futures::poll!(&mut reap).is_pending());
    assert_eq!(*signals.sent.lock().unwrap(), [1]);
    drop(reader);
    for seconds in [270, 30, 30, 30] {
        advance(Duration::from_secs(seconds)).await;
        assert!(futures::poll!(&mut reap).is_pending());
    }
    assert_eq!(*signals.sent.lock().unwrap(), [1, 1, 15, 9]);
    assert!(matches!(process.claim(), Err("invalid_state")));
}

#[tokio::test(start_paused = true)]
async fn attached_command_reaches_the_daily_limit() {
    let signals = Arc::new(Signals::default());
    let process = command(&Budget::new(), signals.clone());
    let _reader = process.claim().unwrap();
    let mut reap = Box::pin(process.reap());
    assert!(futures::poll!(&mut reap).is_pending());
    advance(Duration::from_secs(24 * 3600)).await;
    assert!(futures::poll!(&mut reap).is_pending());
    assert_eq!(*signals.sent.lock().unwrap(), [9]);
}
