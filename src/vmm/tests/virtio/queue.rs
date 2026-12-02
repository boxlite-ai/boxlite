// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! Queue facade tests: dense validation, notification drain, deferred
//! completion, and snapshot save/restore.

use std::sync::Arc;

use virtio_queue::{Queue, QueueState, QueueT, desc::split::Descriptor};
use vm_memory::{Address, Bytes, GuestAddress};

use crate::{
    memory::GuestMemoryMmap,
    virtio::{
        DeviceError, SnapshotError,
        queue::{
            Completion, QueueError, QueueSnapshot, VIRTIO_F_EVENT_IDX, VIRTIO_F_INDIRECT_DESC,
            VirtQueues,
        },
    },
};

const SIZE: u16 = 8;
const DESC: u64 = 0x1000;
const DATA: u64 = 0x7000;
const AVAIL: u64 = 0x8000;
const INDIRECT: u64 = 0x9000;
const USED: u64 = 0xa000;
const DESC2: u64 = 0xb000;
const AVAIL2: u64 = 0xc000;
const USED2: u64 = 0xd000;
const NEXT: u16 = 1;
const INDIRECT_FLAG: u16 = 4;

fn memory() -> Arc<GuestMemoryMmap> {
    Arc::new(GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x10000)]).unwrap())
}

fn read_u16(memory: &GuestMemoryMmap, address: GuestAddress) -> u16 {
    u16::from_le(memory.read_obj(address).unwrap())
}

fn write_u16(memory: &GuestMemoryMmap, address: GuestAddress, value: u16) {
    memory.write_obj(value.to_le(), address).unwrap();
}

fn read_u32(memory: &GuestMemoryMmap, address: GuestAddress) -> u32 {
    u32::from_le(memory.read_obj(address).unwrap())
}

fn ready_queue() -> Queue {
    ready_queue_at(DESC, AVAIL, USED)
}

fn ready_queue_at(desc_table: u64, avail_ring: u64, used_ring: u64) -> Queue {
    let mut queue = Queue::new(SIZE).unwrap();
    queue.try_set_size(SIZE).unwrap();
    queue
        .try_set_desc_table_address(GuestAddress(desc_table))
        .unwrap();
    queue
        .try_set_avail_ring_address(GuestAddress(avail_ring))
        .unwrap();
    queue
        .try_set_used_ring_address(GuestAddress(used_ring))
        .unwrap();
    queue.set_ready(true);
    queue
}

fn prepared(
    queue: Queue,
    event_idx: bool,
    indirect: bool,
    memory: &Arc<GuestMemoryMmap>,
) -> VirtQueues {
    VirtQueues::prepare(
        vec![queue],
        &[SIZE],
        event_idx,
        indirect,
        Arc::clone(memory).into(),
    )
    .unwrap()
}

fn write_desc_at(
    memory: &GuestMemoryMmap,
    desc_table: u64,
    index: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let address = GuestAddress(desc_table + u64::from(index) * 16);
    memory
        .write_obj(Descriptor::new(addr, len, flags, next), address)
        .unwrap();
}

fn write_desc(memory: &GuestMemoryMmap, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
    write_desc_at(memory, DESC, index, addr, len, flags, next);
}

fn add_chain_at(memory: &GuestMemoryMmap, avail_ring: u64, head: u16) {
    let index = read_u16(memory, GuestAddress(avail_ring + 2));
    let slot = GuestAddress(avail_ring + 4 + 2 * u64::from(index % SIZE));
    write_u16(memory, slot, head);
    write_u16(memory, GuestAddress(avail_ring + 2), index.wrapping_add(1));
}

fn add_chain(memory: &GuestMemoryMmap, head: u16) {
    add_chain_at(memory, AVAIL, head);
}

fn used_idx_at(memory: &GuestMemoryMmap, used_ring: u64) -> u16 {
    read_u16(memory, GuestAddress(used_ring + 2))
}

fn used_idx(memory: &GuestMemoryMmap) -> u16 {
    used_idx_at(memory, USED)
}

fn used_entry_at(memory: &GuestMemoryMmap, used_ring: u64, index: u16) -> (u32, u32) {
    let address = GuestAddress(used_ring + 4 + 8 * u64::from(index % SIZE));
    (
        read_u32(memory, address),
        read_u32(memory, address.unchecked_add(4)),
    )
}

fn used_entry(memory: &GuestMemoryMmap, index: u16) -> (u32, u32) {
    used_entry_at(memory, USED, index)
}

fn used_flags(memory: &GuestMemoryMmap) -> u16 {
    read_u16(memory, GuestAddress(USED))
}

fn set_used_event(memory: &GuestMemoryMmap, value: u16) {
    write_u16(memory, GuestAddress(AVAIL + 4 + 2 * u64::from(SIZE)), value);
}

fn avail_event(memory: &GuestMemoryMmap) -> u16 {
    read_u16(memory, GuestAddress(USED + 4 + 8 * u64::from(SIZE)))
}

