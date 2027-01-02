//! Guest memory pressure wakeups from the eBPF ring buffer.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MemoryPressureEvent {
    High,
    Low,
}

#[cfg(feature = "ebpf-memory-pressure")]
mod enabled {
    use super::MemoryPressureEvent;
    use aya::maps::{MapData, RingBuf};
    use aya::programs::TracePoint;
    use aya::Ebpf;
    use tokio::io::unix::AsyncFd;
    use tracing::{debug, info};

    const BPF_OBJECT: &[u8; include_bytes!(env!("BOXLITE_MEMORY_BPF_OBJECT")).len()] =
        include_bytes!(env!("BOXLITE_MEMORY_BPF_OBJECT"));

    #[repr(align(8))]
    struct ElfAlignedBpfObject<const N: usize>([u8; N]);

    fn aligned_bpf_object() -> ElfAlignedBpfObject<{ BPF_OBJECT.len() }> {
        ElfAlignedBpfObject(*BPF_OBJECT)
    }

    // The native event carries two u64 counters after the common header.
    // Reject an incompatible kernel before reading tracepoint arguments.
    fn compatible_rss_format(format: &str) -> bool {
        [("anon_bytes", "offset:8"), ("total_bytes", "offset:16")]
            .iter()
            .all(|&(name, offset)| {
                format.lines().any(|line| {
                    let mut fields = line.trim().split(';').map(str::trim);
                    fields
                        .next()
                        .and_then(|field| field.strip_prefix("field:"))
                        .and_then(|field| field.split_whitespace().last())
                        == Some(name)
                        && fields.next() == Some(offset)
                        && fields.next() == Some("size:8")
                })
            })
    }

    pub(crate) struct Wakeups {
        events: AsyncFd<RingBuf<MapData>>,
        // Own the tracepoint link until the resize session ends.
        _ebpf: Ebpf,
    }

    impl Wakeups {
        pub(crate) fn start() -> Result<Self, String> {
            let format =
                std::fs::read_to_string("/sys/kernel/tracing/events/kmem/boxlite_anon_rss/format")
                    .map_err(|error| format!("read kmem/boxlite_anon_rss format: {error}"))?;
            if !compatible_rss_format(&format) {
                return Err("unsupported kmem/boxlite_anon_rss layout".into());
            }
            let object = aligned_bpf_object();
            let mut ebpf = Ebpf::load(&object.0).map_err(|error| error.to_string())?;
            let events = ebpf.take_map("events").ok_or("BPF map events is missing")?;
            let ring = RingBuf::try_from(events).map_err(|error| error.to_string())?;
            let events = AsyncFd::new(ring).map_err(|error| error.to_string())?;
            let program: &mut TracePoint = ebpf
                .program_mut("memory_anon_rss")
                .ok_or("BPF program memory_anon_rss is missing")?
                .try_into()
                .map_err(|error: aya::programs::ProgramError| error.to_string())?;
            program.load().map_err(|error| error.to_string())?;
            program
                .attach("kmem", "boxlite_anon_rss")
                .map_err(|error| error.to_string())?;
            info!("monitoring guest anonymous memory via kmem/boxlite_anon_rss");
            Ok(Self {
                events,
                _ebpf: ebpf,
            })
        }

        pub(crate) async fn next(&mut self, idle: bool) -> Option<MemoryPressureEvent> {
            loop {
                let mut ready = self.events.readable_mut().await.ok()?;
                // Leave readiness set until all queued crossings have been read.
                while let Some(record) = ready.get_inner_mut().next() {
                    if let Some((event, anon_bytes, total_bytes)) = decode_event(&record, idle) {
                        debug!(
                            ?event,
                            anon_bytes, total_bytes, "guest anonymous memory crossed watermark"
                        );
                        return Some(event);
                    }
                }
                ready.clear_ready();
            }
        }
    }

