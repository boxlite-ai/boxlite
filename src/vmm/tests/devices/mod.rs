// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The legacy platform through the chipset, with the mock VM as the
//! interrupt controller: serial output and THRE, a failing interrupt, the
//! i8042 reset, and the port map.

use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use super::{CMOS, COM1, I8042_COMMAND, I8042_DATA, add_legacy_devices};
use crate::{
    bus::{BusDevice, DeviceSnapshot, SnapshotSupport, UNCLAIMED_READ},
    chipset::{Chipset, ChipsetBuilder, Conflict},
    devices::{
        console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
        i8042::I8042,
        serial::Serial8250,
    },
    error::Error,
    events::{Event, EventLoop},
    irq::IrqLine,
    mock_vm::{Call, MockVm},
};

const IER: u64 = COM1 + 1;
const IIR: u64 = COM1 + 2;
const LSR: u64 = COM1 + 5;
/// IER: interrupt when the transmitter holding register is empty.
const IER_THRE: u8 = 0x02;
/// IIR with THRE pending and the FIFO bits of a 16550A.
const IIR_THRE: u8 = 0xc2;

/// One edge on GSI 4.
const GSI_4_EDGE: [Call; 2] = [
    Call::SetIrqLine {
        line: 4,
        level: true,
    },
    Call::SetIrqLine {
        line: 4,
        level: false,
    },
];

/// Guest serial output, shared with the test.
#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Machine {
    chipset: Chipset,
    console: ConsoleWorker,
    vm: Arc<MockVm>,
    events: EventLoop,
}

impl Machine {
    fn new(vm: MockVm, output: Output) -> Self {
        let vm = Arc::new(vm);
        let events = EventLoop::new().unwrap();
        let (writer, console) =
            ConsoleWorker::spawn(Box::new(output), DEFAULT_QUEUE_BYTES).unwrap();
        let mut builder = ChipsetBuilder::new(vm.clone(), events.sender());
        add_legacy_devices(&mut builder, writer, Box::new(|| 0)).unwrap();
        Self {
            chipset: builder.build().unwrap(),
            console,
            vm,
            events,
        }
    }

    fn outb(&self, port: u64, value: u8) {
        self.chipset.buses().pio.write(port, &[value]);
    }

    fn inb(&self, port: u64) -> u8 {
        let mut value = [0];
        self.chipset.buses().pio.read(port, &mut value);
        value[0]
    }

    fn next_event(&mut self) -> Option<Event> {
        self.events.wait(Some(Duration::ZERO)).unwrap()
    }
}

#[test]
fn guest_output_reaches_the_sink_and_thre_raises_gsi_4() {
    let output = Output::default();
    let mut machine = Machine::new(MockVm::new(), output.clone());

    // Linux probes for a working THRE interrupt by enabling it.
    machine.outb(IER, IER_THRE);
    assert_eq!(machine.inb(IIR), IIR_THRE, "the IER write raises THRE");
    machine.outb(COM1, b'h');
    // THRE fires again only once the guest has read IIR.
    assert_eq!(machine.inb(IIR), IIR_THRE);
    machine.outb(COM1, b'i');

    assert_eq!(machine.vm.calls(), GSI_4_EDGE.repeat(3));
    assert!(machine.next_event().is_none());
    machine.console.finish();
    assert_eq!(*output.0.lock().unwrap(), b"hi");
}

#[test]
fn a_failed_interrupt_is_reported_once_and_stops_the_vm() {
    // The first two sets of GSI 4 fail, so neither edge completes.
    let mut machine = Machine::new(MockVm::failing_at(&[0, 1]), Output::default());

    machine.outb(IER, IER_THRE);
    machine.inb(IIR);
    machine.outb(COM1, b'x');

    let event = machine.next_event();
    assert!(
        matches!(
            event,
            Some(Event::DeviceFailed(Error::Hypervisor(
                boxlite_hypervisor::Error::SetIrqLine { line: 4, .. }
            )))
        ),
        "{event:?}"
    );
    assert!(machine.next_event().is_none(), "reported once");
}