#[test]
fn feature_bits_match_virtio() {
    assert_eq!(VIRTIO_F_INDIRECT_DESC, 1 << 28);
    assert_eq!(VIRTIO_F_EVENT_IDX, 1 << 29);
}

#[test]
fn prepare_accepts_a_dense_ready_queue() {
    let memory = memory();
    let queues = VirtQueues::prepare(
        vec![ready_queue()],
        &[SIZE],
        true,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    let state = queues.state(0).expect("queue 0 exists");
    assert!(state.event_idx_enabled);
    assert_eq!(state.size, SIZE);
    assert!(queues.is_ready(0));
    assert_eq!(queues.len(), 1);
    assert_eq!(queues.max_size(0), Some(SIZE));
}

#[test]
fn prepare_requires_one_queue_per_slot() {
    let memory = memory();
    assert_eq!(
        VirtQueues::prepare(
            vec![ready_queue()],
            &[SIZE, SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(QueueError::Count {
            expected: 2,
            actual: 1
        })
    );
}

#[test]
fn prepare_checks_each_slot_max_size() {
    let memory = memory();
    assert_eq!(
        VirtQueues::prepare(
            vec![Queue::new(4).unwrap()],
            &[SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(QueueError::MaxSize {
            expected: SIZE,
            actual: 4
        })
    );
}

#[test]
fn prepare_keeps_unready_queues_but_applies_event_idx() {
    let memory = memory();
    let queues = VirtQueues::prepare(
        vec![Queue::new(SIZE).unwrap()],
        &[SIZE],
        true,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    assert!(!queues.is_ready(0));
    assert!(queues.state(0).unwrap().event_idx_enabled);
}

#[test]
fn prepare_rejects_a_zero_avail_ring() {
    let memory = memory();
    let mut queue = ready_queue();
    queue.try_set_avail_ring_address(GuestAddress(0)).unwrap();
    assert_eq!(
        VirtQueues::prepare(
            vec![queue],
            &[SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(QueueError::Invalid)
    );
}

#[test]
fn prepare_rejects_rings_outside_memory() {
    let memory = memory();
    let mut queue = ready_queue();
    queue
        .try_set_used_ring_address(GuestAddress(0x1_0000))
        .unwrap();
    assert_eq!(
        VirtQueues::prepare(
            vec![queue],
            &[SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(QueueError::Memory)
    );
}

#[test]
fn prepare_reapplies_event_idx_after_reset() {
    let memory = memory();
    let mut queue = ready_queue();
    queue.set_event_idx(true);
    queue.reset();
    assert!(!queue.event_idx_enabled());
    let queues = VirtQueues::prepare(
        vec![queue],
        &[SIZE],
        true,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    assert!(queues.state(0).unwrap().event_idx_enabled);
}

#[test]
fn drain_completes_every_available_chain() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for index in 0..3 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    let mut heads = Vec::new();
    let notify = queues
        .drain(0, |chain| {
            heads.push(chain.head_index());
            Ok(Completion::Used(
                chain.map(|descriptor| descriptor.len()).sum(),
            ))
        })
        .unwrap();
    assert!(notify);
    assert_eq!(heads, vec![0, 1, 2]);
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_avail, 3);
    assert_eq!(state.next_used, 3);
    assert_eq!(used_idx(&memory), 3);
    assert_eq!(used_entry(&memory, 0), (0, 4));
    assert_eq!(used_entry(&memory, 1), (1, 4));
    assert_eq!(used_entry(&memory, 2), (2, 4));
}

#[test]
fn empty_drain_does_not_interrupt() {
    for event_idx in [false, true] {
        let memory = memory();
        let mut queues = prepared(ready_queue(), event_idx, false, &memory);
        let notify = queues.drain(0, |_| panic!("no chain")).unwrap();
        assert!(!notify);
        assert_eq!(used_idx(&memory), 0);
        assert_eq!(used_flags(&memory), 0);
        assert_eq!(avail_event(&memory), 0);
    }
}

#[test]
fn without_event_idx_one_interrupt_per_batch() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for index in 0..4 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    assert!(!queues.drain(0, |_| panic!("empty")).unwrap());
    assert_eq!(used_flags(&memory), 0);
}

#[test]
fn event_idx_suppresses_below_threshold() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), true, false, &memory);
    set_used_event(&memory, 5);
    for index in 0..2 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(!queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    for index in 2..6 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
}

#[test]
fn event_idx_wraps_used_indices() {
    let memory = memory();
    let mut queue = ready_queue();
    queue.set_next_used(u16::MAX - 3);
    let mut queues = prepared(queue, true, false, &memory);
    set_used_event(&memory, u16::MAX - 3);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    assert!(!queues.drain(0, |_| panic!("empty")).unwrap());
}

#[test]
fn drain_keeps_work_that_arrives_while_disabled() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    let mut count = 0;
    let notify = queues
        .drain(0, |_| {
            count += 1;
            if count == 1 {
                write_desc(&memory, 1, DATA, 4, 0, 0);
                add_chain(&memory, 1);
            }
            Ok(Completion::Used(4))
        })
        .unwrap();
    assert!(notify);
    assert_eq!(count, 2);
    assert_eq!(used_idx(&memory), 2);
}

#[test]
fn drain_rejects_indirect_descriptors_when_not_negotiated() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, INDIRECT, 16, INDIRECT_FLAG, 0);
    add_chain(&memory, 0);
    let mut completed = false;
    let result = queues.drain(0, |_| {
        completed = true;
        Ok(Completion::Used(4))
    });
    assert_eq!(result, Err(DeviceError::NeedsReset("indirect descriptor")));
    assert!(!completed);
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn drain_rejects_a_mid_chain_indirect_descriptor() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, NEXT, 1);
    write_desc(&memory, 1, INDIRECT, 16, INDIRECT_FLAG, 0);
    add_chain(&memory, 0);
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("indirect descriptor"))
    );
}

