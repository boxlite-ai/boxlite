// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, io};

use boxlite_hypervisor::{
    NESTED_STATE_FORMAT_SVM, NESTED_STATE_FORMAT_VMX, X86NestedState, X86VcpuState, X86VmState,
    x86_vcpu_core_serde,
};
use serde::{Deserialize, Serialize};

use super::image::{
    MAX_MACHINE_STATE_LEN, VERSION_V2, VERSION_V3, VERSION_V4, VERSION_V5, VERSION_V6,
};
use crate::{
    Error, Result,
    bus::NamedDeviceSnapshot,
    config::MAX_VCPUS,
    hotplug::HotplugSnapshot,
    lifecycle::Nesting,
    virtio::{fs::state::MAX_PAYLOAD_BYTES, mmio::MAX_MMIO_SNAPSHOT_PAYLOAD_LEN},
};

const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LMA: u64 = 1 << 10;
const MAX_DEVICES: usize = 32;
/// The largest device payload: the virtio-fs session bound plus the
/// transport's envelope allowance.
pub(super) const MAX_DEVICE_PAYLOAD_BYTES: usize =
    MAX_PAYLOAD_BYTES + MAX_MMIO_SNAPSHOT_PAYLOAD_LEN;

#[derive(Debug)]
pub(crate) struct MachineState {
    pub(crate) vcpus: Vec<VcpuRecord>,
    pub(crate) platform: X86VmState,
    pub(crate) devices: Vec<NamedDeviceSnapshot>,
    pub(crate) hotplug: Option<HotplugSnapshot>,
    /// The lowest `granted` IDs have workers. All configured IDs have records.
    pub(crate) granted: u8,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct VcpuRecord {
    pub(crate) id: u8,
    #[serde(with = "x86_vcpu_core_serde")]
    pub(crate) state: X86VcpuState,
}

impl MachineState {
    fn has_nested_state(&self) -> bool {
        self.vcpus
            .iter()
            .any(|record| record.state.nested_state.is_some())
    }

    fn has_ssp(&self) -> bool {
        self.vcpus.iter().any(|record| record.state.ssp.is_some())
    }

    pub(crate) fn nesting(&self) -> Nesting {
        match self
            .vcpus
            .first()
            .and_then(|record| record.state.nested_state.as_ref())
        {
            Some(nested) => match nested.format() {
                NESTED_STATE_FORMAT_VMX => Nesting::Vmx,
                NESTED_STATE_FORMAT_SVM => Nesting::Svm,
                _ => unreachable!("validated X86NestedState format"),
            },
            None => Nesting::Disabled,
        }
    }

