// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The i8042 keyboard controller, kept for the CPU reset Linux sends through
//! it (`reboot=k`); the guest kernel has no keyboard driver.

use std::{
    convert::Infallible,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use vm_superio::{I8042Device, Trigger};

use crate::{
    bus::{BusDevice, DeviceSnapshot, SnapshotSupport},
    error::Error,
    events::{Event, EventSender},
};

const SNAPSHOT_FORMAT: u32 = u32::from_le_bytes(*b"I804");
const SNAPSHOT_VERSION: u32 = 1;

/// Turns the controller's CPU reset into [`Event::GuestReset`], once: the
/// first reset ends the VM, and Linux writes up to ten.
struct ResetTrigger {
    event_sender: EventSender,
    reset_sent: Arc<AtomicBool>,
}

impl Trigger for ResetTrigger {
    type E = Infallible;

    fn trigger(&self) -> Result<(), Infallible> {
        if !self.reset_sent.swap(true, Ordering::AcqRel) {
            self.event_sender.send(Event::GuestReset);
        }
        Ok(())
    }
}

/// The controller behind port 0x60, vm-superio's register 0, and port 0x64,
/// its register 4; KVM serves 0x61, between them, for the PIT.
pub(crate) struct I8042 {
    controller: I8042Device<ResetTrigger>,
    reset_sent: Arc<AtomicBool>,
}

impl I8042 {
    pub(crate) fn new(event_sender: EventSender) -> Self {
        let reset_sent = Arc::new(AtomicBool::new(false));
        Self {
            controller: I8042Device::new(ResetTrigger {
                event_sender,
                reset_sent: Arc::clone(&reset_sent),
            }),
            reset_sent,
        }
    }
}

// Each port is one byte wide, so the bus passes one-byte accesses only.
impl BusDevice for I8042 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        // Reads 0, no byte waiting and room for a command: all Linux checks.
        data.fill(self.controller.read(offset as u8));
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if let [value] = data {
            let Ok(()) = self.controller.write(offset as u8, *value);
        }
    }

    fn snapshot_support(&self) -> SnapshotSupport {
        SnapshotSupport::Stopped
    }

    fn save_state(&self) -> crate::error::Result<DeviceSnapshot> {
        if self.reset_sent.load(Ordering::Acquire) {
            return Err(Error::Snapshot(io::Error::other(
                "i8042 reset already sent",
            )));
        }
        Ok(DeviceSnapshot {
            format: SNAPSHOT_FORMAT,
            version: SNAPSHOT_VERSION,
            payload: Vec::new(),
        })
    }

    fn restore_state(&mut self, state: DeviceSnapshot) -> crate::error::Result<()> {
        let invalid = |msg: &str| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, msg));
        if state.format != SNAPSHOT_FORMAT {
            return Err(invalid("invalid i8042 snapshot format"));
        }
        if state.version != SNAPSHOT_VERSION {
            return Err(invalid("unsupported i8042 snapshot version"));
        }
        if !state.payload.is_empty() {
            return Err(invalid("unexpected i8042 snapshot payload"));
        }
        self.reset_sent.store(false, Ordering::Release);
        Ok(())
    }
}