#[test]
fn drain_accepts_indirect_descriptors_when_negotiated() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, true, &memory);
    memory
        .write_obj(Descriptor::new(DATA, 4, 0, 0), GuestAddress(INDIRECT))
        .unwrap();
    write_desc(&memory, 0, INDIRECT, 16, INDIRECT_FLAG, 0);
    add_chain(&memory, 0);
    let notify = queues
        .drain(0, |chain| {
            Ok(Completion::Used(
                chain.map(|descriptor| descriptor.len()).sum(),
            ))
        })
        .unwrap();
    assert!(notify);
    assert_eq!(used_entry(&memory, 0), (0, 4));
}

#[test]
fn drain_maps_invalid_avail_idx_to_needs_reset() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_u16(&memory, GuestAddress(AVAIL + 2), SIZE + 1);
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
}

#[test]
fn drain_propagates_completion_errors() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    let result = queues.drain(0, |_| Err(DeviceError::Fatal("backend")));
    assert_eq!(result, Err(DeviceError::Fatal("backend")));
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn drain_rejects_a_malformed_chain() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, NEXT, 9);
    add_chain(&memory, 0);
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("virtio descriptor"))
    );
}

#[test]
fn drain_rejects_a_chain_cycle() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, NEXT, 0);
    add_chain(&memory, 0);
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("virtio descriptor"))
    );
}

#[test]
fn complete_rejects_an_out_of_range_head() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    assert_eq!(
        queues.complete(0, SIZE, 4),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn drain_leaves_a_deferred_chain_for_later_completion() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);

    let notify = queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    assert!(!notify);
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_avail, 1);
    assert_eq!(state.next_used, 0);
    assert_eq!(used_idx(&memory), 0);

    assert!(queues.complete(0, 0, 4).unwrap());
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_used, 1);
    assert_eq!(used_idx(&memory), 1);
    assert_eq!(used_entry(&memory, 0), (0, 4));
}

#[test]
fn drain_adds_used_entries_in_completion_order_for_a_mixed_batch() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for index in 0..3 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }

    let notify = queues
        .drain(0, |chain| match chain.head_index() {
            0 => Ok(Completion::Used(4)),
            1 => Ok(Completion::Deferred),
            _ => Ok(Completion::Used(6)),
        })
        .unwrap();
    assert!(notify);
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_avail, 3);
    assert_eq!(state.next_used, 2);
    assert_eq!(used_entry(&memory, 0), (0, 4));
    assert_eq!(used_entry(&memory, 1), (2, 6));

    assert!(queues.complete(0, 1, 8).unwrap());
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_used, 3);
    assert_eq!(used_idx(&memory), 3);
    assert_eq!(used_entry(&memory, 2), (1, 8));
}

#[test]
fn a_deferred_chain_does_not_end_the_notification_drain() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);

    let mut calls = 0;
    let notify = queues
        .drain(0, |_| {
            calls += 1;
            if calls == 1 {
                write_desc(&memory, 1, DATA, 4, 0, 0);
                add_chain(&memory, 1);
                Ok(Completion::Deferred)
            } else {
                Ok(Completion::Used(4))
            }
        })
        .unwrap();
    assert!(notify);
    assert_eq!(calls, 2);
    let state = queues.state(0).unwrap();
    assert_eq!(state.next_avail, 2);
    assert_eq!(state.next_used, 1);
    assert_eq!(used_entry(&memory, 0), (1, 4));
}

#[test]
fn drain_rejects_a_deferred_indirect_chain_when_not_negotiated() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, INDIRECT, 16, INDIRECT_FLAG, 0);
    add_chain(&memory, 0);

    let mut processed = false;
    let result = queues.drain(0, |_| {
        processed = true;
        Ok(Completion::Deferred)
    });
    assert_eq!(result, Err(DeviceError::NeedsReset("indirect descriptor")));
    assert!(!processed);
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn event_idx_notification_decisions_apply_to_later_completions() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), true, false, &memory);
    set_used_event(&memory, 0);
    for index in 0..2 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());
    assert!(queues.complete(0, 0, 4).unwrap());
    assert!(!queues.complete(0, 1, 4).unwrap());
}