#[test]
fn the_first_0xfe_at_the_command_port_resets_the_guest() {
    let mut machine = Machine::new(MockVm::new(), Output::default());

    machine.outb(I8042_DATA, 0xfe);
    machine.outb(I8042_COMMAND, 0xad);
    assert!(machine.next_event().is_none());
    // No byte waiting and room for a command, so Linux sends the reset.
    assert_eq!(machine.inb(I8042_COMMAND), 0);

    machine.outb(I8042_COMMAND, 0xfe);
    let event = machine.next_event();
    machine.outb(I8042_COMMAND, 0xfe);
    assert!(matches!(event, Some(Event::GuestReset)), "{event:?}");
    assert!(
        machine.next_event().is_none(),
        "only the first reset is sent"
    );
}

#[test]
fn the_legacy_ports_and_the_in_kernel_windows_are_the_only_claims() {
    let machine = Machine::new(MockVm::new(), Output::default());

    // The ports around each device, those between the i8042 ports, and the
    // PIT's speaker port, which KVM serves and no device may take.
    for port in [0x3f7, 0x400, 0x6f, 0x72, 0x5f, 0x61, 0x62, 0x63, 0x65, 0x80] {
        assert_eq!(machine.inb(port), UNCLAIMED_READ, "port {port:#x}");
    }
    assert_eq!(machine.chipset.buses().pio.unclaimed(), (10, 0));
    // The transmitter is idle, and CMOS register B reads 24-hour mode.
    assert_eq!(machine.inb(LSR), 0x60);
    machine.outb(CMOS, 0x0b);
    assert_eq!(machine.inb(CMOS + 1), 0x02);
    // The UART registers take byte accesses only.
    let mut wide = [0; 2];
    machine.chipset.buses().pio.read(COM1, &mut wide);
    machine.chipset.buses().pio.write(COM1, b"ab");
    assert_eq!(wide, [UNCLAIMED_READ; 2]);
}

#[test]
fn a_second_platform_conflicts_with_every_legacy_claim() {
    let vm = Arc::new(MockVm::new());
    let events = EventLoop::new().unwrap();
    let mut builder = ChipsetBuilder::new(vm, events.sender());
    let (writer, _console) = ConsoleWorker::spawn(Box::new(Output::default()), 16).unwrap();
    let (second, _second_console) = ConsoleWorker::spawn(Box::new(Output::default()), 16).unwrap();
    add_legacy_devices(&mut builder, writer, Box::new(|| 0)).unwrap();
    add_legacy_devices(&mut builder, second, Box::new(|| 0)).unwrap();

    let error = builder.build().err().expect("the ports are taken");
    let Error::ChipsetConflicts(conflicts) = &error else {
        panic!("{error:?}");
    };
    let named: Vec<String> = conflicts.iter().map(ToString::to_string).collect();
    assert_eq!(
        named,
        [
            "in-kernel PIC claims port range 0x20+0x2, held by in-kernel PIC",
            "in-kernel PIC claims port range 0xa0+0x2, held by in-kernel PIC",
            "in-kernel PIC claims port range 0x4d0+0x2, held by in-kernel PIC",
            "in-kernel PIT claims port range 0x40+0x4, held by in-kernel PIT",
            "in-kernel PIT claims port range 0x61+0x1, held by in-kernel PIT",
            "in-kernel IOAPIC claims MMIO range 0xfec00000+0x1000, held by in-kernel IOAPIC",
            "in-kernel local APIC claims MMIO range 0xfee00000+0x1000, held by in-kernel local APIC",
            "com1 claims port range 0x3f8+0x8, held by com1",
            "com1 claims interrupt line 4, held by com1",
            "cmos claims port range 0x70+0x2, held by cmos",
            "cmos claims interrupt line 8, held by cmos",
            "i8042 claims port range 0x60+0x1, held by i8042",
            "i8042 claims port range 0x64+0x1, held by i8042",
        ]
    );
    assert!(matches!(
        conflicts[8],
        Conflict::LineTaken {
            line: 4,
            claimant: "com1",
            owner: "com1"
        }
    ));
}

