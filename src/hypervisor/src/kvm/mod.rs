// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! KVM operations. The initial implementation targets Linux x86_64.

#[cfg(target_arch = "x86_64")]
mod kick;

#[cfg(target_arch = "x86_64")]
pub use kick::KvmVcpuHandle;

#[cfg(target_arch = "x86_64")]
mod memory;

#[cfg(target_arch = "x86_64")]
mod registers;

#[cfg(target_arch = "x86_64")]
mod features;

#[cfg(target_arch = "x86_64")]
mod nested;

#[cfg(target_arch = "x86_64")]
mod vcpu;

#[cfg(target_arch = "x86_64")]
mod vm;

#[cfg(target_arch = "x86_64")]
mod detached;

#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) use nested::parse_nested_state_cap;

#[cfg(target_arch = "x86_64")]
pub use detached::DetachedKvmVcpu;

#[cfg(target_arch = "x86_64")]
pub use vm::{KvmVm, PreparedKvm};

#[cfg(target_arch = "x86_64")]
pub use vcpu::KvmVcpu;