#[test]
fn event_idx_crossing_notifies_on_the_completion_that_crosses() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), true, false, &memory);
    set_used_event(&memory, 2);
    for index in 0..3 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());
    assert!(!queues.complete(0, 0, 4).unwrap());
    assert!(!queues.complete(0, 1, 4).unwrap());
    assert!(queues.complete(0, 2, 4).unwrap());
}

#[test]
fn drain_resolves_event_idx_once_per_batch() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), true, false, &memory);
    set_used_event(&memory, 1);
    for index in 0..3 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }

    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    assert_eq!(used_idx(&memory), 3);
}

#[test]
fn complete_rejects_a_head_that_was_never_deferred() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);

    assert_eq!(
        queues.complete(0, 0, 4),
        Err(DeviceError::NeedsReset("virtio deferred chain"))
    );
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn complete_rejects_a_second_completion() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);

    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());
    assert!(queues.complete(0, 0, 4).unwrap());
    assert_eq!(
        queues.complete(0, 0, 4),
        Err(DeviceError::NeedsReset("virtio deferred chain"))
    );
    assert_eq!(used_idx(&memory), 1);
}

#[test]
fn complete_rejects_a_completion_on_the_wrong_queue() {
    let memory = memory();
    let mut queues = VirtQueues::prepare(
        vec![ready_queue(), ready_queue_at(DESC2, AVAIL2, USED2)],
        &[SIZE, SIZE],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());

    assert_eq!(
        queues.complete(1, 0, 4),
        Err(DeviceError::NeedsReset("virtio deferred chain"))
    );
    assert_eq!(used_idx_at(&memory, USED2), 0);
    assert_eq!(used_idx(&memory), 0);

    assert!(queues.complete(0, 0, 4).unwrap());
}

#[test]
fn deferred_chains_complete_out_of_order() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for index in 0..3 {
        write_desc(&memory, index, DATA, 4, 0, 0);
        add_chain(&memory, index);
    }
    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());

    assert!(queues.complete(0, 2, 6).unwrap());
    assert!(queues.complete(0, 0, 4).unwrap());
    assert!(queues.complete(0, 1, 5).unwrap());
    assert_eq!(used_entry(&memory, 0), (2, 6));
    assert_eq!(used_entry(&memory, 1), (0, 4));
    assert_eq!(used_entry(&memory, 2), (1, 5));
    assert_eq!(used_idx(&memory), 3);
}

#[test]
fn drain_rejects_a_duplicate_deferred_head() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    add_chain(&memory, 0);

    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Deferred)),
        Err(DeviceError::NeedsReset("virtio deferred chain"))
    );
    assert_eq!(used_idx(&memory), 0);
    assert!(queues.complete(0, 0, 4).unwrap());
    assert_eq!(used_idx(&memory), 1);
}

#[test]
fn dense_multi_queue_indices_are_preserved() {
    let memory = memory();
    let mut queues = VirtQueues::prepare(
        vec![ready_queue(), Queue::new(SIZE).unwrap()],
        &[SIZE, SIZE],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    assert_eq!(queues.len(), 2);
    assert!(queues.is_ready(0));
    assert!(!queues.is_ready(1));
    assert_eq!(queues.max_size(0), Some(SIZE));
    assert_eq!(queues.max_size(1), Some(SIZE));

    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    assert_eq!(used_idx(&memory), 1);
    assert_eq!(used_idx_at(&memory, USED2), 0);
}

#[test]
fn drain_and_complete_reject_an_unknown_queue_index() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    assert_eq!(
        queues.drain(1, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
    assert_eq!(
        queues.complete(1, 0, 4),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
}

#[test]
fn drain_and_complete_reject_a_not_ready_queue() {
    let memory = memory();
    let mut queues = VirtQueues::prepare(
        vec![Queue::new(SIZE).unwrap()],
        &[SIZE],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Used(4))),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
    assert_eq!(
        queues.complete(0, 0, 4),
        Err(DeviceError::NeedsReset("virtio queue"))
    );
    assert_eq!(used_idx(&memory), 0);
}

#[test]
fn queue_errors_name_their_cause() {
    assert_eq!(
        DeviceError::from(QueueError::Invalid),
        DeviceError::NeedsReset("virtio queue state")
    );
    assert_eq!(
        QueueError::Count {
            expected: 2,
            actual: 1
        }
        .to_string(),
        "queue count is 1, expected 2"
    );
    assert_eq!(
        QueueError::MaxSize {
            expected: SIZE,
            actual: 4
        }
        .to_string(),
        "queue maximum size is 4, expected 8"
    );
}

#[test]
fn save_and_restore_roundtrip_preserves_wraparound_and_mixed_queues() {
    for event_idx in [false, true] {
        let memory = memory();
        let mut q0 = ready_queue();
        q0.set_next_avail(u16::MAX);
        q0.set_next_used(u16::MAX - 1);
        let q1 = Queue::new(SIZE).unwrap();

        let queues = VirtQueues::prepare(
            vec![q0, q1],
            &[SIZE, SIZE],
            event_idx,
            false,
            Arc::clone(&memory).into(),
        )
        .unwrap();

        let saved = queues.save().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].next_avail, u16::MAX);
        assert_eq!(saved[0].next_used, u16::MAX - 1);
        assert!(saved[0].ready);
        assert!(!saved[1].ready);

        // Roundtrip through QueueSnapshot + postcard.
        let snapshots: Vec<QueueSnapshot> = saved.iter().copied().map(Into::into).collect();
        let encoded = postcard::to_allocvec(&snapshots).unwrap();
        let decoded: Vec<QueueSnapshot> = postcard::from_bytes(&encoded).unwrap();
        let restored_states: Vec<QueueState> = decoded.into_iter().map(Into::into).collect();
        assert_eq!(restored_states, saved);

        let mut restored = VirtQueues::restore(
            &restored_states,
            &[SIZE, SIZE],
            event_idx,
            false,
            Arc::clone(&memory).into(),
        )
        .unwrap();
        assert_eq!(restored.len(), 2);
        assert!(restored.is_ready(0));
        assert!(!restored.is_ready(1));
        assert_eq!(restored.state(0), Some(saved[0]));
        assert_eq!(restored.state(1), Some(saved[1]));

        // Drain two chains across the u16::MAX -> 0 wraparound boundary.
        write_u16(&memory, GuestAddress(AVAIL + 2), u16::MAX);
        write_u16(&memory, GuestAddress(USED + 2), u16::MAX - 1);
        write_u16(
            &memory,
            GuestAddress(AVAIL + 4 + 2 * u64::from(SIZE)),
            u16::MAX,
        );
        write_desc(&memory, 0, DATA, 4, 0, 0);
        write_desc(&memory, 1, DATA + 16, 8, 0, 0);
        add_chain(&memory, 0);
        add_chain(&memory, 1);

        let notified = restored
            .drain(0, |chain| {
                Ok(Completion::Used(
                    chain.map(|descriptor| descriptor.len()).sum(),
                ))
            })
            .unwrap();
        assert!(notified);
        assert_eq!(used_idx(&memory), 0);
        assert_eq!(used_entry(&memory, (u16::MAX - 1) % SIZE), (0, 4));
        assert_eq!(used_entry(&memory, u16::MAX % SIZE), (1, 8));
        let after = restored.state(0).unwrap();
        assert_eq!(after.next_avail, 1);
        assert_eq!(after.next_used, 0);
    }
}

