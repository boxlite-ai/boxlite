// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

//! The CMOS RTC on a clock the test moves: calendar encoding, the registers,
//! the time-setting sequences Linux uses, and the alarm on its line. The 1999
//! and 2000 vectors are crosvm's (`devices/src/cmos.rs`); the others come
//! from Python's datetime.

use std::{
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};

use super::{
    AlarmFields, Armed, CmosRtc, CmosSnapshot, SECONDS_PER_DAY, SNAPSHOT_FORMAT, SNAPSHOT_VERSION,
};
use crate::{
    bus::{BusDevice, DeviceSnapshot, SnapshotSupport, UNCLAIMED_READ},
    error::{Error, Result},
    events::EventLoop,
    irq::{IrqChip, IrqLine},
};

const NANOS: i64 = 1_000_000_000;

/// The indexes of seconds, minutes, hours, weekday, day, month, year and century.
const TIME: [u8; 8] = [0x00, 0x02, 0x04, 0x06, 0x07, 0x08, 0x09, 0x32];

/// Passes every level the RTC sets on its line to the test.
struct Lines(Sender<(u32, bool)>);

impl IrqChip for Lines {
    fn set_line(&self, line: u32, level: bool) -> Result<()> {
        // A test that stopped listening no longer cares.
        let _ = self.0.send((line, level));
        Ok(())
    }
}

/// An RTC on a clock that starts at `seconds` past the epoch, and the levels
/// it sets on line 8. The alarm state owns the only sender.
fn rtc_with_line(seconds: i64) -> (CmosRtc, Arc<AtomicI64>, Receiver<(u32, bool)>) {
    let clock = Arc::new(AtomicI64::new(seconds * NANOS));
    let now = Arc::clone(&clock);
    let (levels, changes) = mpsc::channel();
    let line = IrqLine::new(Arc::new(Lines(levels)), 8);
    let events = EventLoop::new().unwrap();
    let rtc = CmosRtc::new(
        Box::new(move || now.load(Ordering::SeqCst)),
        line,
        events.sender(),
    );
    (rtc, clock, changes)
}

/// An RTC on a clock that starts at `seconds` past the epoch.
fn rtc_at(seconds: i64) -> (CmosRtc, Arc<AtomicI64>) {
    let (rtc, clock, _) = rtc_with_line(seconds);
    (rtc, clock)
}

fn advance(clock: &AtomicI64, nanos: i64) {
    clock.fetch_add(nanos, Ordering::SeqCst);
}

fn read(rtc: &mut CmosRtc, index: u8) -> u8 {
    rtc.write(0, &[index]);
    let mut value = [0];
    rtc.read(1, &mut value);
    value[0]
}

fn write(rtc: &mut CmosRtc, index: u8, value: u8) {
    rtc.write(0, &[index]);
    rtc.write(1, &[value]);
}

fn time(rtc: &mut CmosRtc) -> [u8; 8] {
    TIME.map(|index| read(rtc, index))
}

/// The fields Linux writes, in its order: year, month, day, hours, minutes,
/// seconds (`mc146818_set_time`).
type Fields = [u8; 6];

fn write_fields(rtc: &mut CmosRtc, fields: Fields) {
    for (index, value) in [0x09, 0x08, 0x07, 0x04, 0x02, 0x00].into_iter().zip(fields) {
        write(rtc, index, value);
    }
}

/// Linux on Intel: SET, then a divider reset, the fields, register B
/// restored, then register A restored.
fn set_time_intel(rtc: &mut CmosRtc, fields: Fields) {
    let (b, a) = (read(rtc, 0x0b), read(rtc, 0x0a));
    write(rtc, 0x0b, b | 0x80);
    write(rtc, 0x0a, a | 0x70);
    write_fields(rtc, fields);
    write(rtc, 0x0b, b);
    write(rtc, 0x0a, a);
}

/// Linux on AMD: SET, then the bank-select bit cleared instead of a divider
/// reset, the fields, register B restored, then register A restored.
fn set_time_amd(rtc: &mut CmosRtc, fields: Fields) {
    let (b, a) = (read(rtc, 0x0b), read(rtc, 0x0a));
    write(rtc, 0x0b, b | 0x80);
    write(rtc, 0x0a, a & !0x10);
    write_fields(rtc, fields);
    write(rtc, 0x0b, b);
    write(rtc, 0x0a, a);
}

