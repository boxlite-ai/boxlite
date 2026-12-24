// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::net::Shutdown;
use std::sync::mpsc::{Receiver, TryRecvError};

use super::*;

fn queue(sender: &MemorySender) -> io::Result<Receiver<io::Result<()>>> {
    let (reply, done) = mpsc::sync_channel(1);
    sender.submit(MemoryRequest::SetTarget {
        added_mib: 128,
        reply,
    })?;
    Ok(done)
}

#[test]
fn stop_discards_unclaimed_commands_and_prevents_late_activation() {
    let (sender, device) = channel();
    let mut old = device.prepare().unwrap();
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    old.worker_started();

    let claimed = queue(&sender).unwrap();
    let pending = queue(&sender).unwrap();
    assert_eq!(device.batch_len().unwrap(), 2);
    let Some(MemoryRequest::SetTarget { reply, .. }) = device.claim() else {
        panic!("expected the admitted command");
    };
    old.worker_stopped();
    old.worker_started();
    assert_eq!(pending.try_recv().unwrap_err(), TryRecvError::Disconnected);
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(device.claim().is_none());
    reply.send(Ok(())).unwrap();
    claimed.try_recv().unwrap().unwrap();

    let mut current = device.prepare().unwrap();
    current.worker_started();
    drop(old);
    assert_eq!(device.batch_len().unwrap(), 0);
    let new_command = queue(&sender).unwrap();
    drop(device);
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        new_command.try_recv().unwrap_err(),
        TryRecvError::Disconnected
    );
}

#[test]
fn admission_is_bounded_and_post_snapshot_work_rings_again() {
    let (sender, device) = channel();
    let mut source = device.prepare().unwrap();
    let mut poll = mio::Poll::new().unwrap();
    let mut events = mio::Events::with_capacity(4);
    poll.registry()
        .register(source.as_source(), mio::Token(0), mio::Interest::READABLE)
        .unwrap();
    source.worker_started();
    let replies: Vec<_> = (0..CAPACITY).map(|_| queue(&sender).unwrap()).collect();
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    poll.poll(&mut events, Some(Duration::from_secs(1)))
        .unwrap();
    assert!(!events.is_empty());
    let batch = device.batch_len().unwrap();
    assert_eq!(batch, CAPACITY);
    assert!(device.claim().is_some());
    let late = queue(&sender).unwrap();
    for _ in 1..batch {
        assert!(device.claim().is_some());
    }
    poll.poll(&mut events, Some(Duration::from_secs(1)))
        .unwrap();
    assert!(!events.is_empty());
    assert!(
        replies
            .iter()
            .all(|reply| matches!(reply.try_recv(), Err(TryRecvError::Disconnected)))
    );
    assert_eq!(device.batch_len().unwrap(), 1);
    assert!(matches!(late.try_recv(), Err(TryRecvError::Empty)));
    assert!(device.claim().is_some());
}

