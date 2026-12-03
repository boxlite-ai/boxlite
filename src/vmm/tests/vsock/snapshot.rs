// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Device snapshots: prefetched RX chains saved as never taken, reset
//! identities, the restored backend's reset backlog, and the refusals around
//! them. Restores run over the source's rings, as a cold restore does over the
//! restored RAM image.

use super::*;

fn restore_context(h: &Harness, registrar: Arc<Registrar>) -> RestoreContext {
    RestoreContext {
        memory: h.memory.clone().into(),
        interrupt: h.interrupt.clone(),
        events: registrar,
        waker: Arc::new(|| {}),
        sender: EventLoop::new().unwrap().sender(),
        event_idx: false,
        indirect: false,
    }
}

fn submit(h: &mut Harness, packet: &Packet) {
    let mut data = packet.header.encode().to_vec();
    data.extend(&packet.payload);
    h.tx.submit(&h.memory, &data, false, data.len());
}

/// Runs one RX kick and `events` on `device`, then settles its backend
/// readiness, collects the guest packets and re-posts the buffers they used.
fn drive(
    h: &mut Harness,
    device: &mut Vsock,
    registrar: &Arc<Registrar>,
    events: impl IntoIterator<Item = DeviceEvent>,
) -> Vec<Packet> {
    device.on_event(DeviceEvent::QueueKick(0)).unwrap();
    for event in events {
        device.on_event(event).unwrap();
    }
    for _ in 0..8 {
        let ready = registrar.ready();
        if ready.is_empty() {
            break;
        }
        for event in ready {
            device.on_event(event).unwrap();
        }
    }
    let received = h.rx.take(&h.memory);
    if h.refill {
        for _ in 0..received.len() {
            h.rx.submit(&h.memory, &[], true, HEADER_LEN + 4096);
        }
    }
    received
        .into_iter()
        .map(|data| Packet::read(&mut data.as_slice()).unwrap())
        .collect()
}

fn keys(resets: &[ResetKey]) -> Vec<(u32, u32, u16)> {
    resets
        .iter()
        .map(|key| (key.guest, key.host, key.socket_type))
        .collect()
}

/// Opens a guest flow from `guest_port` to the mapped host `port`.
fn guest_connect_from(h: &mut Harness, guest_port: u32, port: u32) -> Header {
    let header = guest(REQUEST, guest_port, port);
    h.send(Packet {
        header: header.clone(),
        payload: vec![],
    });
    let response = h.next(RESPONSE);
    assert_eq!(
        (response.header.src_port, response.header.dst_port),
        (port, guest_port)
    );
    header
}

fn reset(guest: u32, host: u32, socket_type: u16) -> ResetKey {
    ResetKey {
        guest,
        host,
        socket_type,
    }
}

fn rst_flows(packets: &[Packet]) -> Vec<(u32, u32, u16)> {
    let mut flows: Vec<_> = packets
        .iter()
        .filter(|packet| packet.header.op == RST)
        .map(|packet| {
            (
                packet.header.dst_port,
                packet.header.src_port,
                packet.header.socket_type,
            )
        })
        .collect();
    flows.sort_unstable();
    flows
}

