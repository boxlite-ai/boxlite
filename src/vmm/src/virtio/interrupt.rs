// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The virtio-mmio interrupt handle.
//!
//! The transport owns one [`MmioInterrupt`] and gives the device an
//! `Arc<dyn VirtioInterrupt>` through [`ActivationContext`]. The handle keeps
//! the interrupt status bits, the device status register and the configuration
//! generation, and raises the device's edge interrupt line.
//!
//! Linux reads InterruptStatus, acknowledges the bits it read, and then handles
//! them. On an edge line, a bit that arrives between the read and the
//! acknowledgement would otherwise have no future edge, so [`ack_interrupt`]
//! pulses again while any status remains set.
//!
//! [`ActivationContext`]: super::ActivationContext

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

use super::{NEEDS_RESET, SnapshotError, VirtioInterrupt};
use crate::irq::IrqLine;

/// The device used a buffer.
const USED: u8 = 0x1;
/// The device configuration changed.
const CONFIG: u8 = 0x2;

/// Serializable snapshot of [`MmioInterrupt`]'s atomic status registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MmioInterruptState {
    pub(crate) status: u8,
    pub(crate) device_status: u8,
    pub(crate) config_generation: u8,
}

/// The virtio-mmio interrupt and status handle.
pub(crate) struct MmioInterrupt {
    line: IrqLine,
    status: AtomicU8,
    device_status: AtomicU8,
    config_generation: AtomicU8,
    /// Whether this handle is still in its initial unused cold state.
    ///
    /// Tracked independently of `config_generation` because the 8-bit virtio
    /// counter wraps back to `0` after 256 configuration interrupts.
    pristine: AtomicBool,
}

impl MmioInterrupt {
    /// Wraps the device's interrupt line.
    pub(crate) fn new(line: IrqLine) -> Self {
        Self {
            line,
            status: AtomicU8::new(0),
            device_status: AtomicU8::new(0),
            config_generation: AtomicU8::new(0),
            pristine: AtomicBool::new(true),
        }
    }

    /// Whether no interrupt, status, config-generation, or committed restore
    /// mutation has occurred on this handle yet.
    pub(crate) fn is_pristine(&self) -> bool {
        self.pristine.load(Ordering::SeqCst)
    }

    /// Clears the interrupt and device status for a driver reset. The
    /// configuration generation stays monotonic across resets.
    pub(crate) fn reset(&self) {
        self.status.store(0, Ordering::SeqCst);
        self.device_status.store(0, Ordering::SeqCst);
    }

    /// Adds `bits` to the device status unless a bit in `blocked` is set.
    ///
    /// A driver status write uses this so it cannot replace the register with
    /// a snapshot taken before a worker set [`NEEDS_RESET`] or `FAILED`.
    pub(crate) fn update_device_status(&self, bits: u8, blocked: u8) {
        self.pristine.store(false, Ordering::SeqCst);
        let mut current = self.device_status.load(Ordering::SeqCst);
        loop {
            if current & blocked != 0 {
                return;
            }
            match self.device_status.compare_exchange_weak(
                current,
                current | bits,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Captures the atomic interrupt, device status, and config generation
    /// registers for snapshot persistence.
    pub(crate) fn save_state(&self) -> MmioInterruptState {
        MmioInterruptState {
            status: self.status.load(Ordering::SeqCst),
            device_status: self.device_status.load(Ordering::SeqCst),
            config_generation: self.config_generation.load(Ordering::SeqCst),
        }
    }

    /// Restores the atomic interrupt, device status, and config generation
    /// registers without pulsing the edge-triggered interrupt line.
    ///
    /// Requires a pristine handle so a reset-but-used transport cannot restore
    /// over prior guest-visible state, even after 256 config interrupts wrap
    /// `config_generation` back to `0`.
    pub(crate) fn restore_state(&self, state: MmioInterruptState) -> Result<(), SnapshotError> {
        if state.status & !(USED | CONFIG) != 0 {
            return Err(SnapshotError::InvalidState("invalid interrupt status bits"));
        }
        if !self.pristine.load(Ordering::SeqCst) {
            return Err(SnapshotError::InvalidState(
                "interrupt state is not pristine",
            ));
        }
        self.status.store(state.status, Ordering::SeqCst);
        self.device_status
            .store(state.device_status, Ordering::SeqCst);
        self.config_generation
            .store(state.config_generation, Ordering::SeqCst);
        self.pristine.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Reverts an uncommitted [`Self::restore_state`] before guest execution.
    pub(crate) fn rollback_state(&self, state: MmioInterruptState, was_pristine: bool) {
        self.status.store(state.status, Ordering::SeqCst);
        self.device_status
            .store(state.device_status, Ordering::SeqCst);
        self.config_generation
            .store(state.config_generation, Ordering::SeqCst);
        self.pristine.store(was_pristine, Ordering::SeqCst);
    }

    /// Pulses the line. A failed pulse leaves the status bit set so a later
    /// raise or acknowledgement can try again.
    fn pulse(&self) {
        if let Err(error) = self.line.pulse() {
            tracing::warn!(%error, "raising a virtio interrupt failed");
        }
    }
}

impl VirtioInterrupt for MmioInterrupt {
    fn raise(&self) {
        self.pristine.store(false, Ordering::SeqCst);
        self.status.fetch_or(USED, Ordering::SeqCst);
        self.pulse();
    }

    fn interrupt_status(&self) -> u8 {
        self.status.load(Ordering::SeqCst)
    }

    fn ack_interrupt(&self, bits: u8) {
        let previous = self.status.fetch_and(!bits, Ordering::SeqCst);
        if previous & !bits != 0 {
            self.pulse();
        }
    }

    fn config_generation(&self) -> u8 {
        self.config_generation.load(Ordering::SeqCst)
    }

    fn raise_config(&self) {
        self.pristine.store(false, Ordering::SeqCst);
        self.config_generation.fetch_add(1, Ordering::SeqCst);
        self.status.fetch_or(CONFIG, Ordering::SeqCst);
        self.pulse();
    }

    fn device_status(&self) -> u8 {
        self.device_status.load(Ordering::SeqCst)
    }

    fn set_device_status(&self, status: u8) {
        self.pristine.store(false, Ordering::SeqCst);
        self.device_status.store(status, Ordering::SeqCst);
    }

    fn set_needs_reset(&self) {
        self.pristine.store(false, Ordering::SeqCst);
        self.device_status.fetch_or(NEEDS_RESET, Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "../../tests/virtio/interrupt.rs"]
mod tests;