    fn decode_event(bytes: &[u8], idle: bool) -> Option<(MemoryPressureEvent, u64, u64)> {
        let kind = u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?);
        let event = match kind {
            1 => MemoryPressureEvent::High,
            2 => MemoryPressureEvent::Low,
            // A further RSS drop can wake an idle monitor after a rejected
            // low crossing. It must not restart an active ten-sample streak.
            3 if idle => MemoryPressureEvent::Low,
            _ => return None,
        };
        let used = u64::from_ne_bytes(bytes.get(8..16)?.try_into().ok()?);
        let total = u64::from_ne_bytes(bytes.get(16..24)?.try_into().ok()?);
        Some((event, used, total))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use boxlite_shared::memory_growth::MIB;

        #[test]
        fn embedded_bpf_object_is_aligned_for_elf_reader() {
            let object = aligned_bpf_object();
            assert_eq!(object.0.as_ptr() as usize % std::mem::align_of::<u64>(), 0);
        }

        #[test]
        fn rss_tracepoint_requires_matching_fields_and_widths() {
            let format = "field:u64 anon_bytes; offset:8; size:8; signed:0;
                field:u64 total_bytes; offset:16; size:8; signed:0;";
            assert!(compatible_rss_format(format));
            assert!(!compatible_rss_format(
                &format.replace("offset:16", "offset:12")
            ));
            assert!(!compatible_rss_format(&format.replace("size:8", "size:4")));
            assert!(!compatible_rss_format(
                &format.replace("anon_bytes", "file_bytes")
            ));
            assert!(!compatible_rss_format(""));
        }

        #[test]
        fn ring_decodes_watermarks_and_rejects_bad_records() {
            let record = |kind: u64| {
                [
                    kind.to_ne_bytes(),
                    (64 * MIB).to_ne_bytes(),
                    (100 * MIB).to_ne_bytes(),
                ]
                .concat()
            };
            for (kind, expected) in [
                (1, MemoryPressureEvent::High),
                (2, MemoryPressureEvent::Low),
            ] {
                assert_eq!(
                    decode_event(&record(kind), false),
                    Some((expected, 64 * MIB, 100 * MIB))
                );
            }
            assert_eq!(decode_event(&record(1)[..23], true), None);
            assert_eq!(decode_event(&record(4), true), None);
            assert_eq!(decode_event(&record(3), false), None);
            assert_eq!(
                decode_event(&record(3), true),
                Some((MemoryPressureEvent::Low, 64 * MIB, 100 * MIB))
            );
        }

        #[tokio::test]
        #[ignore = "requires an idle, isolated 512 MiB BoxLite guest with tracefs and BPF privileges"]
        async fn native_rss_wakes_once_per_crossing() {
            use boxlite_shared::memory_growth::parse_proc_meminfo;
            use std::time::Duration;
            use tokio::time::timeout;

            let sample =
                parse_proc_meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap()).unwrap();
            assert!((384 * MIB..=512 * MIB).contains(&sample.total_bytes));
            assert!(sample.working_set_bytes < sample.total_bytes / 4);
            let mut wakeups = Wakeups::start().unwrap();
            let touch = move || std::hint::black_box(vec![1_u8; (sample.total_bytes / 4) as usize]);
            let wait = Duration::from_secs(3);
            let base = touch();
            assert_eq!(
                timeout(wait, wakeups.next(false)).await.unwrap(),
                Some(MemoryPressureEvent::Low)
            );
            for _ in 0..2 {
                let second = std::thread::spawn(touch).join().unwrap();
                let third = touch();
                assert_eq!(
                    timeout(wait, wakeups.next(false)).await.unwrap(),
                    Some(MemoryPressureEvent::High)
                );
                drop((second, third));
                assert_eq!(
                    timeout(wait, wakeups.next(false)).await.unwrap(),
                    Some(MemoryPressureEvent::Low)
                );
            }
            assert!(timeout(Duration::from_millis(50), wakeups.next(false))
                .await
                .is_err());
            drop(base);
            assert_eq!(
                timeout(wait, wakeups.next(true)).await.unwrap(),
                Some(MemoryPressureEvent::Low)
            );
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

    pub(crate) async fn next(&mut self, _idle: bool) -> Option<MemoryPressureEvent> {
        None
    }
}