/// Both flow directions are live and RX buffers are prefetched. The snapshot
/// records those chains as never taken and both flow identities; the restored
/// backend delivers one RST per flow before any new work, then accepts a new
/// flow and re-exports it as the only live identity.
#[test]
fn snapshot_round_trips_prefetched_rx_and_resets_live_flows_before_new_work() {
    let temp = Temp::new();
    let connect_path = temp.path("connect");
    let host_listener = UnixListener::bind(&connect_path).unwrap();
    let listen_path = temp.path("listen");
    let mut h = Harness::new(vec![
        PortMapping::Connect {
            port: 2696,
            path: connect_path.clone(),
        },
        PortMapping::Listen {
            port: 2695,
            listener: UnixListener::bind(&listen_path).unwrap(),
        },
    ]);
    // Guest flow 7000 -> 2696.
    let guest_flow = h.guest_connect(2696);
    let (mut host_side, _) = host_listener.accept().unwrap();
    bounded(&host_side);
    // Host flow: the backend allocates a host port and names the listen
    // mapping's guest port in the REQUEST.
    let mut host_client = UnixStream::connect(&listen_path).unwrap();
    bounded(&host_client);
    let request = h.next(REQUEST);
    let host_flow_guest = request.header.dst_port;
    let host_flow_host = request.header.src_port;
    assert_eq!(host_flow_guest, 2695);
    assert!(host_flow_host >= FIRST_HOST_PORT);
    h.send(Packet {
        header: guest(RESPONSE, host_flow_guest, host_flow_host),
        payload: vec![],
    });
    h.send(data(&guest_flow, b"ping"));
    let mut bytes = [0; 4];
    host_side.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"ping");
    host_client.write_all(b"pong").unwrap();
    assert_eq!(h.next(RW).payload, b"pong");

    let pending = h.device.active.as_ref().unwrap().rx.len();
    assert!(pending >= 2, "the guest keeps RX buffers prefetched");
    let completed = h.rx.used;
    let ports_start = h.device.active.as_ref().unwrap().backend.ports_start();
    let saved = h.device.save_state().unwrap();
    assert_eq!(saved.format, u32::from_le_bytes(*b"VSKT"));
    assert_eq!(saved.version, 1);
    let (snap, _) = postcard::take_from_bytes::<VsockSnapshot>(&saved.payload).unwrap();
    assert_eq!(snap.cid, 3);
    assert_eq!(snap.queues[0].next_avail, completed);
    assert_eq!(snap.queues[0].next_used, completed);
    assert_eq!(snap.ports_start, ports_start);
    let mut expected = vec![
        (7000, 2696, STREAM),
        (host_flow_guest, host_flow_host, STREAM),
    ];
    expected.sort_unstable();
    assert_eq!(keys(&snap.resets), expected);
    // The source keeps its chains and connections.
    assert_eq!(h.device.active.as_ref().unwrap().rx.len(), pending);
    assert_eq!(
        h.device
            .active
            .as_ref()
            .unwrap()
            .backend
            .reset_keys()
            .count(),
        2
    );

    // Restore over the same rings into a fresh device with its own listener.
    let registrar = Arc::new(Registrar::new());
    let mut device = Vsock::new(
        3,
        vec![
            PortMapping::Connect {
                port: 2696,
                path: connect_path.clone(),
            },
            PortMapping::Listen {
                port: 2695,
                listener: UnixListener::bind(temp.path("listen-restored")).unwrap(),
            },
        ],
    )
    .unwrap();
    device.set_features(0).unwrap();
    device
        .restore_state(saved.clone(), restore_context(&h, registrar.clone()))
        .unwrap();
    assert_eq!(
        device.active.as_ref().unwrap().resets.len(),
        2,
        "every inherited flow waits for its reset"
    );
    let ready = registrar.ready();
    assert_eq!(ready.len(), 1, "restore schedules the first pass");
    let packets = drive(&mut h, &mut device, &registrar, ready);
    assert_eq!(rst_flows(&packets), expected);
    assert!(
        packets.iter().all(|packet| packet.header.op == RST),
        "no other packet precedes the resets: {:?}",
        packets
            .iter()
            .map(|packet| &packet.header)
            .collect::<Vec<_>>()
    );
    for packet in &packets {
        assert_eq!((packet.header.src_cid, packet.header.dst_cid), (2, 3));
        assert!(packet.payload.is_empty());
    }
    assert_eq!(h.rx.used, completed + 2);
    assert!(device.active.as_ref().unwrap().resets.is_empty());

    // New guest work through the restored backend reaches the host.
    submit(
        &mut h,
        &Packet {
            header: guest(REQUEST, 7100, 2696),
            payload: vec![],
        },
    );
    let packets = drive(&mut h, &mut device, &registrar, []);
    let response = packets
        .iter()
        .find(|packet| packet.header.op == RESPONSE)
        .expect("a new flow connects after the resets");
    assert_eq!(response.header.dst_port, 7100);
    let (new_host, _) = host_listener.accept().unwrap();
    bounded(&new_host);
    assert_eq!(h.tx.take(&h.memory).len(), 1);

    let again = device.save_state().unwrap();
    let (resaved, _) = postcard::take_from_bytes::<VsockSnapshot>(&again.payload).unwrap();
    assert_eq!(resaved.resets, [reset(7100, 2696, STREAM)]);
    assert_eq!(resaved.queues[0].next_avail, h.rx.used);
}