#[test]
fn reads_the_crosvm_vectors_in_bcd() {
    let (mut rtc, _) = rtc_at(946_684_799);
    assert_eq!(
        time(&mut rtc),
        [0x59, 0x59, 0x23, 0x06, 0x31, 0x12, 0x99, 0x19]
    );
    let (mut rtc, _) = rtc_at(946_684_800);
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x07, 0x01, 0x01, 0x00, 0x20]
    );
}

#[test]
fn follows_the_gregorian_leap_rules_and_times_before_the_epoch() {
    for (seconds, expected) in [
        // 2000-02-29, a Tuesday: 2000 is a leap year.
        (
            951_782_400,
            [0x00, 0x00, 0x00, 0x03, 0x29, 0x02, 0x00, 0x20],
        ),
        // 2100-02-28 23:59:59, a Sunday, then 2100-03-01: 2100 is not.
        (
            4_107_542_399,
            [0x59, 0x59, 0x23, 0x01, 0x28, 0x02, 0x00, 0x21],
        ),
        (
            4_107_542_400,
            [0x00, 0x00, 0x00, 0x02, 0x01, 0x03, 0x00, 0x21],
        ),
        // 1969-12-31 23:59:59, a Wednesday.
        (-1, [0x59, 0x59, 0x23, 0x04, 0x31, 0x12, 0x69, 0x19]),
    ] {
        let (mut rtc, _) = rtc_at(seconds);
        assert_eq!(time(&mut rtc), expected, "at {seconds}");
    }
}

#[test]
fn rolls_over_into_the_next_day() {
    // 2026-01-02 23:59:59, a Friday.
    let (mut rtc, clock) = rtc_at(1_767_398_399);
    assert_eq!(
        time(&mut rtc),
        [0x59, 0x59, 0x23, 0x06, 0x02, 0x01, 0x26, 0x20]
    );
    advance(&clock, NANOS);
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x07, 0x03, 0x01, 0x26, 0x20]
    );
}

#[test]
fn binary_mode_reads_and_sets_plain_numbers() {
    let (mut rtc, _) = rtc_at(946_684_799);
    write(&mut rtc, 0x0b, 0x06);
    assert_eq!(time(&mut rtc), [59, 59, 23, 6, 31, 12, 99, 19]);

    // 2030-05-06 07:08:09, a Monday, written in binary.
    set_time_intel(&mut rtc, [30, 5, 6, 7, 8, 9]);
    assert_eq!(time(&mut rtc), [9, 8, 7, 2, 6, 5, 30, 20]);
}

#[test]
fn status_registers_keep_their_fixed_bits() {
    let status = |rtc: &mut CmosRtc| [0x0a, 0x0b, 0x0c, 0x0d].map(|index| read(rtc, index));
    let (mut rtc, _) = rtc_at(0);
    assert_eq!(status(&mut rtc), [0x26, 0x02, 0x00, 0x80]);

    write(&mut rtc, 0x0a, 0xa6); // UIP is read-only
    write(&mut rtc, 0x0b, 0x00); // 12-hour mode is not modelled
    write(&mut rtc, 0x0c, 0xff);
    write(&mut rtc, 0x0d, 0x00);

    assert_eq!(status(&mut rtc), [0x26, 0x02, 0x00, 0x80]);
}

#[test]
fn a_time_set_the_linux_way_ticks_half_a_second_after_release() {
    let sequences: [fn(&mut CmosRtc, Fields); 2] = [set_time_intel, set_time_amd];
    for set_time in sequences {
        let (mut rtc, clock) = rtc_at(1_767_323_045);
        // 2030-05-06 07:08:09, a Monday.
        set_time(&mut rtc, [0x30, 0x05, 0x06, 0x07, 0x08, 0x09]);
        assert_eq!(
            time(&mut rtc),
            [0x09, 0x08, 0x07, 0x02, 0x06, 0x05, 0x30, 0x20]
        );

        advance(&clock, NANOS / 2 - 1_000_000);
        assert_eq!(read(&mut rtc, 0x00), 0x09, "1 ms before the next second");
        advance(&clock, 2_000_000);
        assert_eq!(read(&mut rtc, 0x00), 0x10, "1 ms into the next second");
    }
}

