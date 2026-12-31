// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Parked KVM vCPUs: a vCPU the host has not granted keeps its descriptor but
//! has no worker thread, so no thread can enter the guest on its behalf.
//!
//! KVM can latch INIT and SIPI while a vCPU is parked. Reading MP state
//! during capture can apply those events before the next guest entry.

use kvm_bindings::{KVM_MP_STATE_HALTED, KVM_MP_STATE_INIT_RECEIVED, KVM_MP_STATE_UNINITIALIZED};
use std::os::fd::AsRawFd;

use super::{KvmVcpu, kick::WorkerSignal, vcpu::KvmVcpuFd};
use crate::{Error, Result};

/// A KVM vCPU with no worker thread. It can move to the thread that resumes it.
#[derive(Debug)]
pub struct DetachedKvmVcpu {
    fd: KvmVcpuFd,
    signal: i32,
}

impl DetachedKvmVcpu {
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
        let state = self
            .fd
            .get_mp_state()
            .map_err(|source| Error::ConfigureVcpu {
                id: self.fd.id,
                operation: "read MP state",
                source: source.into(),
            })?;
        Ok(matches!(
            state.mp_state,
            KVM_MP_STATE_HALTED | KVM_MP_STATE_UNINITIALIZED | KVM_MP_STATE_INIT_RECEIVED
        ))
    }

    fn save_state(&mut self) -> Result<crate::X86VcpuState> {
        self.fd.save_state()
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