#[test]
fn serial_snapshot_round_trips_and_suppresses_restore_irq_pulse() {
    let vm = Arc::new(MockVm::new());
    let events = EventLoop::new().unwrap();
    let (writer, _console) = ConsoleWorker::spawn(Box::new(Output::default()), 64).unwrap();
    let mut serial = Serial8250::new(IrqLine::new(vm.clone(), 4), writer, events.sender());
    assert_eq!(serial.snapshot_support(), SnapshotSupport::Stopped);

    // Program DLL/DLM via DLAB, LCR, IER (with THRE), and SCR.
    serial.write(3, &[0x80]); // DLAB=1
    serial.write(0, &[0x0c]); // DLL
    serial.write(1, &[0x01]); // DLM
    serial.write(3, &[0x03]); // 8N1, DLAB=0
    serial.write(1, &[IER_THRE]); // Enables THRE and latches IIR_THRE
    serial.write(7, &[0x5a]); // SCR
    assert_eq!(vm.calls(), GSI_4_EDGE);

    let snap = serial.save_state().unwrap();

    // Restore into a fresh Serial8250 and verify zero IRQ pulses during restore.
    let restore_vm = Arc::new(MockVm::new());
    let restore_events = EventLoop::new().unwrap();
    let (restore_writer, mut restore_console) =
        ConsoleWorker::spawn(Box::new(Output::default()), 64).unwrap();
    let mut restored = Serial8250::new(
        IrqLine::new(restore_vm.clone(), 4),
        restore_writer,
        restore_events.sender(),
    );
    restored.restore_state(snap).unwrap();
    assert!(
        restore_vm.calls().is_empty(),
        "restore_state must suppress Serial::from_state IRQ pulse"
    );

    let mut val = [0u8];
    restored.read(1, &mut val);
    assert_eq!(val[0], IER_THRE);
    restored.read(2, &mut val);
    assert_eq!(val[0], IIR_THRE);
    restored.read(3, &mut val);
    assert_eq!(val[0], 0x03);
    restored.read(7, &mut val);
    assert_eq!(val[0], 0x5a);
    restored.write(3, &[0x83]); // DLAB=1
    restored.read(0, &mut val);
    assert_eq!(val[0], 0x0c);
    restored.read(1, &mut val);
    assert_eq!(val[0], 0x01);
    restored.write(3, &[0x03]); // DLAB=0

    // Writing THR after restore pulses GSI 4 normally.
    restored.write(0, b"z");
    assert_eq!(restore_vm.calls(), GSI_4_EDGE);
    restore_console.finish();
}