/// Three inherited flows with one posted RX buffer: one RST per pass. A guest
/// REQUEST for an inherited flow waits in its ring until the backlog empties,
/// and a re-export during delivery carries the remaining identities.
#[test]
fn restored_resets_precede_guest_tx_and_survive_re_export() {
    let temp = Temp::new();
    let path = temp.path("connect");
    let host_listener = UnixListener::bind(&path).unwrap();
    let mut h = Harness::new(vec![PortMapping::Connect {
        port: 2696,
        path: path.clone(),
    }]);
    // Every accepted host side stays open, so all three flows remain live.
    let mut hosts = Vec::new();
    for guest_port in [7000, 7001, 7002] {
        guest_connect_from(&mut h, guest_port, 2696);
        let (host, _) = host_listener.accept().unwrap();
        bounded(&host);
        hosts.push(host);
    }
    // Leave exactly one prefetched buffer: host data consumes buffers without a refill.
    h.refill = false;
    assert!(!h.device.active.as_ref().unwrap().rx.is_empty());
    while h.device.active.as_ref().unwrap().rx.len() > 1 {
        hosts.last_mut().unwrap().write_all(b"x").unwrap();
        h.tick();
    }
    let completed = h.rx.used;
    let tx_avail = h
        .device
        .active
        .as_ref()
        .unwrap()
        .ctx
        .queues
        .state(1)
        .unwrap()
        .next_avail;
    let saved = h.device.save_state().unwrap();

    // The guest asks for an inherited flow again before any reset is delivered.
    let request = Packet {
        header: guest(REQUEST, 7000, 2696),
        payload: vec![],
    };
    submit(&mut h, &request);
    let registrar = Arc::new(Registrar::new());
    let mut device = Vsock::new(
        3,
        vec![PortMapping::Connect {
            port: 2696,
            path: path.clone(),
        }],
    )
    .unwrap();
    device.set_features(0).unwrap();
    device
        .restore_state(saved, restore_context(&h, registrar.clone()))
        .unwrap();
    let packets = drive(&mut h, &mut device, &registrar, registrar.ready());
    assert_eq!(rst_flows(&packets), [(7000, 2696, STREAM)]);
    let active = device.active.as_ref().unwrap();
    assert_eq!(active.resets.len(), 2);
    assert_eq!(active.tx.len(), 0, "guest TX waits for the resets");
    let tx_state = active.ctx.queues.state(1).unwrap();
    assert_eq!(
        tx_state.next_avail, tx_avail,
        "the REQUEST stays in the avail ring"
    );
    assert!(h.tx.take(&h.memory).is_empty());
    assert!(
        registrar.ready().is_empty(),
        "starved delivery stops scheduling"
    );

    // Re-export during delivery keeps the remaining identities and cursors.
    let mid = device.save_state().unwrap();
    let (snap, _) = postcard::take_from_bytes::<VsockSnapshot>(&mid.payload).unwrap();
    assert_eq!(
        snap.resets,
        [reset(7001, 2696, STREAM), reset(7002, 2696, STREAM)]
    );
    assert_eq!(snap.queues[0].next_avail, completed + 1);

    // Each posted buffer delivers one more RST; the last one releases the REQUEST.
    let mut hosts = Vec::new();
    for remaining in [1usize, 0] {
        h.rx.submit(&h.memory, &[], true, HEADER_LEN + 4096);
        if remaining == 0 {
            // The RESPONSE that releases the REQUEST needs a buffer of its own.
            h.rx.submit(&h.memory, &[], true, HEADER_LEN + 4096);
        }
        let packets = drive(&mut h, &mut device, &registrar, []);
        let resets = packets
            .iter()
            .filter(|packet| packet.header.op == RST)
            .count();
        if remaining == 1 {
            assert_eq!(resets, 1, "one RST per posted buffer");
            assert_eq!(device.active.as_ref().unwrap().resets.len(), 1);
            assert!(h.tx.take(&h.memory).is_empty());
        } else {
            assert_eq!(resets, 1);
            assert!(device.active.as_ref().unwrap().resets.is_empty());
            let response = packets
                .iter()
                .find(|packet| packet.header.op == RESPONSE)
                .expect("the waiting REQUEST connects after the last reset");
            assert_eq!(response.header.dst_port, 7000);
            assert_eq!(h.tx.take(&h.memory).len(), 1);
            let (host, _) = host_listener.accept().unwrap();
            bounded(&host);
            hosts.push(host);
        }
    }
    drop(hosts);
}

