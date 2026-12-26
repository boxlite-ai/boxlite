// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{path::PathBuf, sync::mpsc};

use boxlite_hypervisor::X86Vm;

use super::image;
use crate::{
    ControlReason, Error, Result,
    lifecycle::export_terminated,
    memory::GuestRam,
    vcpu::{VcpuRun, Workers},
};

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) state_path: PathBuf,
    pub(crate) memory_path: PathBuf,
    pub(crate) reply: mpsc::Sender<Result<()>>,
}

pub(crate) fn drive<H: X86Vm>(
    vcpus: &Workers<'_, H>,
    driver: &mut VcpuRun<'_, '_, H>,
    ram: &GuestRam,
) {
    let lifecycle = vcpus.lifecycle;
    let Some((request, machine)) =
        lifecycle.advance_export(vcpus.chipset, vcpus.host_vm, |paused| {
            driver.can_capture(paused)
        })
    else {
        return;
    };
    let result = machine.and_then(|mut state| {
        driver.capture_parked(&mut state.vcpus)?;
        state.vcpus.sort_unstable_by_key(|record| record.id);
        if state
            .vcpus
            .iter()
            .map(|record| record.id)
            .ne(0..vcpus.max_vcpus)
        {
            return Err(Error::Control {
                operation: "export",
                reason: ControlReason::InvalidState,
            });
        }
        let machine = state.encode()?;
        if !vcpus.sender.try_commit_control() {
            return Err(export_terminated());
        }
        let mut state_file = image::create_new_file(&request.state_path)?;
        let mut memory_file = image::create_new_file(&request.memory_path)?;
        image::write_to_file(
            &mut state_file,
            &mut memory_file,
            u32::from(vcpus.max_vcpus),
            state.version(),
            &machine,
            ram,
            state.hotplug.as_ref(),
        )
    });
    let _ = request.reply.send(lifecycle.finish_export(result));
}