#[test]
fn hard_wake_errors_close_admission_and_drop_queued_replies() {
    for read_error in [false, true] {
        let (sender, device) = channel();
        let mut source = device.prepare().unwrap();
        source.worker_started();
        let pending = queue(&sender).unwrap();
        {
            let endpoint = lock(&device.0);
            let active = endpoint.activation.as_ref().unwrap();
            if read_error {
                active.read.shutdown(Shutdown::Read).unwrap();
            } else {
                active.write.shutdown(Shutdown::Write).unwrap();
            }
        }
        if read_error {
            assert_eq!(
                device.batch_len().unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        } else {
            assert_eq!(
                queue(&sender).unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
        assert_eq!(pending.try_recv().unwrap_err(), TryRecvError::Disconnected);
        assert!(device.claim().is_none());
        assert_eq!(
            queue(&sender).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn doorbell_drain_retries_interruptions_until_empty() {
    let mut reads = [
        Err(io::Error::from(io::ErrorKind::Interrupted)),
        Ok(1),
        Err(io::Error::from(io::ErrorKind::WouldBlock)),
    ]
    .into_iter();
    struct Scripted<'a>(&'a mut dyn Iterator<Item = io::Result<usize>>);
    impl Read for Scripted<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.next().unwrap()
        }
    }
    drain(Scripted(&mut reads)).unwrap();
    assert!(reads.next().is_none());
}

#[test]
fn pause_blocks_new_requests_and_resume_rewakes_pending() {
    let (sender, device) = channel();
    let mut source = device.prepare().unwrap();
    source.worker_started();
    let mut poll = mio::Poll::new().unwrap();
    poll.registry()
        .register(source.as_source(), mio::Token(1), mio::Interest::READABLE)
        .unwrap();
    let mut events = mio::Events::with_capacity(4);
    let pending = queue(&sender).unwrap();

    device.pause();
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        sender
            .request(Duration::ZERO, MemoryRequest::Status)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );

    // Drain the initial doorbell before resuming so resume() must re-ring the socket.
    assert_eq!(device.batch_len().unwrap(), 1);
    poll.poll(&mut events, Some(Duration::ZERO)).unwrap();
    assert!(events.is_empty());

    device.resume();
    poll.poll(&mut events, Some(Duration::from_millis(200)))
        .unwrap();
    assert!(!events.is_empty());
    assert_eq!(device.batch_len().unwrap(), 1);
    let claimed = device.claim();
    assert!(matches!(
        claimed,
        Some(MemoryRequest::SetTarget { added_mib: 128, .. })
    ));
    assert_eq!(pending.try_recv().unwrap_err(), TryRecvError::Empty);

    // Resuming with an empty pending queue does not ring the doorbell.
    device.pause();
    device.resume();
    poll.poll(&mut events, Some(Duration::ZERO)).unwrap();
    assert!(events.is_empty());

    // Resuming when the write end is broken clears activation cleanly.
    let broken_pending = queue(&sender).unwrap();
    device.pause();
    lock(&device.0)
        .activation
        .as_ref()
        .unwrap()
        .write
        .shutdown(Shutdown::Write)
        .unwrap();
    device.resume();
    assert_eq!(
        broken_pending.try_recv().unwrap_err(),
        TryRecvError::Disconnected
    );
    assert!(lock(&device.0).activation.is_none());

    // Closed takes precedence over paused.
    device.pause();
    sender.close();
    assert_eq!(
        queue(&sender).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn request_status_if_active_only_bypasses_inactive_empty_unpaused_endpoints() {
    let (sender, device) = channel();

    // 1. Inactive, empty, unpaused -> Ok(None); strict request() stays WouldBlock.
    assert_eq!(
        sender.request_status_if_active(Duration::ZERO).unwrap(),
        None
    );
    let strict = sender
        .request(Duration::ZERO, MemoryRequest::Status)
        .unwrap_err();
    assert_eq!(strict.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(strict.to_string(), "virtio-mem is inactive");

    // 2. Prepared but not yet started stays Ok(None) while empty.
    let mut source = device.prepare().unwrap();
    assert_eq!(
        sender.request_status_if_active(Duration::ZERO).unwrap(),
        None
    );

    // 3. Inactive with non-zero state -> WouldBlock("virtio-mem is inactive").
    device.set_inactive_empty(false);
    let non_empty = sender.request_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(non_empty.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(non_empty.to_string(), "virtio-mem is inactive");

    // 4. Paused takes precedence even when inactive and empty.
    device.set_inactive_empty(true);
    device.pause();
    let paused = sender.request_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(paused.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(paused.to_string(), "virtio-mem is paused");
    device.resume();

    // 5. Started & active replies with Ok(Some((status, retained))).
    let expected = MemoryStatus {
        capacity_mib: 256,
        requested_mib: 128,
        plugged_mib: 128,
        mapped_mib: 128,
    };
    source.worker_started();
    let sender_thread = sender.clone();
    let handle =
        std::thread::spawn(move || sender_thread.request_status_if_active(Duration::from_secs(1)));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let reply = loop {
        if let Some(MemoryRequest::Status(reply)) = device.claim() {
            break reply;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for Status request"
        );
        std::thread::yield_now();
    };
    reply.send(Ok((expected, 0))).unwrap();
    assert_eq!(handle.join().unwrap().unwrap(), Some((expected, 0)));

    // 6. Active & queue full -> WouldBlock("the memory control queue is full").
    let _replies: Vec<_> = (0..CAPACITY).map(|_| queue(&sender).unwrap()).collect();
    let full = sender.request_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(full.to_string(), "the memory control queue is full");

    // 7. Closed takes precedence over paused and empty.
    device.pause();
    sender.close();
    assert_eq!(
        sender
            .request_status_if_active(Duration::ZERO)
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[test]
fn claiming_set_target_clears_inactive_empty_across_worker_stop() {
    let (sender, device) = channel();
    let mut source = device.prepare().unwrap();
    source.worker_started();
    let _pending = queue(&sender).unwrap();
    assert!(matches!(
        device.claim(),
        Some(MemoryRequest::SetTarget { added_mib: 128, .. })
    ));

    // A concurrent stop before set_target() finishes and re-syncs must not report empty.
    source.worker_stopped();
    let err = sender.request_status_if_active(Duration::ZERO).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(err.to_string(), "virtio-mem is inactive");
}
