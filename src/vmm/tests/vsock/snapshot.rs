// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Device snapshots: prefetched RX chains saved as never taken, reset
//! identities, the restored backend's reset backlog, and the refusals around
//! them. Restores run over the source's rings, as a cold restore does over the
//! restored RAM image.

use super::*;

fn restore_queues(h: &Harness, snapshots: &[QueueSnapshot]) -> crate::virtio::queue::VirtQueues {
    let queues = snapshots
        .iter()
        .copied()
        .map(|snap| Queue::try_from(QueueState::from(snap)).unwrap())
        .collect();
    crate::virtio::queue::VirtQueues::prepare(
        queues,
        &[256, 256, 256],
        false,
        false,
        h.memory.clone().into(),
    )
    .unwrap()
}

fn restore_context(
    h: &Harness,
    registrar: Arc<Registrar>,
    queues: crate::virtio::queue::VirtQueues,
) -> RestoreContext {
    RestoreContext {
        memory: h.memory.clone().into(),
        queues,
        interrupt: h.interrupt.clone(),
        events: registrar,
        waker: Arc::new(|| {}),
        sender: EventLoop::new().unwrap().sender(),
    }
}

fn submit(h: &mut Harness, packet: &Packet) {
    let mut data = packet.header.encode().to_vec();
    data.extend(&packet.payload);
    h.tx.submit(&h.memory, &data, false, data.len());
}

fn restore(h: &mut Harness, state: VirtioDeviceSnapshot) {
    h.device.reset().unwrap();
    h.device.set_features(0).unwrap();
    let queues = restore_queues(h, &state.queues);
    let ctx = restore_context(h, h.registrar.clone(), queues);
    h.device.restore_state(state.device, ctx).unwrap();
}

fn snapshot(device: &Vsock) -> VsockSnapshot {
    postcard::from_bytes(&device.save_state().unwrap().device.payload).unwrap()
}

fn reset(guest: u32, host: u32, socket_type: u16) -> ResetKey {
    ResetKey {
        guest,
        host,
        socket_type,
    }
}

#[test]
fn snapshot_round_trips_prefetched_rx() {
    let mut h = Harness::new(vec![]);
    h.tick();
    let active = h.device.active.as_ref().unwrap();
    let cursor = active.ctx.queues.state(RX).unwrap();
    let saved = h.device.save_state().unwrap();
    assert_eq!(saved.queues[RX].next_avail, 0);
    assert_eq!(active.ctx.queues.state(RX).unwrap(), cursor);
    assert_eq!(active.rx.len(), SIZE as usize);

    restore(&mut h, saved.clone());
    h.tick();
    assert_eq!(h.device.active.as_ref().unwrap().rx.len(), SIZE as usize);
    assert_eq!(h.device.save_state().unwrap(), saved);
}