#[test]
fn restore_preserves_indirect_flag_for_drain() {
    for indirect in [false, true] {
        let memory = memory();
        let queues = prepared(ready_queue(), false, indirect, &memory);
        let saved = queues.save().unwrap();
        let mut restored =
            VirtQueues::restore(&saved, &[SIZE], false, indirect, Arc::clone(&memory).into())
                .unwrap();

        memory
            .write_obj(Descriptor::new(DATA, 4, 0, 0), GuestAddress(INDIRECT))
            .unwrap();
        write_desc(&memory, 0, INDIRECT, 16, INDIRECT_FLAG, 0);
        add_chain(&memory, 0);

        let result = restored.drain(0, |chain| {
            Ok(Completion::Used(
                chain.map(|descriptor| descriptor.len()).sum(),
            ))
        });
        if indirect {
            assert_eq!(result, Ok(true));
            assert_eq!(used_entry(&memory, 0), (0, 4));
        } else {
            assert_eq!(result, Err(DeviceError::NeedsReset("indirect descriptor")));
            assert_eq!(used_idx(&memory), 0);
        }
    }
}

#[test]
fn restored_queues_observe_guest_memory_hotplug_changes() {
    let base = memory();
    let view = crate::memory::GuestMemoryView::from(Arc::clone(&base));
    let queues =
        VirtQueues::prepare(vec![ready_queue()], &[SIZE], false, false, view.clone()).unwrap();
    let saved = queues.save().unwrap();
    let mut restored = VirtQueues::restore(&saved, &[SIZE], false, false, view.clone()).unwrap();

    let grown = Arc::new(base.insert_region(hotplug_region()).unwrap());
    grown.write_slice(b"plug", GuestAddress(HOTPLUG)).unwrap();
    view.lock().unwrap().replace(GuestMemoryMmap::clone(&grown));

    assert_eq!(
        drain_hotplug_read(&mut restored, &base).unwrap(),
        Ok(*b"plug")
    );
    assert_eq!(used_idx(&base), 1);

    let (shrunk, _removed) = grown.remove_region(GuestAddress(HOTPLUG), 0x1000).unwrap();
    view.lock().unwrap().replace(shrunk);

    write_desc(&base, 1, HOTPLUG, 4, 0, 0);
    add_chain(&base, 1);
    let mut read_ok = false;
    let err = restored.drain(0, |chain| {
        let mut bytes = [0; 4];
        if chain
            .memory()
            .read_slice(&mut bytes, GuestAddress(HOTPLUG))
            .is_ok()
        {
            read_ok = true;
            Ok(Completion::Used(0))
        } else {
            Err(DeviceError::NeedsReset("unmapped descriptor"))
        }
    });
    assert!(!read_ok);
    assert_eq!(err, Err(DeviceError::NeedsReset("unmapped descriptor")));
}