    pub(super) fn version(&self) -> u32 {
        if self.has_ssp() {
            VERSION_V6
        } else if self.has_nested_state() {
            VERSION_V5
        } else if usize::from(self.granted) != self.vcpus.len() {
            VERSION_V4
        } else if self.hotplug.is_some() {
            VERSION_V3
        } else {
            VERSION_V2
        }
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let nested_count = self
            .vcpus
            .iter()
            .filter(|record| record.state.nested_state.is_some())
            .count();
        if nested_count != 0 && nested_count != self.vcpus.len() {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::InvalidData,
                "mixed nested_state presence across vCPUs",
            )));
        }
        // Postcard tuples concatenate their fields without framing. Each version
        // extends the preceding wire layout, independent of the Rust struct.
        let base = (&self.vcpus, &self.platform, &self.devices);
        let bytes = match self.version() {
            VERSION_V2 => postcard::to_allocvec(&base),
            VERSION_V3 => postcard::to_allocvec(&(base, &self.hotplug)),
            VERSION_V4 => postcard::to_allocvec(&(base, &self.hotplug, self.granted)),
            VERSION_V5 => {
                let nested_states = self.nested_states();
                postcard::to_allocvec(&(base, &self.hotplug, self.granted, &nested_states))
            }
            VERSION_V6 => {
                let nested_states = self.nested_states();
                let ssp_states: Vec<Option<u64>> =
                    self.vcpus.iter().map(|record| record.state.ssp).collect();
                postcard::to_allocvec(&(
                    base,
                    &self.hotplug,
                    self.granted,
                    &nested_states,
                    &ssp_states,
                ))
            }
            _ => unreachable!(),
        }
        .map_err(|error| Error::Snapshot(std::io::Error::other(error)))?;
        if bytes.len() > MAX_MACHINE_STATE_LEN as usize {
            return Err(Error::Snapshot(io::Error::new(
                io::ErrorKind::InvalidData,
                "machine state exceeds the 32 MiB limit",
            )));
        }
        Ok(bytes)
    }

    fn nested_states(&self) -> Vec<&X86NestedState> {
        if !self.has_nested_state() {
            return Vec::new();
        }
        self.vcpus
            .iter()
            .map(|record| {
                record
                    .state
                    .nested_state
                    .as_ref()
                    .expect("checked all vCPUs have nested_state")
            })
            .collect()
    }

    pub(crate) fn decode(bytes: &[u8], expected: u32, version: u32) -> Result<Self> {
        let invalid = |reason| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, reason));
        let decode_error =
            |error| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, error));
        // Read the leading sequence length before deserializing its records.
        let (count, _) = postcard::take_from_bytes::<usize>(bytes).map_err(decode_error)?;
        if !(1..=usize::from(MAX_VCPUS)).contains(&count) || count != expected as usize {
            return Err(invalid("invalid machine vCPU count"));
        }
        let ((mut vcpus, platform, devices), tail): ((Vec<VcpuRecord>, _, _), _) =
            postcard::take_from_bytes(bytes).map_err(decode_error)?;
        let (hotplug, tail) = match version {
            VERSION_V2 => (None, tail),
            VERSION_V3 | VERSION_V4 | VERSION_V5 | VERSION_V6 => {
                postcard::take_from_bytes(tail).map_err(decode_error)?
            }
            _ => return Err(invalid("unsupported snapshot version")),
        };
        let (granted, nested_states, ssp_states, trailing) = match version {
            VERSION_V4 => {
                let (grant, trailing) =
                    postcard::take_from_bytes::<u8>(tail).map_err(decode_error)?;
                if !(1..count).contains(&usize::from(grant)) {
                    return Err(invalid("invalid partial vCPU grant"));
                }
                (grant, None, None, trailing)
            }
            VERSION_V5 => {
                let (grant, tail) = postcard::take_from_bytes::<u8>(tail).map_err(decode_error)?;
                if !(1..=count).contains(&usize::from(grant)) {
                    return Err(invalid("invalid vCPU grant"));
                }
                let (nested, trailing) = decode_nested_states(tail, count, true)?;
                (grant, nested, None, trailing)
            }
            VERSION_V6 => {
                let (grant, tail) = postcard::take_from_bytes::<u8>(tail).map_err(decode_error)?;
                if !(1..=count).contains(&usize::from(grant)) {
                    return Err(invalid("invalid vCPU grant"));
                }
                let (nested, tail) = decode_nested_states(tail, count, false)?;
                let (ssp_count, _) =
                    postcard::take_from_bytes::<usize>(tail).map_err(decode_error)?;
                if ssp_count != count {
                    return Err(invalid("SSP count does not match vCPU count"));
                }
                let (ssps, trailing): (Vec<Option<u64>>, _) =
                    postcard::take_from_bytes(tail).map_err(decode_error)?;
                if ssps.len() != count {
                    return Err(invalid("SSP count does not match vCPU count"));
                }
                (grant, nested, Some(ssps), trailing)
            }
            _ => (count as u8, None, None, tail),
        };
        if !trailing.is_empty() {
            return Err(invalid("trailing bytes in machine state"));
        }
        if let Some(nested_states) = nested_states {
            for (record, nested) in vcpus.iter_mut().zip(nested_states) {
                record.state.nested_state = Some(nested);
            }
        }
        if let Some(ssp_states) = ssp_states {
            for (record, ssp) in vcpus.iter_mut().zip(ssp_states) {
                record.state.ssp = ssp;
            }
        }
        let state = Self {
            vcpus,
            platform,
            devices,
            hotplug,
            granted,
        };
        let mut uniform_nesting = None;
        for (id, record) in state.vcpus.iter().enumerate() {
            if usize::from(record.id) != id {
                return Err(invalid("vCPU records must be contiguous and ordered by id"));
            }
            let sregs = &record.state.sregs;
            if sregs.cr0 & CR0_PG != 0 && sregs.cr4 & CR4_PAE != 0 && sregs.efer & EFER_LMA == 0 {
                return Err(invalid("32-bit paged PAE vCPU state is unsupported"));
            }
            let cpuid_nesting = crate::cpu_features::kvm_cpuid_nesting(&record.state.cpuid)
                .map_err(Error::Snapshot)?;
            match (&record.state.nested_state, cpuid_nesting) {
                (None, Nesting::Vmx | Nesting::Svm) => {
                    return Err(Error::Snapshot(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "snapshot lacks nested CPU state; cold boot from disk instead",
                    )));
                }
                (Some(_), Nesting::Disabled) => {
                    return Err(invalid("nested state present without VMX/SVM CPUID"));
                }
                (Some(nested), Nesting::Vmx) if nested.format() != NESTED_STATE_FORMAT_VMX => {
                    return Err(invalid("nested state format does not match VMX CPUID"));
                }
                (Some(nested), Nesting::Svm) if nested.format() != NESTED_STATE_FORMAT_SVM => {
                    return Err(invalid("nested state format does not match SVM CPUID"));
                }
                (None, Nesting::Disabled) | (Some(_), Nesting::Vmx | Nesting::Svm) => {}
            }
            match uniform_nesting {
                Some(expected_nesting) if cpuid_nesting != expected_nesting => {
                    return Err(invalid("vCPU nested virtualization modes do not match"));
                }
                None => uniform_nesting = Some(cpuid_nesting),
                _ => {}
            }
        }
        let irqchip_ids = state
            .platform
            .irqchips
            .each_ref()
            .map(|chip| chip.as_kvm().chip_id);
        if irqchip_ids != [0, 1, 2] {
            return Err(invalid("IRQ chip IDs must be 0, 1, and 2 in order"));
        }
        if state.platform.pit.is_none() {
            return Err(invalid("missing PIT state"));
        }
        if state.devices.len() > MAX_DEVICES {
            return Err(invalid("too many device snapshots"));
        }
        let mut seen = HashSet::with_capacity(state.devices.len());
        for entry in &state.devices {
            if entry.name.is_empty() {
                return Err(invalid("empty device snapshot name"));
            }
            if !seen.insert(entry.name.as_str()) {
                return Err(invalid("duplicate device snapshot name"));
            }
            if entry.state.payload.len() > MAX_DEVICE_PAYLOAD_BYTES {
                return Err(invalid("device snapshot payload exceeds limit"));
            }
        }
        let has_virtio_mem = state.devices.iter().any(|entry| entry.name == "virtio-mem");
        if version == VERSION_V3 && state.hotplug.is_none() {
            return Err(invalid("v3 snapshot missing hotplug state"));
        }
        if state.hotplug.is_some() != has_virtio_mem {
            return Err(invalid(
                "hotplug snapshot does not match virtio-mem device presence",
            ));
        }
        if let Some(hotplug) = &state.hotplug {
            hotplug.validate_static().map_err(Error::Snapshot)?;
        }
        Ok(state)
    }
}

/// Decodes the per-vCPU nested-state vector. V5 requires one entry per vCPU;
/// V6 permits an empty vector when the snapshot has no nested state.
fn decode_nested_states(
    tail: &[u8],
    count: usize,
    require_all: bool,
) -> Result<(Option<Vec<X86NestedState>>, &[u8])> {
    let decode_error = |error| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, error));
    let invalid = |reason| Error::Snapshot(io::Error::new(io::ErrorKind::InvalidData, reason));
    // Check length before allocating the nested state vector.
    let (nested_count, _) = postcard::take_from_bytes::<usize>(tail).map_err(decode_error)?;
    let valid_count = if require_all {
        nested_count == count
    } else {
        nested_count == 0 || nested_count == count
    };
    if !valid_count {
        return Err(invalid("nested state count does not match vCPU count"));
    }
    let (nested, tail): (Vec<X86NestedState>, _) =
        postcard::take_from_bytes(tail).map_err(decode_error)?;
    if nested.len() != nested_count {
        return Err(invalid("nested state count does not match vCPU count"));
    }
    let nested = if nested_count == 0 {
        None
    } else {
        Some(nested)
    };
    Ok((nested, tail))
}
