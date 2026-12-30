//! Guest memory pressure wakeups from the eBPF ring buffer.

use boxlite_shared::memory_growth::MemoryObservation;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MemoryPressureEvent {
    High,
    Low,
}

#[cfg(feature = "ebpf-memory-pressure")]
mod enabled {
    use super::{MemoryObservation, MemoryPressureEvent};
    use aya::maps::{Array, RingBuf};
    use aya::programs::TracePoint;
    use aya::Ebpf;
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::Mutex;
    use tokio::io::unix::AsyncFd;
    use tokio::sync::{mpsc, watch};
    use tracing::{debug, info, warn};

    // Match the BPF map value layout without relying on compiler padding.
    const STATE_BYTES: usize = 32;
    const BPF_OBJECT: &[u8; include_bytes!(env!("BOXLITE_MEMORY_BPF_OBJECT")).len()] =
        include_bytes!(env!("BOXLITE_MEMORY_BPF_OBJECT"));

    #[repr(align(8))]
    struct ElfAlignedBpfObject<const N: usize>([u8; N]);

    fn aligned_bpf_object() -> ElfAlignedBpfObject<{ BPF_OBJECT.len() }> {
        ElfAlignedBpfObject(*BPF_OBJECT)
    }

    struct SharedRing {
        inner: Mutex<RingBuf<aya::maps::MapData>>,
    }

    impl AsRawFd for SharedRing {
        fn as_raw_fd(&self) -> RawFd {
            self.inner.lock().expect("ring mutex").as_raw_fd()
        }
    }

    pub(crate) struct Wakeups {
        calibration: watch::Sender<Option<MemoryObservation>>,
        events: mpsc::UnboundedReceiver<MemoryPressureEvent>,
    }

    impl Wakeups {
        pub(crate) fn start() -> Result<Self, String> {
            // include_bytes! has byte alignment, while the ELF reader requires an aligned header.
            let object = aligned_bpf_object();
            let mut ebpf = Ebpf::load(&object.0).map_err(|error| error.to_string())?;
            for (program, event) in [
                ("memory_page_alloc", "mm_page_alloc"),
                ("memory_page_free", "mm_page_free"),
            ] {
                let program: &mut TracePoint = ebpf
                    .program_mut(program)
                    .ok_or_else(|| format!("BPF program {program} is missing"))?
                    .try_into()
                    .map_err(|error: aya::programs::ProgramError| error.to_string())?;
                program.load().map_err(|error| error.to_string())?;
                program
                    .attach("kmem", event)
                    .map_err(|error| error.to_string())?;
            }
            let usage = ebpf
                .take_map("usage")
                .ok_or_else(|| "BPF map usage is missing".to_string())?;
            let mut usage = Array::<_, [u8; STATE_BYTES]>::try_from(usage)
                .map_err(|error| error.to_string())?;
            let events = ebpf
                .take_map("events")
                .ok_or_else(|| "BPF map events is missing".to_string())?;
            let events = RingBuf::try_from(events).map_err(|error| error.to_string())?;
            #[allow(deprecated)] // RingBuf owns and keeps the registered descriptor alive.
            let events = AsyncFd::new(SharedRing {
                inner: Mutex::new(events),
            })
            .map_err(|error| error.to_string())?;
            let (calibration, mut samples) = watch::channel(None);
            let (wakeups, wake_rx) = mpsc::unbounded_channel();

            tokio::spawn(async move {
                let _owner = ebpf;
                let mut low_initialized = false;
                loop {
                    tokio::select! {
                        changed = samples.changed() => {
                            if changed.is_err() { break; }
                            let Some(sample) = *samples.borrow_and_update() else { continue };
                            if write_calibration(&mut usage, sample, &mut low_initialized).is_err() {
                                warn!("memory pressure BPF calibration failed");
                                break;
                            }
                        }
                        ready = events.readable() => {
                            let Ok(mut ready) = ready else { break };
                            let mut ring = ready.get_inner().inner.lock().expect("ring mutex");
                            let mut record_count = 0_u64;
                            let mut high_count = 0_u64;
                            let mut low_count = 0_u64;
                            let mut unknown_count = 0_u64;
                            let mut short_count = 0_u64;
                            while let Some(item) = ring.next() {
                                record_count += 1;
                                let bytes = &*item;
                                if bytes.len() < 8 {
                                    short_count += 1;
                                    continue;
                                }
                                let kind = u64::from_ne_bytes(bytes[..8].try_into().expect("event kind"));
                                debug!(event_kind = kind, event_bytes = bytes.len(), "memory pressure BPF event received");
                                if bytes.len() < 24 {
                                    short_count += 1;
                                    continue;
                                }
                                let event = match kind {
                                    1 => {
                                        high_count += 1;
                                        MemoryPressureEvent::High
                                    }
                                    2 => {
                                        low_count += 1;
                                        MemoryPressureEvent::Low
                                    }
                                    _ => {
                                        unknown_count += 1;
                                        continue;
                                    }
                                };
                                let used_bytes = i64::from_ne_bytes(
                                    bytes[8..16].try_into().expect("event used bytes"),
                                );
                                let capacity_bytes = u64::from_ne_bytes(
                                    bytes[16..24].try_into().expect("event capacity bytes"),
                                );
                                debug!(
                                    event = ?event,
                                    used_bytes,
                                    capacity_bytes,
                                    "memory pressure BPF event received"
                                );
                                let _ = wakeups.send(event);
                            }
                            ready.clear_ready();
                            debug!(record_count, high_count, low_count, unknown_count, short_count, "memory pressure BPF ring buffer delivered event(s)");
                        }
                    }
                }
            });
            Ok(Self {
                calibration,
                events: wake_rx,
            })
        }

