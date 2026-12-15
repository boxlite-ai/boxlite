// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The 8250 UART at COM1, over vm-superio's 16550A model. Guest output goes
//! to the console queue; there is no serial input yet.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use vm_superio::{
    Serial, Trigger,
    serial::{Error as UartError, NoEvents, SerialState},
};

use super::console::ConsoleWriter;
use crate::{
    bus::{BusDevice, DeviceSnapshot, SnapshotSupport, UNCLAIMED_READ},
    error::Error,
    events::{Event, EventSender},
    irq::IrqLine,
};

const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"SER8");
const SNAPSHOT_VERSION: u32 = 1;
const MAX_SNAPSHOT_PAYLOAD_LEN: usize = 256;
const MAX_FIFO_LEN: usize = 64;
const VALID_IER_BITS: u8 = 0x0f;

/// Raises the UART interrupt as an edge on its line unless suppressed during
/// cold snapshot restore.
struct IrqTrigger {
    line: Arc<IrqLine>,
    suppress: Arc<AtomicBool>,
}

impl Trigger for IrqTrigger {
    type E = Error;

    fn trigger(&self) -> Result<(), Error> {
        if self.suppress.load(Ordering::Acquire) {
            return Ok(());
        }
        self.line.pulse()
    }
}

struct SuppressGuard<'a>(&'a AtomicBool);

impl Drop for SuppressGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Serialize, Deserialize)]
struct SerialSnapshot {
    baud_divisor_low: u8,
    baud_divisor_high: u8,
    interrupt_enable: u8,
    interrupt_identification: u8,
    line_control: u8,
    line_status: u8,
    modem_control: u8,
    modem_status: u8,
    scratch: u8,
    in_buffer: Vec<u8>,
}

impl From<SerialState> for SerialSnapshot {
    fn from(state: SerialState) -> Self {
        Self {
            baud_divisor_low: state.baud_divisor_low,
            baud_divisor_high: state.baud_divisor_high,
            interrupt_enable: state.interrupt_enable,
            interrupt_identification: state.interrupt_identification,
            line_control: state.line_control,
            line_status: state.line_status,
            modem_control: state.modem_control,
            modem_status: state.modem_status,
            scratch: state.scratch,
            in_buffer: state.in_buffer,
        }
    }
}

impl From<SerialSnapshot> for SerialState {
    fn from(snap: SerialSnapshot) -> Self {
        Self {
            baud_divisor_low: snap.baud_divisor_low,
            baud_divisor_high: snap.baud_divisor_high,
            interrupt_enable: snap.interrupt_enable,
            interrupt_identification: snap.interrupt_identification,
            line_control: snap.line_control,
            line_status: snap.line_status,
            modem_control: snap.modem_control,
            modem_status: snap.modem_status,
            scratch: snap.scratch,
            in_buffer: snap.in_buffer,
        }
    }
}

/// The serial port. Output never blocks the guest; a failed interrupt ends
/// the VM.
pub(crate) struct Serial8250 {
    uart: Serial<IrqTrigger, NoEvents, ConsoleWriter>,
    irq: Arc<IrqLine>,
    suppress: Arc<AtomicBool>,
    console: ConsoleWriter,
    event_sender: EventSender,
    /// Whether a failed interrupt was already reported.
    irq_failed: bool,
}

impl Serial8250 {
    pub(crate) fn new(irq: IrqLine, console: ConsoleWriter, event_sender: EventSender) -> Self {
        let irq = Arc::new(irq);
        let suppress = Arc::new(AtomicBool::new(false));
        let trigger = IrqTrigger {
            line: Arc::clone(&irq),
            suppress: Arc::clone(&suppress),
        };
        Self {
            uart: Serial::new(trigger, console.clone()),
            irq,
            suppress,
            console,
            event_sender,
            irq_failed: false,
        }
    }
}

// The port range spans the eight UART registers, so every offset fits a `u8`.
impl BusDevice for Serial8250 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match data {
            [value] => *value = self.uart.read(offset as u8),
            // The registers take byte accesses only.
            data => data.fill(UNCLAIMED_READ),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let [value] = data else { return };
        match self.uart.write(offset as u8, *value) {
            // The console queue never fails, and only input fills the FIFO.
            Ok(()) | Err(UartError::FullFifo | UartError::IOError(_)) => {}
            Err(UartError::Trigger(error)) => {
                if !std::mem::replace(&mut self.irq_failed, true) {
                    self.event_sender.send(Event::DeviceFailed(error));
                }
            }
        }
    }

    fn snapshot_support(&self) -> SnapshotSupport {
        SnapshotSupport::Stopped
    }

    fn save_state(&self) -> crate::error::Result<DeviceSnapshot> {
        if self.irq_failed {
            return Err(Error::Snapshot(io::Error::other(
                "serial interrupt previously failed",
            )));
        }
        let snap = SerialSnapshot::from(self.uart.state());
        let payload =
            postcard::to_allocvec(&snap).map_err(|err| Error::Snapshot(io::Error::other(err)))?;
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload,
        })
    }

    fn restore_state(&mut self, state: DeviceSnapshot) -> crate::error::Result<()> {
        let invalid = |msg: &str| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, msg));
        if state.format != SNAPSHOT_FORMAT {
            return Err(invalid("invalid serial snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(invalid("unsupported serial snapshot version"));
        }
        if state.payload.len() > MAX_SNAPSHOT_PAYLOAD_LEN {
            return Err(invalid("oversized serial snapshot payload"));
        }
        let (snap, trailing) = postcard::take_from_bytes::<SerialSnapshot>(&state.payload)
            .map_err(|err| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, err)))?;
        if !trailing.is_empty() {
            return Err(invalid("trailing bytes in serial snapshot"));
        }
        if snap.in_buffer.len() > MAX_FIFO_LEN {
            return Err(invalid("serial snapshot FIFO exceeds capacity"));
        }
        if snap.interrupt_enable & !VALID_IER_BITS != 0 {
            return Err(invalid("invalid serial interrupt enable register"));
        }

        let uart_state = SerialState::from(snap);
        let trigger = IrqTrigger {
            line: Arc::clone(&self.irq),
            suppress: Arc::clone(&self.suppress),
        };
        self.suppress.store(true, Ordering::Release);
        let _guard = SuppressGuard(&self.suppress);
        let uart = Serial::from_state(&uart_state, trigger, NoEvents, self.console.clone())
            .map_err(|err| {
                Error::Snapshot(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to restore serial state: {err:?}"),
                ))
            })?;
        self.uart = uart;
        self.irq_failed = false;
        Ok(())
    }
}