/// Pending guest TX refuses to save, and the device keeps its activation.
#[test]
fn save_refuses_pending_guest_tx() {
    let temp = Temp::new();
    let path = temp.path("connect");
    let host_listener = UnixListener::bind(&path).unwrap();
    let mut h = Harness::new(vec![PortMapping::Connect { port: 2696, path }]);
    let header = h.guest_connect(2696);
    let (host, _) = host_listener.accept().unwrap();
    bounded(&host);
    // Output at capacity leaves guest TX in `tx` until the guest receives.
    let active = h.device.active.as_mut().unwrap();
    active
        .backend
        .outgoing
        .extend((0..MAX_PENDING).map(|_| Packet {
            header: Header {
                op: CREDIT_UPDATE,
                ..header.clone()
            },
            payload: vec![],
        }));
    let before = active.tx.len();
    submit(
        &mut h,
        &Packet {
            header: Header {
                op: SHUTDOWN,
                flags: SEND,
                ..header.clone()
            },
            payload: vec![],
        },
    );
    h.device.on_event(DeviceEvent::QueueKick(0)).unwrap();
    let active = h.device.active.as_ref().unwrap();
    assert!(
        active.tx.len() > before,
        "the SHUTDOWN waits for host capacity"
    );
    assert_eq!(
        h.device.save_state(),
        Err(SnapshotError::InvalidState(
            "vsock guest TX packets are pending"
        ))
    );
    assert!(h.device.active.is_some());
}