#[test]
fn save_rejects_outstanding_deferred_chains() {
    let memory = memory();
    let mut queues = VirtQueues::prepare(
        vec![ready_queue(), ready_queue_at(DESC2, AVAIL2, USED2)],
        &[SIZE, SIZE],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();

    write_desc_at(&memory, DESC2, 0, DATA, 4, 0, 0);
    write_desc_at(&memory, DESC2, 1, DATA, 4, 0, 0);
    add_chain_at(&memory, AVAIL2, 0);
    add_chain_at(&memory, AVAIL2, 1);
    assert!(!queues.drain(1, |_| Ok(Completion::Deferred)).unwrap());

    assert_eq!(
        queues.save().err(),
        Some(SnapshotError::DeferredChains { queue: 1, count: 2 })
    );
}

#[test]
fn save_rewound_records_the_deferred_tail_as_never_taken() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for head in 0..3 {
        write_desc(&memory, head, DATA, 4, 0, 0);
        add_chain(&memory, head);
    }
    assert!(!queues.drain(0, |_| Ok(Completion::Deferred)).unwrap());
    let outstanding = Some(SnapshotError::DeferredChains { queue: 0, count: 3 });
    assert_eq!(queues.save().err(), outstanding);

    let saved = queues.save_rewound(0, &[0, 1, 2]).unwrap();
    assert_eq!(saved[0].next_avail, 0);
    assert_eq!(saved[0].next_used, 0);
    // The live queue keeps its chains and cursor.
    assert_eq!(queues.state(0).unwrap().next_avail, 3);
    assert_eq!(queues.save().err(), outstanding);

    // A delivered frame leaves the remaining chains a valid tail.
    assert!(queues.complete(0, 0, 60).unwrap());
    let saved = queues.save_rewound(0, &[1, 2]).unwrap();
    assert_eq!(saved[0].next_avail, 1);
    assert_eq!(saved[0].next_used, 1);

    // A restored queue re-collects exactly the remaining heads, in order.
    let mut restored =
        VirtQueues::restore(&saved, &[SIZE], false, false, Arc::clone(&memory).into()).unwrap();
    let mut heads = Vec::new();
    restored
        .drain(0, |chain| {
            heads.push(chain.head_index());
            Ok(Completion::Deferred)
        })
        .unwrap();
    assert_eq!(heads, [1, 2]);
    assert_eq!(restored.state(0).unwrap().next_avail, 3);
}

#[test]
fn save_rewound_rejects_a_mixed_batch_and_leaves_the_state_alone() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for head in 0..3 {
        write_desc(&memory, head, DATA, 4, 0, 0);
        add_chain(&memory, head);
    }
    // Head 1 is deferred and head 2 completes after it, so head 1 is not the
    // last consumed entry.
    queues
        .drain(0, |chain| {
            Ok(if chain.head_index() == 1 {
                Completion::Deferred
            } else {
                Completion::Used(4)
            })
        })
        .unwrap();
    let outstanding = Some(SnapshotError::DeferredChains { queue: 0, count: 1 });
    assert_eq!(queues.save_rewound(0, &[1]).err(), outstanding);
    assert_eq!(queues.save().err(), outstanding);
    let state = queues.state(0).unwrap();
    assert_eq!((state.next_avail, state.next_used), (3, 2));

    // New deferred chains are a valid tail again once they are the last
    // consumed entries.
    write_desc(&memory, 3, DATA, 4, 0, 0);
    add_chain(&memory, 3);
    queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    assert_eq!(
        queues.save_rewound(0, &[1, 3]).err(),
        Some(SnapshotError::DeferredChains { queue: 0, count: 2 })
    );
    assert!(queues.complete(0, 1, 4).unwrap());
    let saved = queues.save_rewound(0, &[3]).unwrap();
    assert_eq!(saved[0].next_avail, 3);
    assert_eq!(saved[0].next_used, 3);
}

#[test]
fn save_rewound_rejects_a_tail_broken_by_an_out_of_order_completion() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for head in 0..3 {
        write_desc(&memory, head, DATA, 4, 0, 0);
        add_chain(&memory, head);
    }
    queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    // Completing head 1 first leaves [0, 2] deferred, but only head 2 trails
    // the consumed entries.
    assert!(queues.complete(0, 1, 4).unwrap());
    let outstanding = Some(SnapshotError::DeferredChains { queue: 0, count: 2 });
    assert_eq!(queues.save_rewound(0, &[0, 2]).err(), outstanding);
    assert_eq!(queues.save_rewound(0, &[2]).err(), outstanding);
    assert_eq!(queues.save_rewound(0, &[2, 0]).err(), outstanding);
    assert_eq!(queues.state(0).unwrap().next_avail, 3);

    // Completing head 0 leaves head 2 alone as a valid tail.
    assert!(queues.complete(0, 0, 4).unwrap());
    let saved = queues.save_rewound(0, &[2]).unwrap();
    assert_eq!(saved[0].next_avail, 2);
    assert_eq!(saved[0].next_used, 2);
}

