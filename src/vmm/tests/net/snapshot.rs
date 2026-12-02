// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Device snapshots: prefetched RX chains saved as never taken, the restored
//! reconnect and re-prefetch, and the refusals around them.

use super::*;

fn restore_context(h: &Harness, registrar: Arc<Registrar>) -> RestoreContext {
    RestoreContext {
        memory: h.memory.clone().into(),
        interrupt: h.interrupt.clone(),
        events: registrar,
        waker: Arc::new(|| {}),
        sender: h._event_loop.sender(),
        event_idx: false,
        indirect: false,
    }
}

/// Restores `saved` into a fresh device on the harness path and returns the
/// gvproxy peer that accepted its connection.
fn restore_peer(
    h: &Harness,
    saved: DeviceSnapshot,
    mac: [u8; 6],
    registrar: Arc<Registrar>,
) -> (Net, UnixStream) {
    // The source's listener dropped without unlinking its path.
    let _ = fs::remove_file(&h.path.0);
    let listener = UnixListener::bind(&h.path.0).unwrap();
    let mut device = Net::new(h.path.0.clone(), mac);
    device.set_features(FEATURES).unwrap();
    device
        .restore_state(saved, restore_context(h, registrar))
        .unwrap();
    let peer = listener.accept().unwrap().0;
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    (device, peer)
}

/// Four posted RX buffers are prefetched and one frame is delivered. The
/// snapshot records the other three chains as never taken; the source keeps
/// them and its cursor, and a fresh device reconnects, re-prefetches the same
/// heads and carries traffic in both directions.
#[test]
fn snapshot_saves_prefetched_rx_as_never_taken_and_the_restored_device_reconnects() {
    let (mut h, mut peer) = Harness::connected();
    let frame: Vec<u8> = (0..60).collect();
    for head in 0..4 {
        h.rx(head, HEADER_LEN + 1500);
    }
    h.event(DeviceEvent::QueueKick(0));
    peer.write_all(&wire(&frame)).unwrap();
    h.backend();
    assert_eq!(h.used(RX), 1);
    let active = h.net.active.as_ref().unwrap();
    assert_eq!(active.pending[RX].len(), 3);
    assert_eq!(active.ctx.queues.state(0).unwrap().next_avail, 4);

    h.net.quiesce().unwrap();
    let saved = h.net.save_state().unwrap();
    assert_eq!(saved.format, u32::from_le_bytes(*b"VNET"));
    assert_eq!(saved.version, 1);
    let (snap, _) = postcard::take_from_bytes::<NetSnapshot>(&saved.payload).unwrap();
    assert_eq!(snap.mac, MACS[0]);
    assert_eq!(
        (snap.queues[0].next_avail, snap.queues[0].next_used),
        (1, 1)
    );
    // The live queue is untouched.
    let active = h.net.active.as_ref().unwrap();
    assert_eq!(active.pending[RX].len(), 3);
    assert_eq!(active.ctx.queues.state(0).unwrap().next_avail, 4);

    let registrar = Arc::new(Registrar::new());
    let (mut restored, mut peer) = restore_peer(&h, saved, MACS[0], registrar.clone());
    let active = restored.active.as_ref().unwrap();
    assert!(!active.connecting);
    let heads: Vec<u16> = active.pending[RX].iter().map(|chain| chain.head).collect();
    assert_eq!(heads, [1, 2, 3]);
    assert_eq!(active.ctx.queues.state(0).unwrap().next_avail, 4);
    let source = active.source_id;

    // The next frame lands in the first re-prefetched chain, and TX flows.
    peer.write_all(&wire(&frame)).unwrap();
    restored
        .on_event(DeviceEvent::BackendReady(source))
        .unwrap();
    assert_eq!(h.used(RX), 2);
    assert_eq!(h.completion(RX, 1), (1, (HEADER_LEN + frame.len()) as u32));
    assert_eq!(
        h.bytes(DATA + STRIDE + HEADER_LEN as u64, frame.len()),
        frame
    );
    h.tx(0, &packet(&frame));
    restored.on_event(DeviceEvent::QueueKick(1)).unwrap();
    assert_eq!(read_wire(&mut peer), frame);
    assert_eq!(h.used(TX), 1);

    restored.reset().unwrap();
    assert!(registrar.state.lock().unwrap().sources.is_empty());
}