#[test]
fn the_registers_hold_still_while_set_is_on() {
    let (mut rtc, clock) = rtc_at(946_684_799);
    write(&mut rtc, 0x0b, 0x82);
    advance(&clock, 5 * NANOS);
    assert_eq!(
        time(&mut rtc),
        [0x59, 0x59, 0x23, 0x06, 0x31, 0x12, 0x99, 0x19]
    );

    write(&mut rtc, 0x0b, 0x02);
    assert_eq!(read(&mut rtc, 0x00), 0x59, "the held time resumes");
    advance(&clock, NANOS / 2);
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x07, 0x01, 0x01, 0x00, 0x20]
    );
}

#[test]
fn a_write_while_running_takes_effect_at_once_within_the_same_second() {
    let (mut rtc, clock) = rtc_at(946_684_799);
    advance(&clock, NANOS * 3 / 4);

    write(&mut rtc, 0x02, 0x30);
    assert_eq!(time(&mut rtc)[..3], [0x59, 0x30, 0x23]);
    advance(&clock, NANOS / 4);
    assert_eq!(time(&mut rtc)[..3], [0x00, 0x31, 0x23]);
}

#[test]
fn an_impossible_time_leaves_the_clock_alone() {
    let (mut rtc, clock) = rtc_at(946_684_799);
    write(&mut rtc, 0x0b, 0x82);
    write(&mut rtc, 0x00, 0x60); // second 60
    write(&mut rtc, 0x0b, 0x02);
    advance(&clock, NANOS);
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x07, 0x01, 0x01, 0x00, 0x20]
    );

    write(&mut rtc, 0x02, 0x7a); // not BCD
    assert_eq!(read(&mut rtc, 0x02), 0x00);
}

#[test]
fn two_digit_years_pivot_at_70_unless_the_guest_writes_the_century() {
    let (mut rtc, _) = rtc_at(0);
    set_time_intel(&mut rtc, [0x69, 0x01, 0x01, 0x00, 0x00, 0x00]);
    assert_eq!([read(&mut rtc, 0x09), read(&mut rtc, 0x32)], [0x69, 0x20]);
    set_time_intel(&mut rtc, [0x70, 0x01, 0x01, 0x00, 0x00, 0x00]);
    assert_eq!([read(&mut rtc, 0x09), read(&mut rtc, 0x32)], [0x70, 0x19]);

    write(&mut rtc, 0x0b, 0x82);
    write(&mut rtc, 0x32, 0x21);
    write(&mut rtc, 0x09, 0x05);
    write(&mut rtc, 0x0b, 0x02);
    // 2105-01-01, a Thursday.
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x05, 0x01, 0x01, 0x05, 0x21]
    );
}

#[test]
fn a_day_past_the_month_end_runs_into_the_next_month() {
    let (mut rtc, _) = rtc_at(0);
    set_time_amd(&mut rtc, [0x01, 0x02, 0x31, 0x00, 0x00, 0x00]);
    // 2001-02-31 is 2001-03-03, a Saturday.
    assert_eq!(
        time(&mut rtc),
        [0x00, 0x00, 0x00, 0x07, 0x03, 0x03, 0x01, 0x20]
    );
}

#[test]
fn other_bytes_are_ram_and_odd_accesses_are_unclaimed() {
    let (mut rtc, _) = rtc_at(0);
    write(&mut rtc, 0x0e, 0xab);
    write(&mut rtc, 0x7f, 0xcd);
    write(&mut rtc, 0x01, 0x30); // the alarm seconds are plain storage
    assert_eq!(
        [0x0e, 0x7f, 0x01].map(|index| read(&mut rtc, index)),
        [0xab, 0xcd, 0x30]
    );
    // Bit 7 of the index masks NMI on a PC and selects nothing.
    assert_eq!(read(&mut rtc, 0x8e), 0xab);

    let mut index_port = [0];
    rtc.read(0, &mut index_port);
    let mut wide = [0; 2];
    rtc.read(1, &mut wide);
    rtc.write(1, &[0x11, 0x22]);

    assert_eq!(index_port, [UNCLAIMED_READ]);
    assert_eq!(wide, [UNCLAIMED_READ; 2]);
    assert_eq!(read(&mut rtc, 0x0e), 0xab, "a wide write changes nothing");
}