#[test]
fn restored_resets_precede_guest_tx_and_survive_re_export() {
    let temp = Temp::new();
    let path = temp.path("connect");
    let listener = UnixListener::bind(&path).unwrap();
    let mut h = Harness::new(vec![PortMapping::Connect { port: 2696, path }]);
    let mut hosts = Vec::new();
    for port in 7000..7003 {
        h.send(Packet {
            header: guest(REQUEST, port, 2696),
            payload: vec![],
        });
        assert_eq!(h.next(RESPONSE).header.dst_port, port);
        let (host, _) = listener.accept().unwrap();
        bounded(&host);
        hosts.push(host);
    }
    // Consume all but one prefetched RX buffer with real host traffic.
    h.refill = false;
    while h.device.active.as_ref().unwrap().rx.len() > 1 {
        hosts.last_mut().unwrap().write_all(b"x").unwrap();
        assert_eq!(h.next(RW).payload, b"x");
    }
    let saved = h.device.save_state().unwrap();
    let tx_avail = h.tx.avail;
    submit(
        &mut h,
        &Packet {
            header: guest(REQUEST, 7000, 2696),
            payload: vec![],
        },
    );
    restore(&mut h, saved);

    for port in 7000..7003 {
        if port != 7000 {
            h.rx.submit(&h.memory, &[], true, HEADER_LEN + 4096);
        }
        if port == 7002 {
            h.rx.submit(&h.memory, &[], true, HEADER_LEN + 4096);
        }
        h.tick();
        let packet = h.packets.pop_front().expect("RST precedes any response");
        let header = packet.header;
        assert_eq!(
            (
                header.op,
                header.src_cid,
                header.dst_cid,
                header.src_port,
                header.dst_port,
                header.socket_type
            ),
            (RST, 2, 3, 2696, port, STREAM)
        );
        assert!(packet.payload.is_empty());
        if port != 7002 {
            assert!(h.packets.is_empty());
            assert!(h.tx.take(&h.memory).is_empty());
            let active = h.device.active.as_ref().unwrap();
            assert_eq!(active.ctx.queues.state(TX).unwrap().next_avail, tx_avail);
            assert!(
                h.registrar.ready().is_empty(),
                "starved resets must not spin"
            );
            let mid = h.device.save_state().unwrap();
            let snap: VsockSnapshot = postcard::from_bytes(&mid.device.payload).unwrap();
            assert_eq!(
                snap.resets,
                ((port + 1)..7003)
                    .map(|p| reset(p, 2696, STREAM))
                    .collect::<Vec<_>>()
            );
            assert_eq!(mid.queues[RX].next_avail, h.rx.used);
            restore(&mut h, mid);
        }
    }
    assert_eq!(h.next(RESPONSE).header.dst_port, 7000);
    assert_eq!(h.tx.take(&h.memory).len(), 1);
    let (_host, _) = listener.accept().unwrap();
    assert_eq!(snapshot(&h.device).resets, [reset(7000, 2696, STREAM)]);
}

#[test]
fn save_refuses_pending_guest_tx() {
    let mut h = Harness::new(vec![]);
    h.device
        .active
        .as_mut()
        .unwrap()
        .backend
        .outgoing
        .extend((0..MAX_PENDING).map(|_| Packet {
            header: guest(CREDIT_UPDATE, 7000, 2696),
            payload: vec![],
        }));
    submit(
        &mut h,
        &Packet {
            header: guest(REQUEST, 7000, 2696),
            payload: vec![],
        },
    );
    h.device.on_event(DeviceEvent::QueueKick(0)).unwrap();
    assert_eq!(h.device.active.as_ref().unwrap().tx.len(), 1);
    assert!(h.tx.take(&h.memory).is_empty());
    assert_eq!(
        h.device.save_state(),
        Err(SnapshotError::InvalidState(
            "vsock guest TX packets are pending"
        ))
    );
}

#[test]
fn save_refuses_unconsumed_guest_tx_reusing_a_reset_key() {
    let temp = Temp::new();
    let path = temp.path("connect");
    let _listener = UnixListener::bind(&path).unwrap();
    let mut h = Harness::new(vec![PortMapping::Connect { port: 2696, path }]);
    h.guest_connect(2696);

    for op in [RST, REQUEST] {
        submit(
            &mut h,
            &Packet {
                header: guest(op, 7000, 2696),
                payload: vec![],
            },
        );
    }
    assert_eq!(
        h.device.save_state(),
        Err(SnapshotError::InvalidState(
            "vsock guest TX conflicts with a snapshot reset"
        ))
    );

    h.tick();
    assert_eq!(h.next(RESPONSE).header.dst_port, 7000);
    assert!(h.packets.is_empty());
    assert_eq!(h.tx.take(&h.memory).len(), 2);
}