/// Peer backpressure leaves a frame in flight; quiesce pushes what it can and
/// the save refuses the rest until the peer drains.
#[test]
fn save_refuses_a_tx_frame_in_flight_until_the_peer_drains() {
    let mut h = Harness::new(MACS[0]);
    let mut peer = h.activate(256);
    for head in 0..256u16 {
        let mut frame = vec![head as u8; MAX_FRAME_LEN];
        frame[..2].copy_from_slice(&head.to_be_bytes());
        h.tx(head, &packet(&frame));
    }
    h.event(DeviceEvent::QueueKick(1));
    assert!(
        h.net.active.as_ref().unwrap().tx.is_some(),
        "the peer must exert backpressure"
    );
    h.net.quiesce().unwrap();
    assert_eq!(
        h.net.save_state(),
        Err(SnapshotError::InvalidState("net TX frame is in flight"))
    );
    assert!(h.net.active.is_some());

    peer.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.used(TX) != 256 {
        assert!(Instant::now() < deadline, "backpressure never drained");
        let mut buffer = [0; 8192];
        loop {
            match peer.read(&mut buffer) {
                Ok(0) => panic!("unexpected EOF"),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        for event in h.registrar.ready(Duration::from_millis(10)) {
            h.event(event);
        }
        h.pump();
    }
    h.net.quiesce().unwrap();
    let saved = h.net.save_state().unwrap();
    let (snap, _) = postcard::take_from_bytes::<NetSnapshot>(&saved.payload).unwrap();
    assert_eq!(snap.queues[1].next_avail, 256);
}

/// An inactive device refuses to save; every envelope, MAC, queue and endpoint
/// fault refuses a restore before the device connects anything.
#[test]
fn inactive_saves_and_bad_restores_are_refused_without_side_effects() {
    let (mut h, _peer) = Harness::connected();
    assert_eq!(
        Net::new(h.path.0.clone(), MACS[0]).save_state(),
        Err(SnapshotError::InvalidState("net device is not active"))
    );
    let valid = h.net.save_state().unwrap();
    let (snap, _) = postcard::take_from_bytes::<NetSnapshot>(&valid.payload).unwrap();
    let with = |snap: &NetSnapshot| DeviceSnapshot {
        payload: postcard::to_allocvec(snap).unwrap(),
        ..valid.clone()
    };
    let mut unready = snap.clone();
    unready.queues[1].ready = false;
    unready.queues[1].next_avail = 0;
    unready.queues[1].next_used = 0;
    let mut no_avail_ring = snap.clone();
    no_avail_ring.queues[0].avail_ring = 0;
    let cases: Vec<(DeviceSnapshot, &str)> = vec![
        (
            DeviceSnapshot {
                format: u32::from_le_bytes(*b"BAD!"),
                ..valid.clone()
            },
            "invalid net snapshot format",
        ),
        (
            DeviceSnapshot {
                version: valid.version + 1,
                ..valid.clone()
            },
            "unsupported net snapshot version",
        ),
        (
            DeviceSnapshot {
                payload: vec![0; MAX_SNAPSHOT_PAYLOAD_LEN + 1],
                ..valid.clone()
            },
            "oversized net snapshot payload",
        ),
        (
            DeviceSnapshot {
                payload: [valid.payload.clone(), vec![0x99]].concat(),
                ..valid.clone()
            },
            "trailing bytes in net snapshot",
        ),
        (with(&unready), "net snapshot RX/TX queue is not ready"),
        (with(&no_avail_ring), "virtio queue avail_ring is zero"),
    ];
    let _ = fs::remove_file(&h.path.0);
    let listener = UnixListener::bind(&h.path.0).unwrap();
    listener.set_nonblocking(true).unwrap();
    for (bad, expected_reason) in cases {
        let registrar = Arc::new(Registrar::new());
        let mut target = Net::new(h.path.0.clone(), MACS[0]);
        target.set_features(FEATURES).unwrap();
        assert_eq!(
            target.restore_state(bad, restore_context(&h, registrar.clone())),
            Err(DeviceError::NeedsReset(expected_reason))
        );
        assert!(target.active.is_none());
        assert!(
            target.failed,
            "a refused restore leaves the device unusable until reset"
        );
        assert!(registrar.state.lock().unwrap().sources.is_empty());
    }
    // A different MAC never connects to the configured gvproxy.
    let registrar = Arc::new(Registrar::new());
    let mut target = Net::new(h.path.0.clone(), MACS[1]);
    target.set_features(FEATURES).unwrap();
    assert_eq!(
        target.restore_state(valid.clone(), restore_context(&h, registrar.clone())),
        Err(DeviceError::NeedsReset("net snapshot MAC mismatch"))
    );
    assert!(
        listener.accept().is_err(),
        "no connection without a matching MAC"
    );
    // A path without a listener fails the connect and registers nothing.
    let missing = SocketPath::new();
    let mut target = Net::new(missing.0.clone(), MACS[0]);
    target.set_features(FEATURES).unwrap();
    assert_eq!(
        target.restore_state(valid.clone(), restore_context(&h, registrar.clone())),
        Err(DeviceError::NeedsReset("connect gvproxy"))
    );
    assert!(target.active.is_none());
    assert!(registrar.state.lock().unwrap().sources.is_empty());
    // An active device refuses a restore and keeps its own stream.
    assert_eq!(
        h.net
            .restore_state(valid, restore_context(&h, h.registrar.clone())),
        Err(DeviceError::NeedsReset("net device is already active"))
    );
    assert!(h.net.active.is_some());
}
