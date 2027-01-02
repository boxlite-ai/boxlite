// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use std::{
        fs::{self, File},
        io::{self, Write},
    };

    use vm_memory::{Bytes, GuestAddress};

    use crate::{
        ControlReason, Error,
        events::EventLoop,
        lifecycle::Lifecycle,
        memory::{GuestRam, MMIO_HOLE_START, X86_LAYOUT},
        snapshot::image::{
            Header, MAX_MACHINE_STATE_LEN, SPARSE_WRITE_BLOCK, VERSION_V2, VERSION_V3, VERSION_V5,
            VERSION_V6, create_new_file, write_sparse_chunk, write_to, write_to_file,
        },
    };

    const MIB: usize = 1 << 20;
    const PAGE: usize = 4096;

    #[derive(Default)]
    struct RecordingWriter {
        output: Vec<u8>,
        writes: Vec<usize>,
        flushed: bool,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            self.writes.push(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed = true;
            Ok(())
        }
    }

    #[test]
    fn v2_header_and_packed_ram_skip_mmio_and_respect_chunk_boundaries() {
        let ranges = X86_LAYOUT.ranges(MMIO_HOLE_START + PAGE as u64).unwrap();
        assert_eq!(
            ranges,
            [
                (GuestAddress(0), MMIO_HOLE_START as usize),
                (GuestAddress(1 << 32), PAGE)
            ]
        );
        assert_eq!(
            X86_LAYOUT.ranges(PAGE as u64 + 1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let low = GuestAddress(MMIO_HOLE_START - (MIB + PAGE) as u64);
        let high = ranges[1].0;
        let ram = GuestRam::new(&[(low, MIB + PAGE), (high, PAGE)]).unwrap();
        ram.boot_memory()
            .write_slice(&vec![0x35; MIB], low)
            .unwrap();
        ram.boot_memory()
            .write_slice(&[0x4d; PAGE], GuestAddress(low.0 + MIB as u64))
            .unwrap();
        ram.boot_memory().write_slice(&[0xc7; PAGE], high).unwrap();
        let machine = b"machine";
        let mut state_writer = RecordingWriter::default();
        let mut memory_writer = RecordingWriter::default();

        write_to(
            &mut state_writer,
            &mut memory_writer,
            2,
            VERSION_V2,
            machine,
            &ram,
            None,
        )
        .unwrap();

        assert!(state_writer.flushed && memory_writer.flushed);
        assert_eq!(state_writer.writes, [32, machine.len()]);
        assert_eq!(memory_writer.writes, [MIB, PAGE, PAGE]);
        let (header, body) = state_writer.output.split_at(32);
        assert_eq!(&header[..8], b"BXLVMST1");
        assert_eq!(&header[8..12], &2u32.to_le_bytes());
        assert_eq!(&header[12..16], &2u32.to_le_bytes());
        assert_eq!(&header[16..24], &((MIB + 2 * PAGE) as u64).to_le_bytes());
        assert_eq!(&header[24..32], &(machine.len() as u64).to_le_bytes());
        assert_eq!(body, machine);
        let payload = memory_writer.output;
        assert_eq!(&payload[..MIB], vec![0x35; MIB]);
        assert_eq!(&payload[MIB..MIB + PAGE], &[0x4d; PAGE]);
        assert_eq!(&payload[MIB + PAGE..], &[0xc7; PAGE]);
    }

    #[test]
    fn header_reader_rejects_truncation_and_bad_framing() {
        let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
        let mut state = Vec::new();
        let mut memory = Vec::new();
        write_to(&mut state, &mut memory, 2, VERSION_V2, b"state", &ram, None).unwrap();
        let header = Header::read(&mut state.as_slice()).unwrap();
        assert_eq!(
            (header.vcpus, header.ram_len, header.machine_len),
            (2, PAGE as u64, 5)
        );

        assert!(matches!(
            Header::read(&mut &state[..31]),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
        for (field, value) in [
            (0..1, &[0][..]), // magic
            (8..9, &[1]),     // legacy v1 version rejected
            (8..9, &[7]),     // unknown future version
            (12..13, &[0]),   // zero vCPUs
            (12..13, &[65]),
            (16..24, &0u64.to_le_bytes()), // RAM length
            (24..32, &0u64.to_le_bytes()), // machine state length
            (24..32, &(MAX_MACHINE_STATE_LEN + 1).to_le_bytes()),
        ] {
            let mut corrupt = state.clone();
            corrupt[field].copy_from_slice(value);
            assert!(matches!(
                Header::read(&mut corrupt.as_slice()),
                Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidData
            ));
        }

        let mut truncated = &state[..state.len() - 1];
        assert!(matches!(
            Header::read(&mut truncated).unwrap().read_machine(&mut truncated),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
        state.push(0);
        let mut trailing = state.as_slice();
        assert!(matches!(
            Header::read(&mut trailing).unwrap().read_machine(&mut trailing),
            Err(Error::Snapshot(error)) if error.kind() == io::ErrorKind::InvalidData
                && error.to_string() == "trailing bytes in snapshot state file"
        ));
    }

    #[test]
    fn v5_and_v6_headers_round_trip_version_and_metadata() {
        let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
        for version in [VERSION_V5, VERSION_V6] {
            let mut state = Vec::new();
            let mut memory = Vec::new();
            write_to(&mut state, &mut memory, 4, version, b"state", &ram, None).unwrap();
            let header = Header::read(&mut state.as_slice()).unwrap();
            assert_eq!(
                (
                    header.version,
                    header.vcpus,
                    header.ram_len,
                    header.machine_len
                ),
                (version, 4, PAGE as u64, 5)
            );
            assert_eq!(&state[8..12], &version.to_le_bytes());
        }
    }

    #[test]
    fn memory_write_or_flush_failure_leaves_both_files_in_place() {
        struct FailingMemory {
            writer: File,
            fail_flush: bool,
        }

        impl Write for FailingMemory {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail_flush {
                    self.writer.write(buf)
                } else {
                    Err(io::Error::other("disk write failed"))
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("disk flush failed"))
            }
        }

        let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
        for (fail_flush, message) in [(false, "disk write failed"), (true, "disk flush failed")] {
            let dir = tempfile::tempdir().unwrap();
            let state_path = dir.path().join("state");
            let memory_path = dir.path().join("memory");
            let mut state = create_new_file(&state_path).unwrap();
            let mut memory = FailingMemory {
                writer: create_new_file(&memory_path).unwrap(),
                fail_flush,
            };
            assert!(matches!(
                write_to(&mut state, &mut memory, 1, VERSION_V2, b"state", &ram, None),
                Err(Error::Snapshot(error)) if error.to_string() == message
            ));
            drop((state, memory));
            assert_eq!(fs::metadata(&state_path).unwrap().len(), 37);
            let expected_memory_len = if fail_flush { PAGE as u64 } else { 0 };
            assert_eq!(
                fs::metadata(&memory_path).unwrap().len(),
                expected_memory_len
            );
        }
    }

    #[test]
    fn stop_during_or_after_writeout_leaves_both_complete_files_in_place() {
        struct StopOnWrite<'a> {
            writer: File,
            stop: Option<&'a Lifecycle>,
        }

        impl Write for StopOnWrite<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Some(lifecycle) = self.stop.take() {
                    lifecycle.stop();
                }
                self.writer.write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.writer.flush()
            }
        }

        let ram = GuestRam::new(&[(GuestAddress(0), MIB + PAGE)]).unwrap();
        for stop_during_write in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let state_path = dir.path().join("state");
            let memory_path = dir.path().join("memory");
            let events = EventLoop::new().unwrap();
            let lifecycle = Lifecycle::new(events.sender(), true);
            let mut state = create_new_file(&state_path).unwrap();
            let mut memory = StopOnWrite {
                writer: create_new_file(&memory_path).unwrap(),
                stop: stop_during_write.then_some(&lifecycle),
            };
            let result = write_to(&mut state, &mut memory, 1, VERSION_V2, b"state", &ram, None);
            assert!(result.is_ok());
            drop((state, memory));
            if !stop_during_write {
                lifecycle.stop();
            }
            assert!(matches!(
                lifecycle.finish_export(result),
                Err(Error::Control {
                    operation: "export",
                    reason: ControlReason::TerminalOutcome,
                })
            ));
            assert_eq!(fs::metadata(&state_path).unwrap().len(), 37);
            assert_eq!(
                fs::metadata(&memory_path).unwrap().len(),
                (MIB + PAGE) as u64
            );
        }
    }

    #[test]
    fn write_to_streams_v3_sparse_hotplug_blocks_in_order() {
        use std::sync::Arc;
        use vm_memory::GuestAddressSpace;

        use crate::{
            hotplug::{BLOCK_SIZE, HotplugMemory, HotplugSnapshot, HotplugWindow, SLOT_SIZE},
            mock_vm::MockVm,
        };

        let ram = GuestRam::new(&[(GuestAddress(0), PAGE)]).unwrap();
        ram.boot_memory()
            .write_slice(&[0x55; PAGE], GuestAddress(0))
            .unwrap();
        let vm = Arc::new(MockVm::new());
        let window = HotplugWindow::plan(&[(GuestAddress(0), PAGE)], 256, 1 << 36, 16).unwrap();
        let mut hp = HotplugMemory::new(vm, ram.memory().clone(), window);
        let base = hp.base();
        // Plug block 0 in slot 0 and block 2 in slot 1; leave block 1 in slot 0 unplugged.
        hp.plug(hp.blocks(base, 1).unwrap()).unwrap();
        hp.plug(hp.blocks(base + SLOT_SIZE + 2 * BLOCK_SIZE, 1).unwrap())
            .unwrap();
        let view = ram.memory().memory();
        view.write_slice(&vec![0xaa; BLOCK_SIZE as usize], GuestAddress(base))
            .unwrap();
        view.write_slice(
            &vec![0xbb; BLOCK_SIZE as usize],
            GuestAddress(base + SLOT_SIZE + 2 * BLOCK_SIZE),
        )
        .unwrap();
        let hp_snap = hp.snapshot(256 << 20);
        assert_eq!(hp_snap.slot_bitmaps, [0b1, 0b100]);

        let mut state = Vec::new();
        let mut memory = Vec::new();
        write_to(
            &mut state,
            &mut memory,
            1,
            VERSION_V3,
            b"state",
            &ram,
            Some(&hp_snap),
        )
        .unwrap();
        assert_eq!(&state[8..12], &3u32.to_le_bytes());
        assert_eq!(memory.len(), PAGE + 2 * BLOCK_SIZE as usize);
        assert_eq!(
            &memory[PAGE..PAGE + BLOCK_SIZE as usize],
            vec![0xaa; BLOCK_SIZE as usize].as_slice()
        );
        assert_eq!(
            &memory[PAGE + BLOCK_SIZE as usize..],
            vec![0xbb; BLOCK_SIZE as usize].as_slice()
        );

        // 0 plugged blocks writes 0 extra bytes even in v3.
        let empty_snap = HotplugSnapshot {
            base,
            requested: 0,
            slot_bitmaps: vec![0, 0],
        };
        let mut state0 = Vec::new();
        let mut mem0 = Vec::new();
        write_to(
            &mut state0,
            &mut mem0,
            1,
            VERSION_V3,
            b"state",
            &ram,
            Some(&empty_snap),
        )
        .unwrap();
        assert_eq!(&state0[8..12], &3u32.to_le_bytes());
        assert_eq!(mem0.len(), PAGE);
    }

    #[test]
    fn write_to_file_creates_sparse_memory_with_exact_logical_length_and_contents() {
        use std::os::unix::fs::MetadataExt;

        // 4 MiB total (1 MiB aligned for 4/16/64 KiB host pages): non-zero head,
        // middle zero hole crossing the 1 MiB CHUNK boundary, non-zero page, and
        // trailing zero hole across both regions.
        let low_len = 3 * MIB;
        let high_len = MIB;
        let total_len = low_len + high_len;
        let ranges = [
            (GuestAddress(0), low_len),
            (GuestAddress(1 << 32), high_len),
        ];
        let ram = GuestRam::new(&ranges).unwrap();

        let mut expected = vec![0u8; total_len];
        expected[..PAGE].fill(0x41);
        expected[PAGE..2 * PAGE].fill(0x42);
        expected[2 * MIB..2 * MIB + PAGE].fill(0x7e);

        ram.boot_memory()
            .write_slice(&expected[..low_len], GuestAddress(0))
            .unwrap();
        ram.boot_memory()
            .write_slice(&expected[low_len..], GuestAddress(1 << 32))
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state");
        let memory_path = dir.path().join("memory");
        let mut state_file = create_new_file(&state_path).unwrap();
        let mut memory_file = create_new_file(&memory_path).unwrap();
        write_to_file(
            &mut state_file,
            &mut memory_file,
            1,
            VERSION_V2,
            b"state",
            &ram,
            None,
        )
        .unwrap();
        drop((state_file, memory_file));

        let meta = fs::metadata(&memory_path).unwrap();
        assert_eq!(meta.len(), total_len as u64);
        assert!(
            meta.blocks() * 512 < total_len as u64,
            "expected sparse memory file to allocate fewer blocks than logical length: blocks={} len={}",
            meta.blocks(),
            total_len
        );
        assert_eq!(fs::read(&memory_path).unwrap(), expected);

        // Compatible with existing MAP_PRIVATE file-backed restore path.
        let restored = GuestRam::from_file(&ranges, File::open(&memory_path).unwrap()).unwrap();
        let mut low = vec![0u8; low_len];
        let mut high = vec![0u8; high_len];
        restored
            .boot_memory()
            .read_slice(&mut low, GuestAddress(0))
            .unwrap();
        restored
            .boot_memory()
            .read_slice(&mut high, GuestAddress(1 << 32))
            .unwrap();
        assert_eq!(low, &expected[..low_len]);
        assert_eq!(high, &expected[low_len..]);

        // Compatible with existing sequential-read restore path.
        let read_ram = GuestRam::new(&ranges).unwrap();
        read_ram
            .read_image(&mut File::open(&memory_path).unwrap())
            .unwrap();
        low.fill(0);
        high.fill(0);
        read_ram
            .boot_memory()
            .read_slice(&mut low, GuestAddress(0))
            .unwrap();
        read_ram
            .boot_memory()
            .read_slice(&mut high, GuestAddress(1 << 32))
            .unwrap();
        assert_eq!(low, &expected[..low_len]);
        assert_eq!(high, &expected[low_len..]);
    }

    #[test]
    fn write_sparse_chunk_handles_unaligned_blocks_leading_holes_and_trailing_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unaligned");
        let mut file = create_new_file(&path).unwrap();
        let mut logical_pos = 0u64;
        let mut file_pos = 0u64;

        // Chunk 1: empty (no-op).
        write_sparse_chunk(&mut file, &mut logical_pos, &mut file_pos, &[]).unwrap();
        assert_eq!((logical_pos, file_pos), (0, 0));

        // Chunk 2: leading zero block, non-zero middle block, trailing zero block.
        let mut chunk1 = vec![0u8; SPARSE_WRITE_BLOCK * 3];
        chunk1[SPARSE_WRITE_BLOCK..SPARSE_WRITE_BLOCK * 2].fill(0x33);
        write_sparse_chunk(&mut file, &mut logical_pos, &mut file_pos, &chunk1).unwrap();

        // Chunk 3: starts immediately with non-zero block after prior trailing hole,
        // followed by a zero block and a non-zero unaligned tail.
        let mut chunk2 = vec![0u8; SPARSE_WRITE_BLOCK * 2 + 123];
        chunk2[..SPARSE_WRITE_BLOCK].fill(0x55);
        chunk2[SPARSE_WRITE_BLOCK * 2..].fill(0x77);
        write_sparse_chunk(&mut file, &mut logical_pos, &mut file_pos, &chunk2).unwrap();

        // Chunk 4: unaligned trailing all-zero tail.
        let chunk3 = vec![0u8; SPARSE_WRITE_BLOCK + 77];
        write_sparse_chunk(&mut file, &mut logical_pos, &mut file_pos, &chunk3).unwrap();

        assert_ne!(file_pos, logical_pos);
        file.set_len(logical_pos).unwrap();
        drop(file);

        let mut expected = chunk1;
        expected.extend_from_slice(&chunk2);
        expected.extend_from_slice(&chunk3);
        assert_eq!(fs::metadata(&path).unwrap().len(), expected.len() as u64);
        assert_eq!(fs::read(&path).unwrap(), expected);

        // All-zero file sets exact logical length with zero writes.
        let zero_path = dir.path().join("zeros");
        let mut zero_file = create_new_file(&zero_path).unwrap();
        let (mut z_logical, mut z_file_pos) = (0u64, 0u64);
        let zero_chunk = vec![0u8; SPARSE_WRITE_BLOCK * 4 + 19];
        write_sparse_chunk(&mut zero_file, &mut z_logical, &mut z_file_pos, &zero_chunk).unwrap();
        assert_eq!(z_file_pos, 0);
        assert_eq!(z_logical, zero_chunk.len() as u64);
        zero_file.set_len(z_logical).unwrap();
        drop(zero_file);
        assert_eq!(
            fs::metadata(&zero_path).unwrap().len(),
            zero_chunk.len() as u64
        );
        assert_eq!(fs::read(&zero_path).unwrap(), zero_chunk);
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn export_is_unsupported_on_this_host() {
    use super::ControlRegistry;
    use crate::{ControlReason, Error, events::EventLoop, lifecycle::Lifecycle};
    use std::sync::Arc;

    let events = EventLoop::new().unwrap();
    let lifecycle = Arc::new(Lifecycle::new(events.sender(), true));
    let control = ControlRegistry::default().finish(lifecycle);
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let memory = dir.path().join("memory");
    assert!(matches!(
        control.export(&state, &memory),
        Err(Error::Control {
            operation: "export",
            reason: ControlReason::Unsupported
        })
    ));
    assert!(!state.exists() && !memory.exists());
}