/// Every envelope and identity fault is refused before the device activates.
#[test]
fn restore_rejects_bad_envelopes_and_identities() {
    let mut h = Harness::new(vec![]);
    h.tick();
    let valid = h.device.save_state().unwrap();
    let snap: VsockSnapshot = postcard::from_bytes(&valid.device.payload).unwrap();
    let with = |snap: &VsockSnapshot| DeviceSnapshot {
        payload: postcard::to_allocvec(snap).unwrap(),
        ..valid.device.clone()
    };
    let mut cases: Vec<(DeviceSnapshot, Vec<QueueSnapshot>, &'static str)> = vec![
        (
            DeviceSnapshot {
                format: u32::from_le_bytes(*b"BAD!"),
                ..valid.device.clone()
            },
            valid.queues.clone(),
            "invalid vsock snapshot format",
        ),
        (
            DeviceSnapshot {
                version: valid.device.version + 1,
                ..valid.device.clone()
            },
            valid.queues.clone(),
            "unsupported vsock snapshot version",
        ),
        (
            DeviceSnapshot {
                payload: vec![0; MAX_SNAPSHOT_PAYLOAD_LEN + 1],
                ..valid.device.clone()
            },
            valid.queues.clone(),
            "oversized vsock snapshot payload",
        ),
        (
            DeviceSnapshot {
                payload: [valid.device.payload.clone(), vec![0x99]].concat(),
                ..valid.device.clone()
            },
            valid.queues.clone(),
            "trailing bytes in vsock snapshot",
        ),
    ];
    let mut bad = snap.clone();
    bad.cid = 4;
    cases.push((
        with(&bad),
        valid.queues.clone(),
        "vsock snapshot CID mismatch",
    ));
    for cursor in [0, u32::MAX] {
        let mut bad = snap.clone();
        bad.ports_start = cursor;
        cases.push((
            with(&bad),
            valid.queues.clone(),
            "vsock snapshot host port cursor is out of range",
        ));
    }
    let mut bad_queues = valid.queues.clone();
    bad_queues[2].ready = false;
    cases.push((
        valid.device.clone(),
        bad_queues,
        "vsock snapshot queue is not ready",
    ));
    for index in 0..valid.queues.len() {
        let mut bad_queues = valid.queues.clone();
        bad_queues[index].next_avail = 1;
        cases.push((
            valid.device.clone(),
            bad_queues,
            "vsock snapshot queue indices diverge",
        ));
    }

    for (bad_device, bad_queues, expected_reason) in cases {
        let mut target = Vsock::new(3, vec![]).unwrap();
        target.set_features(0).unwrap();
        let registrar = Arc::new(Registrar::new());
        let queues = restore_queues(&h, &bad_queues);
        assert_eq!(
            target.restore_state(bad_device, restore_context(&h, registrar.clone(), queues)),
            Err(DeviceError::NeedsReset(expected_reason))
        );
        assert!(target.active.is_none());
        assert_eq!(registrar.len(), 0, "a refused restore registers nothing");
    }

    let mut target = Vsock::new(3, vec![]).unwrap();
    assert_eq!(
        target.restore_state(
            valid.device.clone(),
            restore_context(
                &h,
                Arc::new(Registrar::new()),
                restore_queues(&h, &valid.queues),
            )
        ),
        Err(DeviceError::NeedsReset(
            "vsock snapshot before feature negotiation"
        ))
    );
}