/// Every envelope and identity fault is refused before the device activates.
#[test]
fn restore_rejects_bad_envelopes_and_identities() {
    let temp = Temp::new();
    let path = temp.path("connect");
    let host_listener = UnixListener::bind(&path).unwrap();
    let mut h = Harness::new(vec![PortMapping::Connect {
        port: 2696,
        path: path.clone(),
    }]);
    h.guest_connect(2696);
    let (host, _) = host_listener.accept().unwrap();
    bounded(&host);
    let valid = h.device.save_state().unwrap();
    let (snap, _) = postcard::take_from_bytes::<VsockSnapshot>(&valid.payload).unwrap();
    assert_eq!(snap.resets.len(), 1);

    let with = |snap: &VsockSnapshot| DeviceSnapshot {
        payload: postcard::to_allocvec(snap).unwrap(),
        ..valid.clone()
    };
    let mut cases: Vec<(DeviceSnapshot, &str)> = vec![
        (
            DeviceSnapshot {
                format: u32::from_le_bytes(*b"BAD!"),
                ..valid.clone()
            },
            "invalid vsock snapshot format",
        ),
        (
            DeviceSnapshot {
                version: valid.version + 1,
                ..valid.clone()
            },
            "unsupported vsock snapshot version",
        ),
        (
            DeviceSnapshot {
                payload: vec![0; MAX_SNAPSHOT_PAYLOAD_LEN + 1],
                ..valid.clone()
            },
            "oversized vsock snapshot payload",
        ),
        (
            DeviceSnapshot {
                payload: [valid.payload.clone(), vec![0x99]].concat(),
                ..valid.clone()
            },
            "trailing bytes in vsock snapshot",
        ),
    ];
    let mut bad = snap.clone();
    bad.cid = 4;
    cases.push((with(&bad), "vsock snapshot CID mismatch"));
    for cursor in [0, u32::MAX] {
        let mut bad = snap.clone();
        bad.ports_start = cursor;
        cases.push((
            with(&bad),
            "vsock snapshot host port cursor is out of range",
        ));
    }
    let mut bad = snap.clone();
    bad.queues[2].ready = false;
    cases.push((with(&bad), "vsock snapshot queue is not ready"));

    for (bad, expected_reason) in cases {
        let mut target = Vsock::new(3, vec![]).unwrap();
        target.set_features(0).unwrap();
        let registrar = Arc::new(Registrar::new());
        assert_eq!(
            target.restore_state(bad, restore_context(&h, registrar.clone())),
            Err(DeviceError::NeedsReset(expected_reason))
        );
        assert!(target.active.is_none());
        assert_eq!(registrar.len(), 0, "a refused restore registers nothing");
    }

    // A snapshot without inherited flows restores with an empty backlog.
    let mut none = snap.clone();
    none.resets.clear();
    let mut target = Vsock::new(3, vec![]).unwrap();
    target.set_features(0).unwrap();
    target
        .restore_state(with(&none), restore_context(&h, Arc::new(Registrar::new())))
        .unwrap();
    assert!(target.active.as_ref().unwrap().resets.is_empty());

    // Feature negotiation precedes a restore, and an active device refuses one.
    let mut target = Vsock::new(3, vec![]).unwrap();
    assert_eq!(
        target.restore_state(
            valid.clone(),
            restore_context(&h, Arc::new(Registrar::new()))
        ),
        Err(DeviceError::NeedsReset(
            "vsock snapshot before feature negotiation"
        ))
    );
    let registrar = Arc::new(Registrar::new());
    assert_eq!(
        h.device
            .restore_state(valid, restore_context(&h, registrar)),
        Err(DeviceError::NeedsReset("vsock device is already active"))
    );
    assert!(h.device.active.is_some());
}

/// The full reset backlog must fit the VM's outer MMIO snapshot envelope with
/// maximal ports, cursor, selectors and ring addresses at the 52-bit guest
/// physical address limit. One identity more stays inside that envelope and is
/// refused by the device's count guard through the real `BusDevice` restore.
#[test]
fn mmio_snapshot_round_trips_the_full_reset_backlog() {
    use crate::bus::BusDevice;
    use crate::virtio::mmio::MmioTransportState;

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
    // check accepts take eight postcard bytes, in device and transport metadata.
    let base = (1u64 << 52) - 0x200000;
    let memory = Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(base), 0x200000)]).unwrap());
    for (index, (queue, config)) in snap.queues.iter_mut().zip(&mut state.queues).enumerate() {
        queue.desc_table = base + index as u64 * 0x10000;
        queue.avail_ring = queue.desc_table + 0x1000;
        queue.used_ring = queue.desc_table + 0x2000;
        config.size = queue.size.into();
        config.desc = queue.desc_table;
        config.avail = queue.avail_ring;
        config.used = queue.used_ring;
        memory
            .write_obj(u16::MAX, GuestAddress(queue.avail_ring + 2))
            .unwrap();
        memory
            .write_obj(u16::MAX, GuestAddress(queue.used_ring + 2))
            .unwrap();
    }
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
    let again: VsockSnapshot = postcard::from_bytes(&device_state.payload).unwrap();
    assert_eq!(again, snap);
    assert_eq!(postcard::to_allocvec(&again.resets[0]).unwrap().len(), 10);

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
    restored.workers.shutdown().unwrap();
    target.workers.shutdown().unwrap();
    refused.workers.shutdown().unwrap();
    assert_eq!(source.mmio.save_state().unwrap(), source_state);
    source.workers.shutdown().unwrap();
}