#[test]
fn the_next_alarm_match_honours_wildcards_and_wraps_the_day() {
    let at = |hour: i64, minute: i64, second: i64| hour * 3600 + minute * 60 + second;
    let alarm = |second, minute, hour| AlarmFields {
        second,
        minute,
        hour,
    };
    // Midnight from 23:59:59 is one second ahead, across the day.
    let midnight = alarm(Some(0), Some(0), Some(0));
    assert_eq!(midnight.seconds_to_next_match(at(23, 59, 59)), 1);
    // Every field "don't care": every second.
    assert_eq!(
        alarm(None, None, None).seconds_to_next_match(at(12, 0, 0)),
        1
    );
    // Second 30 of any minute, from 12:00:45.
    let second_30 = alarm(Some(30), None, None);
    assert_eq!(second_30.seconds_to_next_match(at(12, 0, 45)), 45);
    // Any second of 13:00: next second while in it, the next day after it.
    let at_13_00 = alarm(None, Some(0), Some(13));
    assert_eq!(at_13_00.seconds_to_next_match(at(13, 0, 30)), 1);
    assert_eq!(at_13_00.seconds_to_next_match(at(13, 0, 59)), 86_341);
    // An alarm on the current second alone is a day away.
    let now = alarm(Some(5), Some(4), Some(3));
    assert_eq!(now.seconds_to_next_match(at(3, 4, 5)), 86_400);
}

#[test]
fn an_alarm_raises_line_8_and_reports_itself_once_in_register_c() {
    // 1999-12-31 23:59:59, with the alarm at 00:00:00, a second ahead.
    let (mut rtc, clock, changes) = rtc_with_line(946_684_799);
    for index in [0x01, 0x03, 0x05] {
        write(&mut rtc, index, 0x00);
    }
    write(&mut rtc, 0x0b, 0x22); // AIE, 24-hour mode
    advance(&clock, NANOS);

    let wait = Duration::from_secs(5);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(read(&mut rtc, 0x0c), 0xa0, "IRQF and AF");
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    assert_eq!(read(&mut rtc, 0x0c), 0x00, "reading register C clears it");
}

#[test]
fn clearing_aie_preserves_af_without_another_edge() {
    // Half a second into 00:00:00, with every alarm field "don't care".
    let (mut rtc, clock, changes) = rtc_with_line(0);
    advance(&clock, NANOS / 2);
    for index in [0x01, 0x03, 0x05] {
        write(&mut rtc, index, 0xff);
    }
    write(&mut rtc, 0x0b, 0x22);
    advance(&clock, NANOS / 2);
    let wait = Duration::from_secs(5);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));

    write(&mut rtc, 0x0b, 0x02);
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    advance(&clock, NANOS);
    // Further matches coalesce while AF remains unacknowledged.
    assert_eq!(
        changes.recv_timeout(Duration::from_millis(1500)),
        Err(RecvTimeoutError::Timeout)
    );
    assert_eq!(
        read(&mut rtc, 0x0c),
        0x20,
        "AF without IRQF once AIE is off"
    );
}

/// Schedule a disabled wildcard match 100 ms from now through the guest ports.
fn disabled_alarm() -> (CmosRtc, Arc<AtomicI64>, Receiver<(u32, bool)>) {
    let (mut rtc, clock, changes) = rtc_with_line(0);
    advance(&clock, NANOS - 100_000_000);
    for index in [0x01, 0x03, 0x05] {
        write(&mut rtc, index, 0xff);
    }
    (rtc, clock, changes)
}

#[test]
fn a_disabled_alarm_latches_af_without_irqf_or_an_edge() {
    let (mut rtc, clock, changes) = disabled_alarm();
    advance(&clock, 100_000_000);
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(read(&mut rtc, 0x0c), 0x20, "a disabled match must latch AF");
}

#[test]
fn enabling_aie_delivers_a_match_that_occurred_while_disabled() {
    let (mut rtc, clock, changes) = rtc_with_line(86_399);
    advance(&clock, NANOS);
    write(&mut rtc, 0x0b, 0x22);
    assert_eq!(
        changes.recv_timeout(Duration::from_millis(50)),
        Ok((8, true)),
        "pending AF must deliver before the next scheduled match"
    );
    assert_eq!(read(&mut rtc, 0x0c), 0xa0);
    assert_eq!(changes.recv_timeout(Duration::from_secs(5)), Ok((8, false)));
}

