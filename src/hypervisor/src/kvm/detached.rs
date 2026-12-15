// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Parked KVM vCPUs: a vCPU the host has not granted keeps its descriptor but
//! has no worker thread, so no thread can enter the guest on its behalf.
//!
//! KVM still accepts INIT and SIPI for a parked vCPU and latches them; a
//! thread that later resumes it would run from that stale SIPI vector.
//! [`DetachedKvmVcpu::reset`] drops them first.

use kvm_bindings::{
    KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_UNINITIALIZED,
    KVM_VCPUEVENT_VALID_SMM,
};
use std::os::fd::AsRawFd;

use super::{KvmVcpu, kick::WorkerSignal, vcpu::KvmVcpuFd};
use crate::{Error, Result, VcpuResetError};

/// A KVM vCPU with no worker thread. It can move to the thread that resumes it.
#[derive(Debug)]
pub struct DetachedKvmVcpu {
    fd: KvmVcpuFd,
    signal: i32,
}

impl DetachedKvmVcpu {
    fn failure(&self, operation: &'static str) -> impl Fn(kvm_ioctls::Error) -> Error + '_ {
        move |source| Error::ConfigureVcpu {
            id: self.fd.id,
            operation,
            source: source.into(),
        }
    }

    fn mp_state(&self) -> Result<u32> {
        self.fd
            .get_mp_state()
            .map(|state| state.mp_state)
            .map_err(self.failure("read MP state"))
    }

    /// Clears a latched INIT, then returns the vCPU to waiting for INIT, which
    /// also drops a pending SIPI: KVM accepts a SIPI only after an INIT.
    pub fn reset(&mut self) -> std::result::Result<(), VcpuResetError> {
        let mut events = self.fd.get_vcpu_events().map_err(|source| {
            VcpuResetError::Unchanged(self.failure("read vCPU events")(source))
        })?;
        let mut state = self
            .fd
            .get_mp_state()
            .map_err(|source| VcpuResetError::Unchanged(self.failure("read MP state")(source)))?;
        // Only the SMM group carries the latched INIT; the rest stays as read.
        events.flags = KVM_VCPUEVENT_VALID_SMM;
        events.smi.latched_init = 0;
        state.mp_state = KVM_MP_STATE_UNINITIALIZED;

        self.fd.clear_tsc_save_anchor();
        self.fd.set_vcpu_events(&events).map_err(|source| {
            VcpuResetError::Unavailable(self.failure("clear latched INIT")(source))
        })?;
        self.fd
            .set_mp_state(state)
            .map_err(|source| VcpuResetError::Unavailable(self.failure("wait for INIT")(source)))
    }

    /// Reserves the kick signal on the calling thread and binds the vCPU to it.
    pub fn bind(self) -> Result<KvmVcpu> {
        let bind = || {
            let kick = WorkerSignal::reserve(self.fd.id, self.signal)?;
            kick.configure(self.fd.as_raw_fd())?;
            Ok(kick)
        };
        let kick = bind().map_err(|source| Error::CreateVcpu {
            id: self.fd.id,
            source,
        })?;
        Ok(KvmVcpu::bind(self.fd, kick))
    }
}

impl KvmVcpu {
    /// Releases the worker's signal binding and retains the KVM vCPU.
    pub fn detach(self) -> std::result::Result<DetachedKvmVcpu, (Box<Self>, Error)> {
        let (fd, signal) = self.unbind()?;
        Ok(DetachedKvmVcpu { fd, signal })
    }
}

impl crate::X86DetachedVcpu for DetachedKvmVcpu {
    type Vcpu = KvmVcpu;

    fn is_quiescent(&self) -> Result<bool> {
        Ok(matches!(
            self.mp_state()?,
            KVM_MP_STATE_HALTED | KVM_MP_STATE_UNINITIALIZED | KVM_MP_STATE_INIT_RECEIVED
        ))
    }

    fn reset(&mut self) -> std::result::Result<(), VcpuResetError> {
        Self::reset(self)
    }

    fn bind(self: Box<Self>) -> Result<KvmVcpu> {
        Self::bind(*self)
    }
}

// The suite lives under `tests/` so it stays out of the crate's counted source;
// it is still a unit-test module with access to crate-private items.
#[cfg(test)]
#[path = "../../tests/kvm_park/mod.rs"]
mod tests;