#[test]
fn save_rewound_rejects_a_rejected_or_repeated_chain() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    for head in 0..2 {
        write_desc(&memory, head, DATA, 4, 0, 0);
        add_chain(&memory, head);
    }
    queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    // A guest that publishes a deferred head again makes the ledger refuse
    // the chain; the consumed tail is then unknown.
    add_chain(&memory, 1);
    assert_eq!(
        queues.drain(0, |_| Ok(Completion::Deferred)),
        Err(DeviceError::NeedsReset("virtio deferred chain"))
    );
    assert_eq!(
        queues.save_rewound(0, &[0, 1]).err(),
        Some(SnapshotError::DeferredChains { queue: 0, count: 2 })
    );
}

#[test]
fn save_rewound_rejects_deferred_chains_on_another_queue() {
    let memory = memory();
    let mut queues = VirtQueues::prepare(
        vec![ready_queue(), ready_queue_at(DESC2, AVAIL2, USED2)],
        &[SIZE, SIZE],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    write_desc(&memory, 0, DATA, 4, 0, 0);
    add_chain(&memory, 0);
    write_desc_at(&memory, DESC2, 0, DATA, 4, 0, 0);
    add_chain_at(&memory, AVAIL2, 0);
    queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    queues.drain(1, |_| Ok(Completion::Deferred)).unwrap();

    assert_eq!(
        queues.save_rewound(0, &[0]).err(),
        Some(SnapshotError::DeferredChains { queue: 1, count: 1 })
    );
    assert!(queues.complete(1, 0, 4).unwrap());
    let saved = queues.save_rewound(0, &[0]).unwrap();
    assert_eq!(saved[0].next_avail, 0);
    assert_eq!(saved[1].next_avail, 1);
}

#[test]
fn save_rewound_replays_a_tail_across_a_ring_wrap() {
    let memory = memory();
    let mut queues = prepared(ready_queue(), false, false, &memory);
    // Six completed chains move the cursor to ring index 6; four deferred
    // chains then cross the wrap (ring indices 6, 7, 0, 1).
    for head in 0..6 {
        write_desc(&memory, head, DATA, 4, 0, 0);
        add_chain(&memory, head);
    }
    assert!(queues.drain(0, |_| Ok(Completion::Used(4))).unwrap());
    for head in [6, 7, 0, 1] {
        add_chain(&memory, head);
    }
    queues.drain(0, |_| Ok(Completion::Deferred)).unwrap();
    assert_eq!(queues.state(0).unwrap().next_avail, 10);

    // The cursor is a raw counter; the ring index is its remainder.
    let saved = queues.save_rewound(0, &[6, 7, 0, 1]).unwrap();
    assert_eq!(saved[0].next_avail, 6);
    assert_eq!(saved[0].next_used, 6);
    let mut restored =
        VirtQueues::restore(&saved, &[SIZE], false, false, Arc::clone(&memory).into()).unwrap();
    let mut heads = Vec::new();
    restored
        .drain(0, |chain| {
            heads.push(chain.head_index());
            Ok(Completion::Deferred)
        })
        .unwrap();
    assert_eq!(heads, [6, 7, 0, 1]);
    assert_eq!(restored.state(0).unwrap().next_avail, 10);
}

#[test]
fn restore_rejects_count_max_size_and_event_idx_mismatches() {
    let memory = memory();
    let state = prepared(ready_queue(), false, false, &memory)
        .save()
        .unwrap();

    assert_eq!(
        VirtQueues::restore(&[], &[SIZE], false, false, Arc::clone(&memory).into()).err(),
        Some(SnapshotError::InvalidState("virtio queue count mismatch"))
    );
    assert_eq!(
        VirtQueues::restore(
            &state,
            &[SIZE * 2],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(SnapshotError::InvalidState(
            "virtio queue max_size mismatch"
        ))
    );
    assert_eq!(
        VirtQueues::restore(&state, &[SIZE], true, false, Arc::clone(&memory).into()).err(),
        Some(SnapshotError::InvalidState(
            "virtio queue event_idx mismatch"
        ))
    );
}

#[test]
fn restore_rejects_invalid_queue_state_geometry_and_alignment() {
    let memory = memory();
    let base = prepared(ready_queue(), false, false, &memory)
        .save()
        .unwrap()[0];

    let invalid_cases = [
        QueueState { size: 0, ..base },
        QueueState { size: 6, ..base },
        QueueState {
            size: SIZE * 2,
            ..base
        },
        QueueState {
            desc_table: DESC + 8,
            ..base
        },
        QueueState {
            avail_ring: AVAIL + 1,
            ..base
        },
        QueueState {
            used_ring: USED + 2,
            ..base
        },
    ];

    for bad in invalid_cases {
        assert_eq!(
            VirtQueues::restore(&[bad], &[SIZE], false, false, Arc::clone(&memory).into()).err(),
            Some(SnapshotError::InvalidState("invalid virtio queue state")),
            "expected invalid state for {bad:?}"
        );
    }
}

#[test]
fn restore_rejects_zero_avail_ring_out_of_bounds_memory_and_nonzero_unready() {
    let memory = memory();
    let base = prepared(ready_queue(), false, false, &memory)
        .save()
        .unwrap()[0];

    let zero_avail = QueueState {
        avail_ring: 0,
        ..base
    };
    assert_eq!(
        VirtQueues::restore(
            &[zero_avail],
            &[SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(SnapshotError::InvalidState(
            "virtio queue avail_ring is zero"
        ))
    );

    let oob_used = QueueState {
        used_ring: 0x1_0000,
        ..base
    };
    assert_eq!(
        VirtQueues::restore(
            &[oob_used],
            &[SIZE],
            false,
            false,
            Arc::clone(&memory).into()
        )
        .err(),
        Some(SnapshotError::Memory)
    );

    let unready_base = Queue::new(SIZE).unwrap().state();
    for bad in [
        QueueState {
            next_avail: 1,
            ..unready_base
        },
        QueueState {
            next_used: 1,
            ..unready_base
        },
    ] {
        assert_eq!(
            VirtQueues::restore(&[bad], &[SIZE], false, false, Arc::clone(&memory).into()).err(),
            Some(SnapshotError::InvalidState(
                "unready queue has nonzero ring indices"
            ))
        );
    }
}

/// The reporting device must be able to reject report ranges that overlap the
/// rings themselves, so the snapshot has to cover every ready queue's control
/// areas at their actual sizes, including the event fields.
#[test]
fn control_ranges_use_actual_sizes_include_events_and_skip_unready_slots() {
    let memory = memory();
    let mut small = ready_queue_at(DESC2, AVAIL2, USED2);
    small.try_set_size(4).unwrap();
    let queues = VirtQueues::prepare(
        vec![ready_queue(), Queue::new(SIZE).unwrap(), small],
        &[SIZE; 3],
        false,
        false,
        Arc::clone(&memory).into(),
    )
    .unwrap();
    assert_eq!(
        queues.control_ranges().collect::<Vec<_>>(),
        [
            (GuestAddress(DESC), 16 * SIZE as usize),
            (GuestAddress(AVAIL), 6 + 2 * SIZE as usize),
            (GuestAddress(USED), 6 + 8 * SIZE as usize),
            (GuestAddress(DESC2), 16 * 4),
            (GuestAddress(AVAIL2), 6 + 2 * 4),
            (GuestAddress(USED2), 6 + 8 * 4),
        ]
    );
}

/// Guest address of a region published only after the queues were prepared.
const HOTPLUG: u64 = 0x10_0000;

fn hotplug_region() -> Arc<vm_memory::GuestRegionMmap> {
    Arc::new(vm_memory::GuestRegionMmap::from_range(GuestAddress(HOTPLUG), 0x1000, None).unwrap())
}

/// Drains one chain whose single descriptor reads four bytes at `HOTPLUG`,
/// and returns the callback's read result.
fn drain_hotplug_read(
    queues: &mut VirtQueues,
    memory: &GuestMemoryMmap,
) -> Result<Result<[u8; 4], ()>, DeviceError> {
    write_desc(memory, 0, HOTPLUG, 4, 0, 0);
    add_chain(memory, 0);
    let mut read = Err(());
    queues
        .drain(0, |chain| {
            let mut bytes = [0; 4];
            read = chain
                .memory()
                .read_slice(&mut bytes, GuestAddress(HOTPLUG))
                .map(|()| bytes)
                .map_err(|_| ());
            match read {
                Ok(_) => Ok(Completion::Used(0)),
                Err(()) => Err(DeviceError::NeedsReset("unmapped descriptor")),
            }
        })
        .map(|_| read)
}

#[test]
fn drain_sees_a_region_published_after_prepare() {
    let base = memory();
    let view = crate::memory::GuestMemoryView::from(Arc::clone(&base));
    let mut queues =
        VirtQueues::prepare(vec![ready_queue()], &[SIZE], false, false, view.clone()).unwrap();

    let grown = Arc::new(base.insert_region(hotplug_region()).unwrap());
    grown.write_slice(b"plug", GuestAddress(HOTPLUG)).unwrap();
    view.lock().unwrap().replace(GuestMemoryMmap::clone(&grown));

    assert_eq!(
        drain_hotplug_read(&mut queues, &base).unwrap(),
        Ok(*b"plug")
    );
    assert_eq!(used_idx(&base), 1);
}

#[test]
fn drain_rejects_a_region_removed_after_prepare() {
    let base = memory();
    let grown = Arc::new(base.insert_region(hotplug_region()).unwrap());
    let view = crate::memory::GuestMemoryView::from(Arc::clone(&grown));
    let mut queues =
        VirtQueues::prepare(vec![ready_queue()], &[SIZE], false, false, view.clone()).unwrap();

    let (shrunk, _removed) = grown.remove_region(GuestAddress(HOTPLUG), 0x1000).unwrap();
    view.lock().unwrap().replace(shrunk);

    assert_eq!(
        drain_hotplug_read(&mut queues, &base),
        Err(DeviceError::NeedsReset("unmapped descriptor"))
    );
    assert_eq!(used_idx(&base), 0);
}