#[test]
fn serial_snapshot_round_trips_in_buffer_and_rejects_invalid_states() {
    let vm = Arc::new(MockVm::new());
    let events = EventLoop::new().unwrap();
    let (writer, _console) = ConsoleWorker::spawn(Box::new(Output::default()), 64).unwrap();
    let mut serial = Serial8250::new(IrqLine::new(vm.clone(), 4), writer, events.sender());

    // Build a valid snapshot carrying buffered RX bytes by patching a saved baseline.
    serial.write(7, &[0x33]);
    let mut snap = serial.save_state().unwrap();
    // Baseline in_buffer is empty (last byte 0x00 in postcard); replace with [2, b'a', b'b'].
    assert_eq!(snap.payload.last().copied(), Some(0));
    snap.payload.pop();
    snap.payload.extend_from_slice(&[2, b'a', b'b']);
    // Also set LSR DR bit (index 5 in SerialSnapshot) so guest reads see RX data ready.
    snap.payload[5] |= 0x01;

    serial.restore_state(snap.clone()).unwrap();
    let re_saved = serial.save_state().unwrap();
    assert_eq!(re_saved, snap);

    let mut byte = [0u8];
    serial.read(0, &mut byte);
    assert_eq!(byte[0], b'a');
    serial.read(0, &mut byte);
    assert_eq!(byte[0], b'b');

    // Reject invalid format, version, oversized payload, trailing bytes, >64 FIFO, bad IER.
    serial.write(7, &[0x77]);
    let valid = serial.save_state().unwrap();

    let mut bad_format = valid.clone();
    bad_format.format = u32::from_le_bytes(*b"BAD!");
    assert!(matches!(
        serial.restore_state(bad_format),
        Err(Error::Snapshot(_))
    ));

    let mut bad_version = valid.clone();
    bad_version.version = 2;
    assert!(matches!(
        serial.restore_state(bad_version),
        Err(Error::Snapshot(_))
    ));

    let mut oversized = valid.clone();
    oversized.payload = vec![0u8; 257];
    assert!(matches!(
        serial.restore_state(oversized),
        Err(Error::Snapshot(_))
    ));

    let mut trailing = valid.clone();
    trailing.payload.push(0xaa);
    assert!(matches!(
        serial.restore_state(trailing),
        Err(Error::Snapshot(_))
    ));

    let mut over_fifo = valid.clone();
    over_fifo.payload.pop();
    over_fifo.payload.push(65);
    over_fifo.payload.extend(std::iter::repeat_n(b'x', 65));
    assert!(matches!(
        serial.restore_state(over_fifo),
        Err(Error::Snapshot(_))
    ));

    let mut bad_ier = valid;
    bad_ier.payload[2] = 0x10; // bit 4 is reserved in IER
    assert!(matches!(
        serial.restore_state(bad_ier),
        Err(Error::Snapshot(_))
    ));

    // Zero side effects: SCR is still 0x77 and no spurious IRQ pulses occurred.
    serial.read(7, &mut byte);
    assert_eq!(byte[0], 0x77);
    assert!(vm.calls().is_empty());
}

#[test]
fn serial_save_state_rejects_after_irq_failure() {
    let vm = Arc::new(MockVm::failing_at(&[0, 1]));
    let events = EventLoop::new().unwrap();
    let (writer, _console) = ConsoleWorker::spawn(Box::new(Output::default()), 64).unwrap();
    let mut serial = Serial8250::new(IrqLine::new(vm, 4), writer, events.sender());

    serial.write(1, &[IER_THRE]);
    assert!(matches!(serial.save_state(), Err(Error::Snapshot(_))));
}

#[test]
fn i8042_snapshot_round_trip_and_rejection() {
    let mut events = EventLoop::new().unwrap();
    let mut kbd = I8042::new(events.sender());
    assert_eq!(kbd.snapshot_support(), SnapshotSupport::Stopped);

    let snap = kbd.save_state().unwrap();
    assert_eq!(snap.format, u32::from_le_bytes(*b"I804"));
    assert_eq!(snap.version, 1);
    assert!(snap.payload.is_empty());

    // Invalid snapshots are rejected with zero side effects.
    assert!(matches!(
        kbd.restore_state(DeviceSnapshot {
            format: u32::from_le_bytes(*b"BAD!"),
            version: 1,
            payload: Vec::new(),
        }),
        Err(Error::Snapshot(_))
    ));
    assert!(matches!(
        kbd.restore_state(DeviceSnapshot {
            format: u32::from_le_bytes(*b"I804"),
            version: 2,
            payload: Vec::new(),
        }),
        Err(Error::Snapshot(_))
    ));
    assert!(matches!(
        kbd.restore_state(DeviceSnapshot {
            format: u32::from_le_bytes(*b"I804"),
            version: 1,
            payload: vec![1],
        }),
        Err(Error::Snapshot(_))
    ));

    kbd.restore_state(snap).unwrap();

    // Triggering guest reset causes save_state to reject.
    kbd.write(4, &[0xfe]);
    assert!(matches!(
        events.wait(Some(Duration::ZERO)).unwrap(),
        Some(Event::GuestReset)
    ));
    assert!(matches!(kbd.save_state(), Err(Error::Snapshot(_))));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "kvm.rs"]
mod kvm;