        pub(crate) fn calibrate(&self, sample: MemoryObservation) {
            self.calibration.send_replace(Some(sample));
        }

        pub(crate) async fn next(&mut self) -> Option<MemoryPressureEvent> {
            self.events.recv().await
        }
    }

    fn write_calibration(
        usage: &mut Array<aya::maps::MapData, [u8; STATE_BYTES]>,
        sample: MemoryObservation,
        low_initialized: &mut bool,
    ) -> Result<(), aya::maps::MapError> {
        let used = i64::try_from(sample.working_set_bytes).unwrap_or(i64::MAX);
        let mut value = [0_u8; STATE_BYTES];
        value[0..8].copy_from_slice(&used.to_ne_bytes());
        value[8..16].copy_from_slice(&sample.total_bytes.to_ne_bytes());
        let (current_high_armed, current_low_armed) = usage
            .get(&0, 0)
            .map(|value| {
                (
                    u64::from_ne_bytes(value[16..24].try_into().expect("high armed map field"))
                        != 0,
                    u64::from_ne_bytes(value[24..32].try_into().expect("low armed map field")) != 0,
                )
            })
            .unwrap_or((false, false));
        let initial_sample = !*low_initialized;
        // Preserve the BPF hysteresis band. Disarming as soon as a periodic
        // calibration sample crossed 50 percent prevented the tracepoint from
        // emitting High when usage later crossed 60 percent.
        let high_usage = u128::from(sample.working_set_bytes) * 100;
        let total_usage = u128::from(sample.total_bytes);
        let high_armed = if high_usage < total_usage * 50
            || (initial_sample && high_usage <= total_usage * 60)
        {
            true
        } else if high_usage > total_usage * 60 {
            false
        } else {
            current_high_armed
        };
        let low_armed = !*low_initialized || high_usage >= total_usage * 35 || current_low_armed;
        if initial_sample {
            info!(
                working_set_bytes = sample.working_set_bytes,
                total_bytes = sample.total_bytes,
                usage_percent = high_usage.checked_div(total_usage).unwrap_or(0),
                previous_high_armed = current_high_armed,
                high_armed,
                "seeded eBPF memory pressure calibration"
            );
        }
        *low_initialized = true;
        value[16..24].copy_from_slice(&u64::from(high_armed).to_ne_bytes());
        value[24..32].copy_from_slice(&u64::from(low_armed).to_ne_bytes());
        usage.set(0, value, 0)
    }

    // RingBuf's AsyncFd registration requires the descriptor to stay open in
    // this task. Keeping Ebpf beside it also keeps both tracepoint links alive.
    const _: fn() = || {
        fn assert_raw_fd<T: AsRawFd>() {}
        assert_raw_fd::<SharedRing>();
    };

    #[cfg(test)]
    mod tests {
        use super::aligned_bpf_object;

        #[test]
        fn embedded_bpf_object_is_aligned_for_elf_reader() {
            let object = aligned_bpf_object();
            assert_eq!(object.0.as_ptr() as usize % std::mem::align_of::<u64>(), 0);
        }
    }
}

#[cfg(feature = "ebpf-memory-pressure")]
pub(crate) use enabled::Wakeups;

#[cfg(not(feature = "ebpf-memory-pressure"))]
pub(crate) struct Wakeups;

#[cfg(not(feature = "ebpf-memory-pressure"))]
impl Wakeups {
    pub(crate) fn start() -> Result<Self, String> {
        Err("built without ebpf-memory-pressure".into())
    }

    pub(crate) fn calibrate(&self, _sample: MemoryObservation) {}

    pub(crate) async fn next(&mut self) -> Option<MemoryPressureEvent> {
        None
    }
}