#[test]
fn reading_c_rearms_disabled_matches_after_coalescing() {
    let (mut rtc, clock, changes) = disabled_alarm();
    advance(&clock, 100_000_000);
    write(&mut rtc, 0x0b, 0x22);
    let wait = Duration::from_secs(5);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));
    write(&mut rtc, 0x0b, 0x02);
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    advance(&clock, NANOS);
    assert_eq!(read(&mut rtc, 0x0c), 0x20);
    assert_eq!(read(&mut rtc, 0x0c), 0, "C clears AF immediately");
    advance(&clock, NANOS);
    assert_eq!(
        read(&mut rtc, 0x0c),
        0x20,
        "the next disabled match relatches AF"
    );
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[test]
fn reading_c_settles_an_overdue_unprocessed_match() {
    let (mut rtc, clock, changes) = rtc_with_line(0);
    write(&mut rtc, 0x01, 1); // A daily alarm at 00:00:01.
    write(&mut rtc, 0x0b, 0x22);
    // Hold the worker before its first match, without changing the schedule
    // produced by the guest register writes.
    rtc.alarm.state().stopping = true;
    rtc.alarm.changed.notify_one();
    rtc.worker.take().unwrap().join().unwrap();
    rtc.alarm.state().stopping = false;
    advance(&clock, 2 * NANOS);
    assert_eq!(read(&mut rtc, 0x0c), 0xa0);
    assert_eq!(read(&mut rtc, 0x0c), 0);
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[test]
fn stopped_clocks_do_not_schedule_disabled_matches() {
    for (register, value) in [(0x0b, 0x82), (0x0a, 0x76)] {
        let (mut rtc, clock, changes) = rtc_with_line(0);
        advance(&clock, NANOS - 100_000_000);
        for index in [0x01, 0x03, 0x05] {
            write(&mut rtc, index, 0xff);
        }
        assert!(rtc.alarm.state().armed.is_some());
        write(&mut rtc, register, value);
        assert!(rtc.alarm.state().armed.is_none());
        advance(&clock, NANOS);
        assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(read(&mut rtc, 0x0c), 0);
        assert!(rtc.alarm.state().armed.is_none());
    }
}

#[test]
fn a_late_worker_coalesces_missed_matches_into_one() {
    let (mut rtc, clock, changes) = disabled_alarm();
    write(&mut rtc, 0x0b, 0x22);
    advance(&clock, 3 * NANOS);
    let wait = Duration::from_secs(5);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));
    assert_eq!(read(&mut rtc, 0x0c), 0xa0);
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    assert_eq!(read(&mut rtc, 0x0c), 0);
    advance(&clock, 100_000_000);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));
}