/// The full reset backlog must fit the VM's outer MMIO snapshot envelope with
/// maximal ports, cursor, selectors and ring addresses at the 52-bit guest
/// physical address limit. One identity more stays inside that envelope and is
/// refused by the device's count guard through the real `BusDevice` restore.
#[test]
fn mmio_snapshot_round_trips_the_full_reset_backlog() {
    use crate::bus::BusDevice;
    use crate::virtio::mmio::{MmioTransportState, TransportQueues};

    let mut source = TransportHarness::new(vec![]);
    source.activate();
    source.workers.pause().unwrap();
    let source_state = source.mmio.save_state().unwrap();
    let mut state = source_state.clone();
    state.device_features_sel = u32::MAX;
    state.driver_features_sel = u32::MAX;
    state.queue_sel = u32::MAX;
    state.interrupt.status = 3;
    state.pending_kicks = 0b111;
    let device = state.device.as_mut().unwrap();
    let mut snap: VsockSnapshot = postcard::from_bytes(&device.payload).unwrap();
    snap.ports_start = u32::MAX - 1;
    snap.resets = (0..MAX_RESETS as u32)
        .map(|index| reset(u32::MAX - MAX_RESETS as u32 + index, u32::MAX, u16::MAX))
        .collect();

    // Ring addresses at the 52-bit guest physical address limit the CPUID
    // check accepts take eight postcard bytes in `TransportQueues::Active`.
    let base = (1u64 << 52) - 0x200000;
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(base), 0x200000)]).unwrap());
    let TransportQueues::Active(ref mut queues) = state.queues else {
        panic!("expected active transport queues");
    };
    for (index, queue) in queues.iter_mut().enumerate() {
        queue.desc_table = base + index as u64 * 0x10000;
        queue.avail_ring = queue.desc_table + 0x1000;
        queue.used_ring = queue.desc_table + 0x2000;
        if index == RX {
            queue.next_avail = u16::MAX;
            queue.next_used = u16::MAX;
        }
        memory
            .write_obj(queue.next_avail.to_le(), GuestAddress(queue.avail_ring + 2))
            .unwrap();
        memory
            .write_obj(queue.next_used.to_le(), GuestAddress(queue.used_ring + 2))
            .unwrap();
    }
    let expected_rx = queues[RX];
    device.payload = postcard::to_allocvec(&snap).unwrap();

    // Restore, then export through the production wrapper: the envelope must
    // carry the whole backlog, and a second restore must reproduce it.
    let mut restored = TransportHarness::with_memory(vec![], memory.clone());
    restored.workers.pause().unwrap();
    restored.mmio.restore_state(state).unwrap();
    let saved = BusDevice::save_state(&restored.mmio).unwrap();
    assert!(
        saved.payload.len() <= 4096,
        "MMIO snapshot is {} bytes",
        saved.payload.len()
    );
    let mut target = TransportHarness::with_memory(vec![], memory.clone());
    target.workers.pause().unwrap();
    BusDevice::restore_state(&mut target.mmio, saved.clone()).unwrap();
    assert_eq!(BusDevice::save_state(&target.mmio).unwrap(), saved);
    let device_state = target.device.lock().unwrap().save_state().unwrap();
    let again: VsockSnapshot = postcard::from_bytes(&device_state.device.payload).unwrap();
    assert_eq!(again, snap);
    assert_eq!(postcard::to_allocvec(&again.resets[0]).unwrap().len(), 10);

    let rx_queue = device_state.queues[RX];
    assert_eq!(rx_queue, expected_rx);
    target.rx = Driver {
        base: rx_queue.desc_table,
        data: base + 0x40000,
        avail: rx_queue.next_avail,
        used: rx_queue.next_used,
    };
    for _ in 0..SIZE {
        target.rx.submit(&memory, &[], true, HEADER_LEN);
    }
    target.workers.resume().unwrap();
    for key in &snap.resets {
        let header = target.next(RST).header;
        assert_eq!(
            (header.dst_port, header.src_port, header.socket_type),
            (key.guest, key.host, key.socket_type)
        );
    }
    assert_eq!(target.read(0x70), 15);

    // One identity more still fits the envelope, so the refusal comes from the
    // device's own count guard.
    let mut oversized: MmioTransportState = postcard::from_bytes(&saved.payload).unwrap();
    let device = oversized.device.as_mut().unwrap();
    let mut full: VsockSnapshot = postcard::from_bytes(&device.payload).unwrap();
    full.resets.insert(0, reset(0, u32::MAX, u16::MAX));
    device.payload = postcard::to_allocvec(&full).unwrap();
    let oversized = DeviceSnapshot {
        payload: postcard::to_allocvec(&oversized).unwrap(),
        ..saved.clone()
    };
    assert!(
        oversized.payload.len() <= 4096,
        "the 385-identity MMIO snapshot is {} bytes",
        oversized.payload.len()
    );
    let mut refused = TransportHarness::with_memory(vec![], memory.clone());
    refused.workers.pause().unwrap();
    let error = BusDevice::restore_state(&mut refused.mmio, oversized).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("vsock snapshot reset identities exceed the bound"),
        "{error}"
    );
    assert_eq!(source.mmio.save_state().unwrap(), source_state);
}
