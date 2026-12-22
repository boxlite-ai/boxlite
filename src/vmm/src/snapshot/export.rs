// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{path::PathBuf, sync::mpsc};

use boxlite_hypervisor::X86Vm;

use super::image;
use crate::{Result, chipset::Chipset, lifecycle::Lifecycle, memory::GuestRam};

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) state_path: PathBuf,
    pub(crate) memory_path: PathBuf,
    pub(crate) reply: mpsc::Sender<Result<()>>,
}

pub(crate) fn drive(
    lifecycle: &Lifecycle,
    chipset: &Chipset,
    host: &impl X86Vm,
    ram: &GuestRam,
    count: u8,
) {
    let Some((request, machine)) = lifecycle.advance_export(chipset, host, count) else {
        return;
    };
    let result = machine
        .and_then(|mut state| {
            state.vcpus.sort_unstable_by_key(|record| record.id);
            let count = state.vcpus.len() as u32;
            state
                .encode()
                .map(|machine| (count, machine, state.hotplug))
        })
        .and_then(|(count, machine, hotplug)| {
            let mut state_file = image::create_new_file(&request.state_path)?;
            let mut memory_file = image::create_new_file(&request.memory_path)?;
            image::write_to(
                &mut state_file,
                &mut memory_file,
                count,
                &machine,
                ram,
                hotplug.as_ref(),
            )
        });
    let _ = request.reply.send(lifecycle.finish_export(result));
}