#[test]
fn dropping_the_rtc_stops_and_joins_its_alarm_worker() {
    // At 00:00:00 the zeroed alarm registers match only now: a day away.
    let (mut rtc, _, changes) = rtc_with_line(0);
    write(&mut rtc, 0x0b, 0x22);

    drop(rtc);
    // A worker still holding the alarm state keeps the line's sender open.
    assert_eq!(
        changes.recv_timeout(Duration::from_secs(5)),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn enabling_aie_delivers_an_unacknowledged_alarm() {
    let (mut rtc, clock, changes) = rtc_with_line(0);
    write(&mut rtc, 0x01, 1);
    write(&mut rtc, 0x0b, 0x22);
    advance(&clock, NANOS);
    let wait = Duration::from_secs(5);
    assert_eq!(changes.recv_timeout(wait), Ok((8, true)));
    write(&mut rtc, 0x0b, 0x02);
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    write(&mut rtc, 0x0b, 0x22);
    assert_eq!(
        changes.recv_timeout(Duration::from_millis(250)),
        Ok((8, true))
    );
    assert_eq!(read(&mut rtc, 0x0c), 0xa0);
    assert_eq!(changes.recv_timeout(wait), Ok((8, false)));
    assert_eq!(read(&mut rtc, 0x0c), 0);
}

#[test]
fn amd_set_only_write_changes_january_31_to_february_28() {
    let (mut rtc, clock) = rtc_at(1_769_860_799); // 2026-01-31 23:59:59 UTC
    set_time_amd(&mut rtc, [0x26, 0x02, 0x28, 0x12, 0x34, 0x56]);
    assert_eq!(
        &time(&mut rtc)[..7],
        &[0x56, 0x34, 0x12, 0x07, 0x28, 0x02, 0x26]
    );
    advance(&clock, NANOS / 2);
    assert_eq!(read(&mut rtc, 0x00), 0x57);
}

#[test]
fn a_failed_alarm_irq_stops_the_vm_and_the_worker() {
    struct BrokenLine(std::sync::atomic::AtomicUsize);
    impl IrqChip for BrokenLine {
        fn set_line(&self, line: u32, level: bool) -> Result<()> {
            assert_eq!((line, level), (8, true));
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(crate::error::Error::Hypervisor(
                boxlite_hypervisor::Error::SetIrqLine {
                    line,
                    source: std::io::Error::from_raw_os_error(5),
                },
            ))
        }
    }
    let chip = Arc::new(BrokenLine(std::sync::atomic::AtomicUsize::new(0)));
    let mut events = EventLoop::new().unwrap();
    let sender = events.sender();
    let clock = Arc::new(AtomicI64::new(NANOS - 1));
    let now = Arc::clone(&clock);
    let mut rtc = CmosRtc::new(
        Box::new(move || now.load(Ordering::SeqCst)),
        IrqLine::new(chip.clone(), 8),
        sender.clone(),
    );
    for index in [0x01, 0x03, 0x05] {
        write(&mut rtc, index, 0xff);
    }
    write(&mut rtc, 0x0b, 0x22);
    advance(&clock, 1);
    let event = events.wait(Some(Duration::from_secs(5))).unwrap();
    let Some(crate::events::Event::DeviceFailed(crate::error::Error::Hypervisor(
        boxlite_hypervisor::Error::SetIrqLine { line, source },
    ))) = event
    else {
        panic!("unexpected event: {event:?}");
    };
    assert_eq!(line, 8);
    assert_eq!(source.raw_os_error(), Some(5));
    assert!(sender.is_stopping());
    rtc.worker.take().unwrap().join().unwrap();
    assert_eq!(chip.0.load(Ordering::SeqCst), 1);
    assert!(events.wait(Some(Duration::ZERO)).unwrap().is_none());
}

#[test]
fn snapshot_round_trips_selected_nvram_offset_and_alarm_state() {
    let (mut rtc, _) = rtc_at(946_684_799);
    assert_eq!(rtc.snapshot_support(), SnapshotSupport::Stopped);

    set_time_intel(&mut rtc, [0x30, 0x05, 0x06, 0x07, 0x08, 0x09]);
    write(&mut rtc, 0x20, 0xde);
    write(&mut rtc, 0x01, 0x15);
    rtc.write(0, &[0x20]); // leave selected = 0x20

    let snap = rtc.save_state().unwrap();
    let expected_offset = rtc.alarm.state().offset_from_clock;
    let expected_armed = rtc
        .alarm
        .state()
        .armed
        .as_ref()
        .map(|a| (a.target_second, a.observed_second));

    let (mut restored, _) = rtc_at(946_684_799);
    restored.restore_state(snap).unwrap();

    // Immediate data-port read uses restored `selected` (0x20).
    let mut nvram = [0u8];
    restored.read(1, &mut nvram);
    assert_eq!(nvram[0], 0xde);
    assert_eq!(
        time(&mut restored),
        [0x09, 0x08, 0x07, 0x02, 0x06, 0x05, 0x30, 0x20]
    );
    assert_eq!(read(&mut restored, 0x01), 0x15);
    assert_eq!(restored.alarm.state().offset_from_clock, expected_offset);
    let restored_armed = restored
        .alarm
        .state()
        .armed
        .as_ref()
        .map(|a| (a.target_second, a.observed_second));
    assert_eq!(restored_armed, expected_armed);

    // Stopped clock (SET_MODE) saves and restores with armed = None.
    write(&mut restored, 0x0b, 0x82);
    assert!(restored.alarm.state().armed.is_none());
    let stopped_snap = restored.save_state().unwrap();
    let (mut restored_stopped, _) = rtc_at(0);
    restored_stopped.restore_state(stopped_snap).unwrap();
    assert!(restored_stopped.alarm.state().armed.is_none());
    assert_eq!(read(&mut restored_stopped, 0x0b), 0x82);
}

#[test]
fn pause_blocks_alarm_worker_until_resume() {
    let (mut rtc, clock, changes) = rtc_with_line(0);
    write(&mut rtc, 0x01, 1); // alarm at 00:00:01
    write(&mut rtc, 0x0b, 0x22); // AIE + 24h
    assert!(rtc.worker.is_some());

    rtc.pause().unwrap();
    advance(&clock, 2 * NANOS);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(!rtc.alarm.state().matched);

    rtc.resume().unwrap();
    assert_eq!(changes.recv_timeout(Duration::from_secs(5)), Ok((8, true)));
    assert!(rtc.alarm.state().matched);
}

#[test]
fn cold_restore_with_matched_aie_synchronizes_irq_level_without_host_call() {
    let (mut src, clock, src_changes) = rtc_with_line(946_684_799);
    for index in [0x01, 0x03, 0x05] {
        write(&mut src, index, 0x00);
    }
    write(&mut src, 0x0b, 0x22);
    advance(&clock, NANOS);
    assert_eq!(
        src_changes.recv_timeout(Duration::from_secs(5)),
        Ok((8, true))
    );
    src.pause().unwrap();
    let snap = src.save_state().unwrap();

    // Cold restore into a fresh RTC: zero host set_line calls and no worker spawned.
    let (mut dst, _, dst_changes) = rtc_with_line(946_684_800);
    dst.restore_state(snap).unwrap();
    assert_eq!(dst_changes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(dst.worker.is_none());

    // Guest reading STATUS_C sees IRQF|AF and actually lowers GSI 8 on the host.
    assert_eq!(read(&mut dst, 0x0c), 0xa0);
    assert_eq!(
        dst_changes.recv_timeout(Duration::from_secs(5)),
        Ok((8, false))
    );

    // Resuming starts the worker when an alarm is armed.
    dst.resume().unwrap();
    assert!(dst.worker.is_some());
}

#[test]
fn restore_rejects_invalid_snapshots_with_zero_side_effects() {
    let (mut rtc, _, changes) = rtc_with_line(0);
    write(&mut rtc, 0x22, 0xab);
    rtc.write(0, &[0x22]);
    let valid = rtc.save_state().unwrap();
    let (mut base_snap, _) = postcard::take_from_bytes::<CmosSnapshot>(&valid.payload).unwrap();
    base_snap.selected = 0x33;
    base_snap.registers[1][2] = 0xcd;

    let encode = |snap: &CmosSnapshot| DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(snap).unwrap(),
    };

    let mut bad_format = valid.clone();
    bad_format.format = u32::from_le_bytes(*b"BAD!");
    assert!(matches!(
        rtc.restore_state(bad_format),
        Err(Error::Snapshot(_))
    ));

    let mut bad_version = valid.clone();
    bad_version.version = 2;
    assert!(matches!(
        rtc.restore_state(bad_version),
        Err(Error::Snapshot(_))
    ));

    let mut oversized = valid.clone();
    oversized.payload = vec![0u8; 257];
    assert!(matches!(
        rtc.restore_state(oversized),
        Err(Error::Snapshot(_))
    ));

    let mut trailing = valid;
    trailing.payload.push(0xff);
    assert!(matches!(
        rtc.restore_state(trailing),
        Err(Error::Snapshot(_))
    ));

    let mut bad_selected = base_snap.clone();
    bad_selected.selected = 128;
    assert!(matches!(
        rtc.restore_state(encode(&bad_selected)),
        Err(Error::Snapshot(_))
    ));

    let mut uip_set = base_snap.clone();
    uip_set.registers[0][0x0a] |= 0x80;
    assert!(matches!(
        rtc.restore_state(encode(&uip_set)),
        Err(Error::Snapshot(_))
    ));

    let mut no_24h = base_snap.clone();
    no_24h.registers[0][0x0b] &= !0x02;
    assert!(matches!(
        rtc.restore_state(encode(&no_24h)),
        Err(Error::Snapshot(_))
    ));

    let mut bad_status_d = base_snap.clone();
    bad_status_d.registers[0][0x0d] = 0x00;
    assert!(matches!(
        rtc.restore_state(encode(&bad_status_d)),
        Err(Error::Snapshot(_))
    ));

    let mut half_armed = base_snap.clone();
    half_armed.armed_observed_second = None;
    assert!(matches!(
        rtc.restore_state(encode(&half_armed)),
        Err(Error::Snapshot(_))
    ));

    let mut armed_when_stopped = base_snap.clone();
    armed_when_stopped.registers[0][0x0b] |= 0x80;
    assert!(matches!(
        rtc.restore_state(encode(&armed_when_stopped)),
        Err(Error::Snapshot(_))
    ));

    let mut unarmed_when_running = base_snap;
    unarmed_when_running.armed_target_second = None;
    unarmed_when_running.armed_observed_second = None;
    assert!(matches!(
        rtc.restore_state(encode(&unarmed_when_running)),
        Err(Error::Snapshot(_))
    ));

    // Zero side effects: selected is still 0x22, NVRAM 0x22 is still 0xab, no IRQ calls.
    let mut val = [0u8];
    rtc.read(1, &mut val);
    assert_eq!(val[0], 0xab);
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[test]
fn restore_rejects_out_of_bounds_or_inconsistent_armed_seconds() {
    let (mut rtc, _, changes) = rtc_with_line(0);
    write(&mut rtc, 0x22, 0xab);
    rtc.write(0, &[0x22]);
    let valid = rtc.save_state().unwrap();
    let (base_snap, _) = postcard::take_from_bytes::<CmosSnapshot>(&valid.payload).unwrap();
    let encode = |snap: &CmosSnapshot| DeviceSnapshot {
        format: SNAPSHOT_FORMAT,
        version: SNAPSHOT_VERSION,
        payload: postcard::to_allocvec(snap).unwrap(),
    };

    let min_guest_second = i64::MIN.div_euclid(NANOS);
    let max_guest_second = i64::MAX.div_euclid(NANOS);
    let cases: &[(&str, i64, i64, bool)] = &[
        ("extreme overflow pair", i64::MAX, i64::MIN, false),
        ("observed below guest range", 1, min_guest_second - 1, false),
        (
            "observed above guest range",
            max_guest_second + 2,
            max_guest_second + 1,
            false,
        ),
        (
            "target below guest range",
            min_guest_second,
            min_guest_second,
            true,
        ),
        (
            "target above max armed range",
            max_guest_second + SECONDS_PER_DAY + 1,
            max_guest_second,
            false,
        ),
        (
            "target more than one day ahead",
            SECONDS_PER_DAY + 1,
            0,
            false,
        ),
        ("unmatched target equal to observed", 100, 100, false),
        ("unmatched target behind observed", 99, 100, false),
    ];

    for &(label, target, observed, matched) in cases {
        let mut bad = base_snap.clone();
        bad.offset_from_clock = i64::MIN;
        bad.matched = matched;
        bad.armed_target_second = Some(target);
        bad.armed_observed_second = Some(observed);
        assert!(
            matches!(rtc.restore_state(encode(&bad)), Err(Error::Snapshot(_))),
            "expected restore_state to reject {label}"
        );
    }

    // Zero side effects from rejected snapshots.
    let mut val = [0u8];
    rtc.read(1, &mut val);
    assert_eq!(val[0], 0xab);
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));

    // Matched snapshots may have observed >= target (already fired) or
    // 1 <= target - observed <= SECONDS_PER_DAY (rescheduled while AF latched).
    let mut matched_past = base_snap.clone();
    matched_past.matched = true;
    matched_past.armed_target_second = Some(100);
    matched_past.armed_observed_second = Some(150);
    rtc.restore_state(encode(&matched_past)).unwrap();

    let mut matched_rescheduled = base_snap;
    matched_rescheduled.matched = true;
    matched_rescheduled.armed_target_second = Some(200);
    matched_rescheduled.armed_observed_second = Some(150);
    rtc.restore_state(encode(&matched_rescheduled)).unwrap();
}

#[test]
fn armed_after_saturates_near_i64_max() {
    let fields = AlarmFields {
        second: Some(0),
        minute: Some(0),
        hour: Some(0),
    };
    let armed = Armed::after(fields, i64::MAX);
    assert_eq!(armed.target_second, i64::MAX);
    assert_eq!(armed.observed_second, i64::MAX);
}

#[test]
fn alarm_worker_does_not_panic_on_extreme_target_and_offset() {
    let fields = AlarmFields {
        second: Some(0),
        minute: Some(0),
        hour: Some(0),
    };
    let (mut rtc, _, _) = rtc_with_line(0);
    rtc.pause().unwrap();
    {
        let mut state = rtc.alarm.state();
        state.offset_from_clock = i64::MIN;
        state.matched = false;
        state.armed = Some(Armed {
            target_second: i64::MAX,
            observed_second: i64::MIN,
            fields,
        });
    }
    rtc.resume().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    rtc.alarm.state().stopping = true;
    rtc.alarm.changed.notify_all();
    let worker = rtc.worker.take().expect("alarm worker started on resume");
    worker
        .join()
        .expect("cmos-alarm thread must not panic on extreme target/offset values");
}
