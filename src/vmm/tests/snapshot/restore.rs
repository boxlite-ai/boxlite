// Copyright 2026 BoxLite Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::{self, File},
    io,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

use boxlite_hypervisor::{
    IoCompletion, KvmVm, MemoryRegion, Vcpu, VcpuExit, X86BootRegisters, X86CpuidEntry, X86Msr,
    X86Vcpu, X86VcpuState, X86Vm, X86VmState,
};
use vm_memory::{Bytes, GuestAddress};

use super::{image::Header, machine, state::MachineState};
use crate::{
    ControlReason, Error, Vm, VmConfig, VmControl, VmExit, VmStatus,
    memory::GuestRam,
    mock_vm::{Call, MockHandle, MockVcpu, MockVm},
};

const WAIT: Duration = Duration::from_secs(5);
const COUNT: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Failure {
    None,
    BeforeVcpus,
    AfterVcpus,
    PlatformPanic,
    CreateCpu,
    RestoreRegs,
    NotifyStopped,
    NotifyUnsupported,
    InitialPark,
    CpuPanic,
}

#[derive(Debug)]
enum Install {
    BeforeVcpus(ThreadId),
    Cpu(u32, ThreadId),
    Notified(u32, ThreadId),
    AfterVcpus(ThreadId),
    Entry,
}

struct Backend {
    inner: MockVm,
    failure: Failure,
    observed: mpsc::Sender<Install>,
    before_vcpus_done: AtomicBool,
    after_vcpus_done: Arc<AtomicBool>,
    create_attempts: Arc<AtomicUsize>,
    hold_last: Mutex<Option<mpsc::Receiver<()>>>,
    hold_failure: Mutex<Option<mpsc::Receiver<()>>>,
}

struct Cpu {
    inner: MockVcpu,
    id: u32,
    owner: ThreadId,
    failure: Failure,
    observed: mpsc::Sender<Install>,
    after_vcpus_done: Arc<AtomicBool>,
    notified: bool,
    hold: Option<mpsc::Receiver<()>>,
    local: PhantomData<Rc<()>>,
}

fn failure() -> io::Error {
    io::Error::other("injected install failure")
}

impl Backend {
    fn platform_failure(&self, operation: &'static str) -> boxlite_hypervisor::Error {
        if let Some(hold) = self.hold_failure.lock().unwrap().take() {
            hold.recv_timeout(WAIT).unwrap();
        }
        boxlite_hypervisor::Error::VmState {
            operation,
            source: failure(),
        }
    }
}

impl boxlite_hypervisor::Vm for Backend {
    type Vcpu = Cpu;

    unsafe fn map_memory(&self, region: &MemoryRegion) -> boxlite_hypervisor::Result<()> {
        // SAFETY: forwards the caller's unchanged registration contract.
        unsafe { self.inner.map_memory(region) }
    }

    fn unmap_memory(&self, region: &MemoryRegion) -> boxlite_hypervisor::Result<()> {
        self.inner.unmap_memory(region)
    }

    fn set_irq_line(&self, line: u32, level: bool) -> boxlite_hypervisor::Result<()> {
        self.inner.set_irq_line(line, level)
    }

    fn create_vcpu(&self, id: u32) -> boxlite_hypervisor::Result<Cpu> {
        self.create_attempts.fetch_add(1, Ordering::SeqCst);
        assert!(self.before_vcpus_done.load(Ordering::SeqCst));
        if id == 1 && self.failure == Failure::CreateCpu {
            return Err(boxlite_hypervisor::Error::CreateVcpu {
                id,
                source: failure(),
            });
        }
        let hold = if id == u32::from(COUNT - 1) {
            self.hold_last.lock().unwrap().take()
        } else {
            None
        };
        Ok(Cpu {
            inner: self.inner.create_vcpu(id)?,
            id,
            owner: thread::current().id(),
            failure: self.failure,
            observed: self.observed.clone(),
            after_vcpus_done: self.after_vcpus_done.clone(),
            notified: false,
            hold,
            local: PhantomData,
        })
    }
}

impl X86Vm for Backend {
    fn supported_cpuid(&self) -> &[X86CpuidEntry] {
        panic!("restore queried boot CPUID")
    }

    fn restore_before_vcpus(&self, state: &X86VmState) -> boxlite_hypervisor::Result<()> {
        self.observed
            .send(Install::BeforeVcpus(thread::current().id()))
            .unwrap();
        assert_eq!(state, &machine(COUNT).platform);
        assert_ne!(self.failure, Failure::PlatformPanic, "platform panic");
        if self.failure == Failure::BeforeVcpus {
            return Err(self.platform_failure("restore before vCPUs"));
        }
        self.before_vcpus_done.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn restore_after_vcpus(&self, state: &X86VmState) -> boxlite_hypervisor::Result<()> {
        self.observed
            .send(Install::AfterVcpus(thread::current().id()))
            .unwrap();
        assert_eq!(state, &machine(COUNT).platform);
        if self.failure == Failure::AfterVcpus {
            return Err(self.platform_failure("restore after vCPUs"));
        }
        self.after_vcpus_done.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl Vcpu for Cpu {
    type Handle = MockHandle;

    fn run(&mut self) -> boxlite_hypervisor::Result<VcpuExit<'_>> {
        self.observed.send(Install::Entry).unwrap();
        assert!(self.after_vcpus_done.load(Ordering::SeqCst));
        self.inner.run()
    }

    fn complete_pending_io(&mut self) -> boxlite_hypervisor::Result<IoCompletion<'_>> {
        self.inner.complete_pending_io()
    }

    fn notify_guest_stopped(&mut self) -> boxlite_hypervisor::Result<()> {
        assert_eq!(thread::current().id(), self.owner);
        if self.notified {
            if self.id == 1 && self.failure == Failure::InitialPark {
                return Err(self.error("notify guest stopped"));
            }
            return Ok(());
        }
        if let Some(hold) = self.hold.take() {
            hold.recv_timeout(WAIT).unwrap();
        }
        self.notified = true;
        self.observed
            .send(Install::Notified(self.id, self.owner))
            .unwrap();
        if self.id == 1 && self.failure == Failure::NotifyStopped {
            return Err(self.error("notify guest stopped"));
        }
        if self.id == 1 && self.failure == Failure::NotifyUnsupported {
            return Err(boxlite_hypervisor::Error::ConfigureVcpu {
                id: self.id,
                operation: "notify guest stopped",
                source: io::Error::from(io::ErrorKind::Unsupported),
            });
        }
        Ok(())
    }

    fn handle(&self) -> MockHandle {
        self.inner.handle()
    }
}

impl X86Vcpu for Cpu {
    fn set_cpu_features(
        &mut self,
        _: &[X86CpuidEntry],
        _: &[X86Msr],
    ) -> boxlite_hypervisor::Result<()> {
        panic!("restore applied boot CPU features")
    }

    fn set_boot_registers(&mut self, _: &X86BootRegisters) -> boxlite_hypervisor::Result<()> {
        panic!("restore applied boot registers")
    }

    fn restore_state(&mut self, state: &X86VcpuState) -> boxlite_hypervisor::Result<()> {
        assert_eq!(thread::current().id(), self.owner);
        assert_eq!(state.regs.rax, u64::from(self.id) + 10);
        if self.id == 1 {
            assert_ne!(self.failure, Failure::CpuPanic, "vCPU restore panic");
            if self.failure == Failure::RestoreRegs {
                return Err(self.error("restore CPU state"));
            }
        }
        self.observed
            .send(Install::Cpu(self.id, self.owner))
            .unwrap();
        Ok(())
    }
}

impl Cpu {
    fn error(&self, operation: &'static str) -> boxlite_hypervisor::Error {
        boxlite_hypervisor::Error::ConfigureVcpu {
            id: self.id,
            operation,
            source: failure(),
        }
    }
}

fn backend(failure: Failure) -> (Backend, mpsc::Receiver<Install>) {
    let (observed, events) = mpsc::channel();
    (
        Backend {
            inner: MockVm::new(),
            failure,
            observed,
            before_vcpus_done: AtomicBool::new(false),
            after_vcpus_done: Arc::new(AtomicBool::new(false)),
            create_attempts: Arc::new(AtomicUsize::new(0)),
            hold_last: Mutex::new(None),
            hold_failure: Mutex::new(None),
        },
        events,
    )
}

fn ram() -> GuestRam {
    GuestRam::new(&[(GuestAddress(0), 4096)]).unwrap()
}

struct StopOnDrop<'a>(&'a VmControl);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn drive<H: X86Vm, T>(
    vm: &mut Vm<H>,
    initially_paused: bool,
    test: impl FnOnce(&VmControl, ThreadId) -> T,
) -> T {
    let control = vm.control();
    if initially_paused {
        control.request_pause().unwrap();
        assert_eq!(control.status(), VmStatus::Created);
    }
    let result = thread::scope(|scope| {
        let driver = scope.spawn(|| vm.run());
        let stop = StopOnDrop(&control);
        let result = test(&control, driver.thread().id());
        drop(stop);
        assert_eq!(driver.join().unwrap().unwrap(), VmExit::StopRequested);
        result
    });
    assert_eq!(control.status(), VmStatus::Exited);
    result
}

#[test]
fn restore_installs_platform_on_driver_and_vcpus_on_their_owners_before_guest_entry() {
    for (initially_paused, injected) in [
        (false, Failure::None),
        (true, Failure::None),
        (false, Failure::NotifyUnsupported),
    ] {
        let (backend, observed) = backend(injected);
        let (release, hold) = mpsc::channel();
        *backend.hold_last.lock().unwrap() = Some(hold);
        let entries = backend.inner.entries();
        let mut vm = Vm::with_restored_ram(ram(), machine(COUNT), || Ok(backend)).unwrap();
        assert_eq!(vm.control().status(), VmStatus::Created);
        assert!(matches!(
            observed.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        drive(&mut vm, initially_paused, |control, driver| {
            assert!(
                matches!(observed.recv_timeout(WAIT).unwrap(), Install::BeforeVcpus(owner) if owner == driver)
            );
            let mut workers = [None; COUNT as usize];
            let mut notified = [false; COUNT as usize];
            for _ in 0..(COUNT * 2 - 1) {
                match observed.recv_timeout(WAIT).unwrap() {
                    Install::Cpu(id, owner) => {
                        assert_ne!(owner, driver);
                        assert!(!workers.contains(&Some(owner)));
                        assert!(workers[id as usize].replace(owner).is_none());
                    }
                    Install::Notified(id, owner) => {
                        assert_eq!(workers[id as usize], Some(owner));
                        assert!(!notified[id as usize]);
                        notified[id as usize] = true;
                    }
                    event => panic!("unexpected event before every vCPU was ready: {event:?}"),
                }
            }
            assert_eq!(notified, [true, true, false]);
            assert!(entries.lock().unwrap().is_empty());
            release.send(()).unwrap();
            assert!(matches!(
                observed.recv_timeout(WAIT).unwrap(),
                Install::Notified(2, owner) if Some(owner) == workers[2]
            ));
            assert!(matches!(
                observed.recv_timeout(WAIT).unwrap(),
                Install::AfterVcpus(owner) if owner == driver
            ));

            if initially_paused {
                control.wait_paused(WAIT).unwrap();
                assert_eq!(control.status(), VmStatus::Paused);
                assert!(entries.lock().unwrap().is_empty());
                assert!(matches!(
                    observed.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                control.resume().unwrap();
            }
            assert!(matches!(
                observed.recv_timeout(WAIT).unwrap(),
                Install::Entry
            ));
            assert_eq!(control.status(), VmStatus::Running);
        });
    }
}

#[test]
fn pause_during_restore_startup_parks_vcpus_before_guest_entry() {
    let (backend, observed) = backend(Failure::None);
    let (release, hold) = mpsc::channel();
    *backend.hold_last.lock().unwrap() = Some(hold);
    let entries = backend.inner.entries();
    let mut vm = Vm::with_restored_ram(ram(), machine(COUNT), || Ok(backend)).unwrap();

    drive(&mut vm, false, |control, _| {
        while !matches!(
            observed.recv_timeout(WAIT).unwrap(),
            Install::Cpu(id, _) if id == u32::from(COUNT - 1)
        ) {}
        control.request_pause().unwrap();
        // Observe acceptance before the last vCPU's setup hold can time out.
        let deadline = Instant::now() + WAIT / 2;
        while control.status() == VmStatus::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let status = control.status();
        release.send(()).unwrap();
        assert_eq!(
            status,
            VmStatus::Pausing,
            "pause must be accepted during setup"
        );
        control.wait_paused(WAIT).unwrap();

        assert_eq!(control.status(), VmStatus::Paused);
        assert!(entries.lock().unwrap().is_empty());
        control.resume().unwrap();
        while !matches!(observed.recv_timeout(WAIT).unwrap(), Install::Entry) {}
    });
}

#[test]
fn stop_before_all_vcpus_are_ready_skips_final_platform_restore_and_guest_entry() {
    let (backend, observed) = backend(Failure::None);
    let (release, hold) = mpsc::channel();
    *backend.hold_last.lock().unwrap() = Some(hold);
    let entries = backend.inner.entries();
    let mut vm = Vm::with_restored_ram(ram(), machine(COUNT), || Ok(backend)).unwrap();

    drive(&mut vm, false, |control, _| {
        while !matches!(
            observed.recv_timeout(WAIT).unwrap(),
            Install::Cpu(id, _) if id == u32::from(COUNT - 1)
        ) {}
        control.stop();
        release.send(()).unwrap();
    });

    let mut last_ready = false;
    for event in observed.try_iter() {
        match event {
            Install::Notified(id, _) if id == u32::from(COUNT - 1) => last_ready = true,
            Install::AfterVcpus(_) | Install::Entry => panic!("unexpected event: {event:?}"),
            _ => {}
        }
    }
    assert!(last_ready);
    assert!(entries.lock().unwrap().is_empty());
}

#[test]
fn stop_wins_over_a_later_platform_restore_failure() {
    for injected in [Failure::AfterVcpus, Failure::BeforeVcpus] {
        let (backend, observed) = backend(injected);
        let (release, hold) = mpsc::channel();
        *backend.hold_failure.lock().unwrap() = Some(hold);
        let entries = backend.inner.entries();
        let mut vm = Vm::with_restored_ram(ram(), machine(COUNT), || Ok(backend)).unwrap();

        drive(&mut vm, false, |control, driver| {
            loop {
                match (injected, observed.recv_timeout(WAIT).unwrap()) {
                    (Failure::BeforeVcpus, Install::BeforeVcpus(owner))
                    | (Failure::AfterVcpus, Install::AfterVcpus(owner)) => {
                        assert_eq!(owner, driver);
                        break;
                    }
                    (_, Install::Entry) => panic!("guest entered during platform restore"),
                    _ => {}
                }
            }
            control.stop();
            release.send(()).unwrap();
        });

        assert!(entries.lock().unwrap().is_empty());
        assert!(
            !observed
                .try_iter()
                .any(|event| matches!(event, Install::Entry))
        );
    }
}

#[test]
fn run_reports_install_failures_wakes_pause_waiters_and_joins_every_started_vcpu() {
    use boxlite_hypervisor::Error as HostError;

    for injected in [
        Failure::BeforeVcpus,
        Failure::AfterVcpus,
        Failure::PlatformPanic,
        Failure::CreateCpu,
        Failure::RestoreRegs,
        Failure::NotifyStopped,
        Failure::InitialPark,
        Failure::CpuPanic,
    ] {
        let (backend, observed) = backend(injected);
        let calls = backend.inner.log();
        let entries = backend.inner.entries();
        let create_attempts = Arc::clone(&backend.create_attempts);
        let ram = ram();
        let backing = Arc::downgrade(ram.boot_memory());
        let mut vm = Vm::with_restored_ram(ram, machine(COUNT), || Ok(backend)).unwrap();
        let control = vm.control();
        control.request_pause().unwrap();
        let error = thread::scope(|scope| {
            let (ready, started) = mpsc::channel();
            let (reply, result) = mpsc::channel();
            let control = &control;
            scope.spawn(move || {
                ready.send(()).unwrap();
                reply
                    .send(control.wait_paused(Duration::from_secs(30)))
                    .unwrap();
            });
            started.recv_timeout(WAIT).unwrap();
            let driver = scope.spawn(|| vm.run());
            let _stop = StopOnDrop(control);
            assert!(
                matches!(
                    result.recv_timeout(WAIT).unwrap(),
                    Err(Error::Control {
                        operation: "wait_paused",
                        reason: ControlReason::TerminalOutcome,
                    })
                ),
                "{injected:?}"
            );
            driver.join().unwrap().unwrap_err()
        });
        assert_eq!(control.status(), VmStatus::Exited);
        assert!(matches!(vm.run(), Err(Error::AlreadyRan)));
        assert!(entries.lock().unwrap().is_empty(), "{injected:?}");
        let events: Vec<_> = observed.try_iter().collect();
        assert!(!events.iter().any(|event| matches!(event, Install::Entry)));
        assert_eq!(
            events
                .iter()
                .any(|event| matches!(event, Install::AfterVcpus(_))),
            matches!(injected, Failure::AfterVcpus | Failure::InitialPark)
        );

        let expected_drops: &[u32] = match (&error, injected) {
            (
                Error::Hypervisor(HostError::VmState {
                    operation: "restore before vCPUs",
                    source,
                }),
                Failure::BeforeVcpus,
            ) if source.to_string() == "injected install failure" => {
                assert!(matches!(events.as_slice(), [Install::BeforeVcpus(_)]));
                assert_eq!(create_attempts.load(Ordering::SeqCst), 0);
                &[]
            }
            (
                Error::Hypervisor(HostError::VmState {
                    operation: "restore after vCPUs",
                    source,
                }),
                Failure::AfterVcpus,
            ) if source.to_string() == "injected install failure" => &[0, 1, 2],
            (Error::Snapshot(source), Failure::PlatformPanic)
                if source.to_string() == "platform restore panicked" =>
            {
                &[]
            }
            (Error::Hypervisor(HostError::CreateVcpu { id: 1, source }), Failure::CreateCpu)
                if source.to_string() == "injected install failure" =>
            {
                &[0, 2]
            }
            (
                Error::Hypervisor(HostError::ConfigureVcpu {
                    id: 1,
                    operation: "restore CPU state",
                    source,
                }),
                Failure::RestoreRegs,
            )
            | (
                Error::Hypervisor(HostError::ConfigureVcpu {
                    id: 1,
                    operation: "notify guest stopped",
                    source,
                }),
                Failure::InitialPark | Failure::NotifyStopped,
            ) if source.to_string() == "injected install failure" => &[0, 1, 2],
            (Error::VcpuPanicked { vcpu: 1 }, Failure::CpuPanic) => &[0, 1, 2],
            _ => panic!("unexpected error for {injected:?}: {error:?}"),
        };
        let mut dropped: Vec<_> = calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| match call {
                Call::DropVcpu { id } => Some(*id),
                _ => None,
            })
            .collect();
        dropped.sort_unstable();
        assert_eq!(dropped, expected_drops);
        assert!(backing.upgrade().is_some());
        assert!(
            !calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| matches!(call, Call::Unmap { .. }))
        );

        drop(vm);
        assert!(backing.upgrade().is_none(), "{injected:?}");
        assert!(matches!(
            calls.lock().unwrap().last(),
            Some(Call::Unmap { .. })
        ));
    }
}

fn flat_config(vcpu_count: u8, memory_mib: u32) -> VmConfig {
    VmConfig {
        vcpu_count,
        memory_mib,
        kernel: "unused".into(),
        cmdline: String::new(),
        initramfs: None,
        disks: vec![],
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 0,
    }
}

fn flat_vm(vcpu_count: u8, program: &[u8]) -> Vm<KvmVm> {
    Vm::with_backend(
        flat_config(vcpu_count, 1),
        KvmVm::new,
        |ram, _| Ok(crate::flat_guest::load(ram.boot_memory(), program)),
        |_, _| Ok(()),
    )
    .unwrap()
}

// inc dword [0x8000]; jmp back, using the flat guest's identity mapping.
const INCREMENT: &[u8] = &[0xff, 0x05, 0x00, 0x80, 0x00, 0x00, 0xeb, 0xf8];

struct SnapshotFiles {
    state: PathBuf,
    memory: PathBuf,
}

impl SnapshotFiles {
    fn new(dir: &Path, name: &str) -> Self {
        let base = dir.join(name);
        Self {
            state: base.with_extension("state"),
            memory: base.with_extension("memory"),
        }
    }

    fn remove(&self) {
        fs::remove_file(&self.state).unwrap();
        fs::remove_file(&self.memory).unwrap();
    }
}

fn export_after_progress(
    control: &VmControl,
    files: &SnapshotFiles,
    timeout: Duration,
    mut progressed: impl FnMut(&Path) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        control.resume().unwrap();
        thread::sleep(Duration::from_millis(10));
        control.request_pause().unwrap();
        control.wait_paused(WAIT).unwrap();
        control.export(&files.state, &files.memory).unwrap();
        if progressed(&files.memory) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "guest counters did not advance for {}",
            files.memory.display()
        );
        files.remove();
    }
}

#[test]
#[ignore = "requires /dev/kvm"]
fn kvm_export_restores_and_resumes() {
    let mut source_vm = flat_vm(1, &[0xeb, 0xfe]);
    let dir = tempfile::tempdir().unwrap();
    let files = SnapshotFiles::new(dir.path(), "source");
    drive(&mut source_vm, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control.export(&files.state, &files.memory).unwrap();
    });
    drop(source_vm);

    let header = Header::read(&mut File::open(&files.state).unwrap()).unwrap();
    assert_eq!(header.vcpus, 1);
    assert_eq!(header.ram_len, 1 << 20);
    let mut restored = Vm::from_state_device_less(&files.state, &files.memory).unwrap();
    drive(&mut restored, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control.resume().unwrap();
        assert_eq!(control.status(), VmStatus::Running);
    });
}

#[test]
#[ignore = "requires /dev/kvm"]
fn kvm_export_destroy_restore_resume_continues_counter() {
    let mut source_vm = flat_vm(1, INCREMENT);
    let dir = tempfile::tempdir().unwrap();
    let source = SnapshotFiles::new(dir.path(), "source");
    let destination = SnapshotFiles::new(dir.path(), "destination");
    let resumed = SnapshotFiles::new(dir.path(), "resumed");
    drive(&mut source_vm, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        export_after_progress(control, &source, WAIT, |path| counter(path) > 0);
    });
    drop(source_vm);

    let saved = counter(&source.memory);
    let mut restored = Vm::from_state_device_less(&source.state, &source.memory).unwrap();
    drive(&mut restored, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control
            .export(&destination.state, &destination.memory)
            .unwrap();
        assert_eq!(counter(&destination.memory), saved);
        export_after_progress(control, &resumed, WAIT, |path| counter(path) > saved);
    });
}

#[test]
#[ignore = "requires /dev/kvm"]
fn kvm_split_ram_export_destroy_restore_resume_continues_both_counters() {
    use std::io::{Read, Seek, SeekFrom};

    use crate::{
        boot::{BOOT_LEAF, entry::long_mode_entry},
        flat_guest::CODE,
        x86_boot_layout::plan_boot_tables,
    };

    const MEMORY_MIB: u32 = 3073;
    const LOW_RAM_LEN: u64 = 3072 << 20;
    const RAM_LEN: u64 = (MEMORY_MIB as u64) << 20;
    const LOW_COUNTER: u32 = 0x8000;
    const HIGH_COUNTER: u64 = 0x1_0000_0000;
    const RELEASE: GuestAddress = GuestAddress(LOW_COUNTER as u64 + 4);
    const INITIAL: [u32; 2] = [0x1234_5678, 0x9abc_def0];

    let mut source_memory = None;
    let mut source_vm = Vm::with_backend(
        flat_config(1, MEMORY_MIB),
        KvmVm::new,
        |ram, _| {
            source_memory = Some(Arc::clone(ram.boot_memory()));
            // Park at the release byte after both initial increments. After
            // resume, each INC reads its saved counter and writes the next value.
            let mut program = vec![0xbf]; // mov edi, LOW_COUNTER
            program.extend_from_slice(&LOW_COUNTER.to_le_bytes());
            program.extend_from_slice(&[0x48, 0xbb]); // mov rbx, HIGH_COUNTER
            program.extend_from_slice(&HIGH_COUNTER.to_le_bytes());
            program.extend_from_slice(&[
                0xff, 0x07, // inc dword [rdi]
                0xff, 0x03, // inc dword [rbx]
                0x80, 0x7f, 0x04, 0x00, // wait: cmp byte [rdi + 4], 0
                0x74, 0xfa, // je wait
                0xff, 0x07, // inc dword [rdi]
                0xff, 0x03, // inc dword [rbx]
                0xeb, 0xfe, // jmp $ (keep the final counters stable)
            ]);
            let memory = ram.boot_memory().as_ref();
            memory
                .write_obj(INITIAL[0], GuestAddress(u64::from(LOW_COUNTER)))
                .unwrap();
            memory
                .write_obj(INITIAL[1], GuestAddress(HIGH_COUNTER))
                .unwrap();
            memory.write_slice(&program, GuestAddress(CODE)).unwrap();
            let ranges: Vec<_> = ram.ranges().collect();
            let plan = plan_boot_tables(
                &ranges,
                (CODE, CODE + program.len() as u64),
                None,
                BOOT_LEAF,
            )
            .unwrap();
            Ok(long_mode_entry(memory, CODE, 0, &plan).unwrap())
        },
        |_, _| Ok(()),
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let files = SnapshotFiles::new(dir.path(), "split-ram");
    let read_counters = |path: &Path| {
        let mut file = File::open(path).unwrap();
        assert_eq!(file.metadata().unwrap().len(), RAM_LEN);
        // Packed high RAM follows the low band directly in the memory file.
        [u64::from(LOW_COUNTER), LOW_RAM_LEN].map(|offset| {
            file.seek(SeekFrom::Start(offset)).unwrap();
            let mut bytes = [0; 4];
            file.read_exact(&mut bytes).unwrap();
            u32::from_le_bytes(bytes)
        })
    };

    let memory = source_memory.unwrap();
    let checkpoint = INITIAL.map(|value| value + 1);
    let timeout = Duration::from_secs(10);
    drive(&mut source_vm, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control.resume().unwrap();
        let deadline = Instant::now() + timeout;
        while memory.read_obj::<u32>(GuestAddress(HIGH_COUNTER)).unwrap() != checkpoint[1] {
            assert!(
                Instant::now() < deadline,
                "source guest missed its checkpoint"
            );
            thread::sleep(Duration::from_millis(10));
        }
        control.request_pause().unwrap();
        control.wait_paused(WAIT).unwrap();
        // The release byte takes effect when the restored vCPU resumes.
        memory.write_obj(1u8, RELEASE).unwrap();
        control.export(&files.state, &files.memory).unwrap();
        let header = Header::read(&mut File::open(&files.state).unwrap()).unwrap();
        assert_eq!(header.ram_len, RAM_LEN);
        assert_eq!(
            read_counters(&files.memory),
            checkpoint,
            "packed source counters"
        );
    });
    drop(memory);
    drop(source_vm);

    let advanced = checkpoint.map(|value| value + 1);
    let mut restored = Vm::from_state_device_less(&files.state, &files.memory).unwrap();
    drive(&mut restored, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        files.remove();
        export_after_progress(control, &files, Duration::from_secs(120), |path| {
            let counters = read_counters(path);
            for ((counter, saved), next) in counters.into_iter().zip(checkpoint).zip(advanced) {
                assert!(
                    (saved..=next).contains(&counter),
                    "unexpected packed restored counter"
                );
            }
            counters == advanced
        });
    });
}

#[test]
#[ignore = "requires /dev/kvm"]
fn kvm_three_vcpu_export_destroy_restore_resume_preserves_worker_state() {
    // Only the BSP receives boot registers. APs wait for INIT/SIPI.
    let mut source_vm = flat_vm(3, INCREMENT);
    let dir = tempfile::tempdir().unwrap();
    let source = SnapshotFiles::new(dir.path(), "source");
    let destination = SnapshotFiles::new(dir.path(), "destination");
    let resumed = SnapshotFiles::new(dir.path(), "resumed");
    drive(&mut source_vm, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        export_after_progress(control, &source, WAIT, |path| counter(path) > 0);
    });
    drop(source_vm);

    let read_machine = |path: &Path| {
        let mut file = File::open(path).unwrap();
        let header = Header::read(&mut file).unwrap();
        assert_eq!(header.vcpus, 3);
        header.read_machine(&mut file).unwrap()
    };
    let before = read_machine(&source.state);
    // LAPIC IDs distinguish the APs even when their reset registers agree.
    for i in 0..3 {
        for j in i + 1..3 {
            assert_ne!(before.vcpus[i].state.lapic, before.vcpus[j].state.lapic);
        }
    }
    let saved = counter(&source.memory);
    let mut restored = Vm::from_state_device_less(&source.state, &source.memory).unwrap();
    drive(&mut restored, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control
            .export(&destination.state, &destination.memory)
            .unwrap();
        let after = read_machine(&destination.state);
        for (id, (before, after)) in before.vcpus.iter().zip(&after.vcpus).enumerate() {
            assert_eq!(before.id as usize, id);
            assert_eq!(after.id as usize, id);
            assert_eq!(before.state.regs, after.state.regs, "vCPU {id} registers");
            assert_eq!(before.state.sregs, after.state.sregs, "vCPU {id} sregs");
            assert_eq!(before.state.lapic, after.state.lapic, "vCPU {id} LAPIC");
            assert_eq!(before.state.cpuid, after.state.cpuid, "vCPU {id} CPUID");
            assert_eq!(before.state.mp_state, after.state.mp_state, "vCPU {id} MP");
        }
        assert_eq!(counter(&destination.memory), saved);
        export_after_progress(control, &resumed, WAIT, |path| counter(path) > saved);
    });
}

fn counter(path: &Path) -> u32 {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = File::open(path).unwrap();
    file.seek(SeekFrom::Start(0x8000)).unwrap();
    let mut bytes = [0; 4];
    file.read_exact(&mut bytes).unwrap();
    u32::from_le_bytes(bytes)
}

#[expect(
    clippy::duplicate_mod,
    reason = "Share boot fixtures without exposing private production test modules."
)]
#[path = "../boot/initramfs.rs"]
mod linux_initramfs;

fn linux_snapshot(files: &SnapshotFiles) -> (MachineState, Vec<u8>) {
    let mut file = File::open(&files.state).unwrap();
    let header = Header::read(&mut file).unwrap();
    let machine = header.read_machine(&mut file).unwrap();
    let ram = fs::read(&files.memory).unwrap();
    assert_eq!(ram.len() as u64, header.ram_len);
    (machine, ram)
}

/// APIC_TMCCT is a 32-bit countdown derived by KVM from host time, even while
/// Paused. Its entire four bytes are excluded on both sides of comparisons.
/// Initial count (0x380) and LVT timer (0x320) remain compared, preserving guest
/// timer reprogramming signals.
const APIC_TMCCT: std::ops::RangeInclusive<usize> = 0x390..=0x393;

/// Compare all LAPIC bytes except the four-byte APIC_TMCCT derived from host
/// time. Initial count and LVT timer still detect guest timer reprogramming;
/// PPR and the reserved bytes after APIC_TMCCT remain strictly compared here.
fn lapic_timer_state_changed(before: &[i8; 1024], after: &[i8; 1024]) -> bool {
    before
        .iter()
        .zip(after)
        .enumerate()
        .any(|(offset, (before, after))| !APIC_TMCCT.contains(&offset) && before != after)
}

fn linux_timer_changed(before: &MachineState, after: &MachineState) -> bool {
    // Linux uses TSC-deadline mode on capable hosts, otherwise LAPIC counters.
    // Unlike TSC/KVM clock reads, reprogramming this MSR requires guest activity.
    let deadline = |machine: &MachineState| {
        machine.vcpus[0]
            .state
            .msrs
            .iter()
            .find(|msr| msr.index == 0x6e0) // IA32_TSC_DEADLINE
            .map(|msr| msr.data)
    };
    lapic_timer_state_changed(
        &before.vcpus[0].state.lapic.regs,
        &after.vcpus[0].state.lapic.regs,
    ) || deadline(before) != deadline(after)
}

/// Returns Paused, after observed progress, or fails at the deadline.
fn linux_wait_for_progress(
    control: &VmControl,
    before: &(MachineState, Vec<u8>),
    files: &SnapshotFiles,
    timeout: Duration,
    wait_for_init: bool,
) -> (MachineState, Vec<u8>) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "Linux guest progress timed out (wait_for_init={wait_for_init})"
        );
        control.resume().unwrap();
        thread::sleep(Duration::from_millis(200));
        control.request_pause().unwrap();
        control.wait_paused(WAIT).unwrap();
        control.export(&files.state, &files.memory).unwrap();
        let after = linux_snapshot(files);
        files.remove();
        let ready = !wait_for_init
            || String::from_utf8_lossy(&after.1).contains("Run /init as init process");
        if ready && before.1 != after.1 && linux_timer_changed(&before.0, &after.0) {
            let changed = before
                .1
                .chunks(4096)
                .zip(after.1.chunks(4096))
                .filter(|(a, b)| a != b)
                .map(|(a, b)| a.iter().zip(b).filter(|(a, b)| a != b).count())
                .sum::<usize>();
            eprintln!(
                "Linux progress: RAM changed bytes={changed}, timer state changed, wait_for_init={wait_for_init}"
            );
            return after;
        }
    }
}

/// PPR (0xA0) is KVM's derived shadow of the SDM max(TPR, ISRV) rule: retain
/// full TPR when its priority class is >= ISRV's, otherwise use ISRV & 0xF0.
/// KVM refreshes it on TPR/ISR changes, so KVM_GET_LAPIC can return a stale value:
/// a real failure differed only at 0xA0, with source PPR=0xE0 despite TPR=0x10
/// and an empty ISR (canonical PPR=0x10). Source PPR carries no guest state and
/// is excluded from comparison. KVM_SET_LAPIC recomputes PPR. This test allows
/// no vCPU guest entry before re-export, so restored PPR must be canonical.
///
/// APIC_TMCCT is a 32-bit countdown derived by KVM from host time. Its entire
/// four bytes are excluded on both sides. Initial count (0x380) and LVT timer
/// (0x320) remain compared to detect guest timer reprogramming; all remaining
/// bytes must match.
fn lapic_differences(
    expected: &[i8; 1024],
    actual: &[i8; 1024],
) -> std::result::Result<(), String> {
    let isrv = (0..256)
        .rev()
        .find(|&vector| {
            // Eight 32-bit ISR registers occupy 16-byte slots in the APIC page.
            let offset = 0x100 + (vector / 32) * 16 + (vector % 32) / 8;
            actual[offset] as u8 & (1 << (vector & 7)) != 0
        })
        .unwrap_or(0) as u8;
    let tpr = actual[0x80] as u8;
    let ppr = if tpr >> 4 >= isrv >> 4 {
        tpr
    } else {
        isrv & 0xF0
    };
    let mut differences = Vec::new();
    if actual[0xA0] as u8 != ppr {
        differences.push(format!(
            "0xA0 PPR: expected canonical {ppr:#04x}, actual {:#04x}",
            actual[0xA0] as u8
        ));
    }
    for (offset, (&expected, &actual)) in expected.iter().zip(actual).enumerate() {
        if offset == 0xA0 || APIC_TMCCT.contains(&offset) || expected == actual {
            continue;
        }
        let register = match offset {
            0x80 => "TPR",
            0x100..=0x17F => "ISR",
            0x180..=0x1FF => "TMR",
            0x200..=0x27F => "IRR",
            0x320 => "LVT timer",
            0x380 => "initial count",
            0x3E0 => "divide configuration",
            _ => "LAPIC",
        };
        differences.push(format!(
            "{offset:#05x} {register}: expected {:#04x}, actual {:#04x}",
            expected as u8, actual as u8
        ));
    }
    if differences.is_empty() {
        Ok(())
    } else {
        Err(differences.join("; "))
    }
}

#[test]
#[ignore = "requires Linux x86_64 with access to /dev/kvm"]
fn kvm_linux_device_less_export_destroy_restore_resume_makes_progress() {
    let dir = tempfile::tempdir().unwrap();
    let initramfs = dir.path().join("init.cpio");
    // /init repeatedly nanosleeps for 10 ms. No device, console, /dev/mem,
    // fixed physical address or host-side RAM writes provide the signal.
    #[rustfmt::skip]
    let init = linux_initramfs::static_program(&[
        0x68, 0x80, 0x96, 0x98, 0x00, // push 10000000 (tv_nsec)
        0x6a, 0x00,                   // push 0 (tv_sec)
        0x48, 0x89, 0xe7,             // again: mov rdi,rsp
        0x31, 0xf6,                   // xor esi,esi
        0xb8, 35, 0, 0, 0,            // mov eax,35 (nanosleep)
        0x0f, 0x05,                   // syscall
        0xeb, 0xf2,                   // jmp again
    ]);
    fs::write(&initramfs, linux_initramfs::newc_archive("init", &init)).unwrap();
    let mut source_vm = Vm::new_device_less(crate::VmConfig {
        vcpu_count: 1,
        memory_mib: 256,
        kernel: std::env::var_os("VMM_KERNEL")
            .expect("run make vmm:boot:host and set VMM_KERNEL to its vmlinux")
            .into(),
        cmdline: "console=null panic=0".into(),
        initramfs: Some(initramfs),
        disks: vec![],
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 0,
    })
    .unwrap();
    let scratch = SnapshotFiles::new(dir.path(), "scratch");
    let source = SnapshotFiles::new(dir.path(), "source");
    let before = drive(&mut source_vm, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control.export(&scratch.state, &scratch.memory).unwrap();
        let initial = linux_snapshot(&scratch);
        scratch.remove();
        let ready =
            linux_wait_for_progress(control, &initial, &scratch, Duration::from_secs(30), true);
        drop(initial);
        // Require a second interval after Linux announces /init.
        let before = linux_wait_for_progress(control, &ready, &scratch, WAIT, false);
        drop(ready);
        control.export(&source.state, &source.memory).unwrap();
        let still = linux_snapshot(&source);
        assert!(before.1 == still.1, "RAM must be stable while Paused");
        assert!(
            !linux_timer_changed(&before.0, &still.0),
            "timer configuration changed without guest entry"
        );
        still
    });
    drop(source_vm);

    let mut restored = Vm::from_state_device_less(&source.state, &source.memory).unwrap();
    drive(&mut restored, true, |control, _| {
        control.wait_paused(WAIT).unwrap();
        control.export(&scratch.state, &scratch.memory).unwrap();
        let installed = linux_snapshot(&scratch);
        scratch.remove();
        // Installing KVM's wall-clock MSR can update its shared RAM page.
        assert_eq!(
            before.0.vcpus[0].state.regs,
            installed.0.vcpus[0].state.regs
        );
        if let Err(differences) = lapic_differences(
            &before.0.vcpus[0].state.lapic.regs,
            &installed.0.vcpus[0].state.lapic.regs,
        ) {
            panic!("restored LAPIC: {differences}");
        }
        assert_eq!(before.0.platform.irqchips, installed.0.platform.irqchips);
        let after = linux_wait_for_progress(control, &installed, &scratch, WAIT, false);
        assert!(before.1 != after.1);
        assert!(linux_timer_changed(&before.0, &after.0));
    });
}

#[derive(Clone, Default)]
struct SerialSink(Arc<Mutex<Vec<u8>>>);

impl SerialSink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl io::Write for SerialSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn blk_snapshot_raw_bytes(sectors: u64) -> Vec<u8> {
    let mut image = vec![0u8; (sectors * 512) as usize];
    image[..8].copy_from_slice(b"BLKEXP01");
    let entry = &mut image[446..462];
    entry[4] = 0x83;
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    entry[12..16].copy_from_slice(&((sectors - 1) as u32).to_le_bytes());
    image[510] = 0x55;
    image[511] = 0xaa;
    image
}

fn read_disk_sector(path: &Path, format: crate::DiskFormat, offset: u64) -> Vec<u8> {
    use crate::virtio::blk::{
        VIRTIO_BLK_S_OK,
        backend::{DiskBackend, Request, RequestKind, SubmitOutcome},
        imago::ImagoBackend,
    };
    let mut backend = ImagoBackend::open(path, format, true).unwrap();
    let request = Request {
        kind: RequestKind::In {
            offset,
            buf: vec![0u8; 512],
        },
    };
    let SubmitOutcome::Done(completed) = backend.submit(0, request) else {
        panic!("imago backend completes inline");
    };
    assert_eq!(completed.status, VIRTIO_BLK_S_OK);
    let RequestKind::In { buf, .. } = completed.request.kind else {
        panic!("expected read completion");
    };
    buf
}

fn highest_snap_tick(log: &str) -> Option<u64> {
    log.lines()
        .filter_map(|line| line.strip_prefix("SNAP_TICK "))
        .filter_map(|num| num.trim().parse::<u64>().ok())
        .max()
}

fn run_blk_snapshot_e2e(format: crate::DiskFormat, initially_paused: bool) {
    use imago::{
        FormatCreateBuilder, Storage, StorageCreateOptions, file::File as ImagoFile, qcow2::Qcow2,
    };

    const SECTORS: u64 = 2048;
    const E2E_WAIT: Duration = Duration::from_secs(30);

    let init_bin = fs::read(
        std::env::var_os("VMM_BLK_SNAPSHOT_INIT")
            .expect("use make test:integration:vmm:linux for VMM_BLK_SNAPSHOT_INIT"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let initramfs_path = dir.path().join("blk-snap-init.cpio");
    fs::write(
        &initramfs_path,
        linux_initramfs::newc_archive("init", &init_bin),
    )
    .unwrap();

    let (disk_src, disk_snap, backing_path) = match format {
        crate::DiskFormat::Raw => {
            let src = dir.path().join("disk-src.raw");
            let snap = dir.path().join("disk-snap.raw");
            fs::write(&src, blk_snapshot_raw_bytes(SECTORS)).unwrap();
            (src, snap, None)
        }
        crate::DiskFormat::Qcow2 => {
            let backing = dir.path().join("backing.raw");
            let src = dir.path().join("overlay-src.qcow2");
            let snap = dir.path().join("overlay-snap.qcow2");
            fs::write(&backing, blk_snapshot_raw_bytes(SECTORS)).unwrap();
            let file = ImagoFile::create_open(
                StorageCreateOptions::new()
                    .filename(&src)
                    .size(0)
                    .overwrite(true),
            )
            .unwrap();
            Qcow2::<ImagoFile>::create_builder(file)
                .size(SECTORS * 512)
                .backing("backing.raw".to_owned(), "raw".to_owned())
                .create()
                .unwrap();
            (src, snap, Some(backing))
        }
    };

    let source_log = SerialSink::default();
    let mut source_vm = Vm::new(
        VmConfig {
            vcpu_count: 1,
            memory_mib: 256,
            kernel: std::env::var_os("VMM_KERNEL")
                .expect("set VMM_KERNEL to vmlinux")
                .into(),
            cmdline: "console=ttyS0,115200n8 earlyprintk=serial,ttyS0,115200 quiet panic=0".into(),
            initramfs: Some(initramfs_path),
            disks: vec![crate::DiskConfig {
                block_id: "root".into(),
                path: disk_src.clone(),
                format,
                read_only: false,
            }],
            filesystem: None,
            vsock: None,
            network: None,
            virtio_console: false,
            hotplug_mib: 0,
        },
        Box::new(source_log.clone()),
    )
    .unwrap();

    let snap_files = SnapshotFiles::new(dir.path(), "blk-snap");
    let source_control = source_vm.control();
    let snap_tick = thread::scope(|scope| {
        let driver = scope.spawn(|| source_vm.run());
        let stop = StopOnDrop(&source_control);

        let deadline = Instant::now() + E2E_WAIT;
        while !(source_log.text().contains("SNAP_PHASE1_OK")
            && highest_snap_tick(&source_log.text()).is_some())
        {
            assert!(
                Instant::now() < deadline,
                "guest did not reach SNAP_TICK; log:\n{}",
                source_log.text()
            );
            thread::sleep(Duration::from_millis(10));
        }

        source_control.request_pause().unwrap();
        source_control.wait_paused(E2E_WAIT).unwrap();
        assert_eq!(source_control.status(), VmStatus::Paused);

        // Drain bytes already queued in the asynchronous ConsoleWorker before
        // checking that no further serial output is produced while paused.
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        let mut stable_rounds = 0u32;
        let mut paused_len = source_log.len();
        while stable_rounds < 2 && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(20));
            let current = source_log.len();
            if current == paused_len {
                stable_rounds += 1;
            } else {
                paused_len = current;
                stable_rounds = 0;
            }
        }
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            source_log.len(),
            paused_len,
            "serial output continued while paused"
        );

        source_control
            .export(&snap_files.state, &snap_files.memory)
            .unwrap();
        fs::copy(&disk_src, &disk_snap).unwrap();
        let tick_at_snap = highest_snap_tick(&source_log.text()).unwrap();

        source_control.resume().unwrap();
        let deadline = Instant::now() + E2E_WAIT;
        while highest_snap_tick(&source_log.text()).unwrap_or(0) <= tick_at_snap {
            assert!(
                Instant::now() < deadline,
                "source VM did not advance tick after resume; log:\n{}",
                source_log.text()
            );
            thread::sleep(Duration::from_millis(10));
        }

        drop(stop);
        assert_eq!(driver.join().unwrap().unwrap(), VmExit::StopRequested);
        tick_at_snap
    });
    drop(source_vm);

    let restored_log = SerialSink::default();
    let mut restored_vm = Vm::from_state(
        &snap_files.state,
        &snap_files.memory,
        crate::RestoreConfig {
            disks: vec![crate::DiskConfig {
                block_id: "root".into(),
                path: disk_snap.clone(),
                format,
                read_only: false,
            }],
        },
        Box::new(restored_log.clone()),
    )
    .unwrap();
    let restored_control = restored_vm.control();
    if initially_paused {
        restored_control.request_pause().unwrap();
    }

    let exit = thread::scope(|scope| {
        let driver = scope.spawn(|| restored_vm.run());
        let _stop = StopOnDrop(&restored_control);
        if initially_paused {
            restored_control.wait_paused(E2E_WAIT).unwrap();
            assert_eq!(restored_log.len(), 0, "guest ran before resume");
            restored_control.resume().unwrap();
        }
        let deadline = Instant::now() + E2E_WAIT;
        while !(restored_log.text().contains("SNAP_DONE")
            && restored_control.status() == VmStatus::Exited)
        {
            assert!(
                Instant::now() < deadline,
                "restored guest did not exit cleanly (tick_at_snap={snap_tick}, status={:?}); log:\n{}",
                restored_control.status(),
                restored_log.text()
            );
            thread::sleep(Duration::from_millis(10));
        }
        driver.join().unwrap().unwrap()
    });
    assert_eq!(exit, VmExit::GuestReset);
    let restored_text = restored_log.text();
    assert!(
        !restored_text.contains("SNAP_PHASE1_OK"),
        "restored guest replayed phase 1 instead of resuming:\n{restored_text}"
    );
    assert!(
        highest_snap_tick(&restored_text).unwrap_or(0) > snap_tick,
        "restored guest did not advance past snap_tick={snap_tick}:\n{restored_text}"
    );
    drop(restored_vm);

    let sec1 = read_disk_sector(&disk_snap, format, 512);
    assert!(sec1.iter().all(|&b| b == 0x5a), "sector 1 mismatch");
    let sec2 = read_disk_sector(&disk_snap, format, 1024);
    let final_tick = u64::from_le_bytes(sec2[..8].try_into().unwrap());
    assert_eq!(final_tick, 30);
    assert_eq!(sec2[8], (30u8) ^ 0xa5);

    if let Some(backing) = backing_path {
        let backing_sec1 = read_disk_sector(&backing, crate::DiskFormat::Raw, 512);
        assert!(
            backing_sec1.iter().all(|&b| b == 0),
            "qcow2 backing file was modified"
        );
    }
}

#[test]
#[ignore = "requires Linux x86_64 KVM, VMM_KERNEL and VMM_BLK_SNAPSHOT_INIT"]
fn kvm_linux_virtio_blk_raw_pause_export_resume_and_import() {
    run_blk_snapshot_e2e(crate::DiskFormat::Raw, true);
}

#[test]
#[ignore = "requires Linux x86_64 KVM, VMM_KERNEL and VMM_BLK_SNAPSHOT_INIT"]
fn kvm_linux_virtio_blk_qcow2_pause_export_resume_and_import() {
    run_blk_snapshot_e2e(crate::DiskFormat::Qcow2, false);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn highest_stress_seqs(log: &str) -> [Option<u64>; 4] {
    let mut seqs = [None; 4];
    for line in log.lines() {
        let Some(rest) = line.strip_prefix("STRESS ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let (Some(id_str), Some(seq_str), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(id), Ok(seq)) = (id_str.parse::<usize>(), seq_str.parse::<u64>())
            && id < 4
        {
            seqs[id] = Some(seqs[id].map_or(seq, |prev: u64| prev.max(seq)));
        }
    }
    seqs
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn wait_for_stress_seqs(
    log: &SerialSink,
    min_seqs: [u64; 4],
    timeout: Duration,
    phase: &str,
) -> [u64; 4] {
    let deadline = Instant::now() + timeout;
    loop {
        let text = log.text();
        assert!(
            !text.contains("SNAP_FAIL"),
            "{phase}: guest reported SNAP_FAIL; log:\n{text}"
        );
        let seqs = highest_stress_seqs(&text);
        if (0..4).all(|i| seqs[i].is_some_and(|s| s >= min_seqs[i])) {
            return seqs.map(|s| s.unwrap());
        }
        assert!(
            Instant::now() < deadline,
            "{phase}: timed out waiting for min_seqs={min_seqs:?}, got={seqs:?}; log:\n{text}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn verify_stress_disk(path: &Path, label: &str, seen_seqs: [u64; 4], snap_seqs: [u64; 4]) {
    let data = fs::read(path).unwrap();
    assert_eq!(data.len(), 2048 * 512, "{label}: unexpected disk size");
    for (id, (&seen, &snap)) in seen_seqs.iter().zip(snap_seqs.iter()).enumerate() {
        let offset = 4096 * (1 + id);
        let slot = &data[offset..offset + 4096];
        assert_eq!(&slot[..8], b"STRBLK01", "{label} worker {id}: bad magic");
        assert_eq!(
            u64::from_le_bytes(slot[8..16].try_into().unwrap()),
            id as u64,
            "{label} worker {id}: bad worker_id"
        );
        let seq = u64::from_le_bytes(slot[16..24].try_into().unwrap());
        let expected_fill = ((seq + (id as u64) * 31) & 0xff) as u8;
        assert!(
            slot[24..4088].iter().all(|&b| b == expected_fill),
            "{label} worker {id} seq={seq}: payload corruption"
        );
        let expected_csum =
            seq ^ ((id as u64).wrapping_mul(0x9e3779b97f4a7c15)) ^ 0xa55a5aa55aa5a55a;
        assert_eq!(
            u64::from_le_bytes(slot[4088..4096].try_into().unwrap()),
            expected_csum,
            "{label} worker {id} seq={seq}: bad checksum"
        );
        assert!(
            seen > snap,
            "{label} worker {id}: seen={seen} did not advance past snap={snap}"
        );
        assert!(
            seq >= seen,
            "{label} worker {id}: disk seq={seq} < seen={seen}"
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires Linux KVM, VMM_KERNEL, and VMM_BLK_SNAPSHOT_INIT"]
fn kvm_linux_virtio_blk_inflight_stress_pause_export_resume_and_import() {
    const SECTORS: u64 = 2048;
    const E2E_WAIT: Duration = Duration::from_secs(30);

    let init_bin = fs::read(
        std::env::var_os("VMM_BLK_SNAPSHOT_INIT")
            .expect("use make test:integration:vmm:linux for VMM_BLK_SNAPSHOT_INIT"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let initramfs_path = dir.path().join("blk-stress-init.cpio");
    fs::write(
        &initramfs_path,
        linux_initramfs::newc_archive("init", &init_bin),
    )
    .unwrap();

    let disk_src = dir.path().join("disk-src.raw");
    let disk_snap = dir.path().join("disk-snap.raw");
    let mut initial_disk = blk_snapshot_raw_bytes(SECTORS);
    initial_disk[..8].copy_from_slice(b"BLKSTR01");
    fs::write(&disk_src, initial_disk).unwrap();

    let source_log = SerialSink::default();
    let mut source_vm = Vm::new(
        VmConfig {
            vcpu_count: 2,
            memory_mib: 256,
            kernel: std::env::var_os("VMM_KERNEL")
                .expect("set VMM_KERNEL to vmlinux")
                .into(),
            cmdline: "console=ttyS0,115200n8 earlyprintk=serial,ttyS0,115200 quiet panic=0".into(),
            initramfs: Some(initramfs_path),
            disks: vec![crate::DiskConfig {
                block_id: "root".into(),
                path: disk_src.clone(),
                format: crate::DiskFormat::Raw,
                read_only: false,
            }],
            filesystem: None,
            vsock: None,
            network: None,
            virtio_console: false,
            hotplug_mib: 0,
        },
        Box::new(source_log.clone()),
    )
    .unwrap();

    let snap_files = SnapshotFiles::new(dir.path(), "blk-stress");
    let source_control = source_vm.control();
    let (snap_seq, source_seen) = thread::scope(|scope| {
        let driver = scope.spawn(|| source_vm.run());
        let stop = StopOnDrop(&source_control);

        // 1. Wait for all 4 workers to emit at least one STRESS line.
        wait_for_stress_seqs(&source_log, [1; 4], E2E_WAIT, "initial stress startup");

        // 2. First in-flight interrupt: pause -> resume, verify all 4 workers advance.
        source_control.request_pause().unwrap();
        source_control.wait_paused(E2E_WAIT).unwrap();
        assert_eq!(source_control.status(), VmStatus::Paused);
        let before_first_resume = highest_stress_seqs(&source_log.text()).map(|s| s.unwrap());
        source_control.resume().unwrap();
        wait_for_stress_seqs(
            &source_log,
            before_first_resume.map(|s| s + 1),
            E2E_WAIT,
            "first resume",
        );

        // 3. Second in-flight interrupt + export + disk fork.
        thread::sleep(Duration::from_millis(20));
        source_control.request_pause().unwrap();
        source_control.wait_paused(E2E_WAIT).unwrap();
        assert_eq!(source_control.status(), VmStatus::Paused);
        source_control
            .export(&snap_files.state, &snap_files.memory)
            .unwrap();
        fs::copy(&disk_src, &disk_snap).unwrap();

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        let mut stable_rounds = 0u32;
        let mut paused_len = source_log.len();
        while stable_rounds < 2 && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(20));
            let current = source_log.len();
            if current == paused_len {
                stable_rounds += 1;
            } else {
                paused_len = current;
                stable_rounds = 0;
            }
        }
        let snap_seq = highest_stress_seqs(&source_log.text()).map(|s| s.unwrap());

        // 4. Source VM resume verification (+64 rounds on original disk).
        source_control.resume().unwrap();
        let source_seen = wait_for_stress_seqs(
            &source_log,
            snap_seq.map(|s| s + 64),
            E2E_WAIT,
            "source resume",
        );

        drop(stop);
        assert_eq!(driver.join().unwrap().unwrap(), VmExit::StopRequested);
        (snap_seq, source_seen)
    });
    drop(source_vm);

    // 5. Forked VM import + resume verification (+128 rounds on forked disk).
    let restored_log = SerialSink::default();
    let mut restored_vm = Vm::from_state(
        &snap_files.state,
        &snap_files.memory,
        crate::RestoreConfig {
            disks: vec![crate::DiskConfig {
                block_id: "root".into(),
                path: disk_snap.clone(),
                format: crate::DiskFormat::Raw,
                read_only: false,
            }],
        },
        Box::new(restored_log.clone()),
    )
    .unwrap();
    let restored_control = restored_vm.control();
    let restored_seen = thread::scope(|scope| {
        let driver = scope.spawn(|| restored_vm.run());
        let stop = StopOnDrop(&restored_control);
        let restored_seen = wait_for_stress_seqs(
            &restored_log,
            snap_seq.map(|s| s + 128),
            E2E_WAIT,
            "restored resume",
        );
        drop(stop);
        assert_eq!(driver.join().unwrap().unwrap(), VmExit::StopRequested);
        restored_seen
    });
    drop(restored_vm);

    // 6. Host byte-level disk verification on both source and forked disks.
    verify_stress_disk(&disk_snap, "disk_snap", restored_seen, snap_seq);
    verify_stress_disk(&disk_src, "disk_src", source_seen, snap_seq);
}

#[test]
fn empty_device_snapshot_fails_against_non_empty_chipset() {
    use crate::bus::{BusDevice, SnapshotSupport};

    struct DummyStopped;
    impl BusDevice for DummyStopped {
        fn read(&mut self, _: u64, _: &mut [u8]) {}
        fn write(&mut self, _: u64, _: &[u8]) {}
        fn snapshot_support(&self) -> SnapshotSupport {
            SnapshotSupport::Stopped
        }
    }

    let (backend, _observed) = backend(Failure::None);
    let result = Vm::with_restored_ram_with_devices(
        ram(),
        machine(1),
        None,
        || Ok(backend),
        None,
        |chipset, _, _, _| {
            chipset.add("dummy", |_| Ok(DummyStopped))?;
            Ok(None)
        },
    );
    assert!(matches!(
        result,
        Err(Error::Snapshot(err)) if err.kind() == io::ErrorKind::InvalidData
    ));
}

#[test]
fn restore_config_validation_rejects_empty_duplicate_and_excess_disks() {
    use crate::{DiskConfig, DiskFormat, RestoreConfig, config::MAX_DISKS};

    let disk = |id: &str| DiskConfig {
        block_id: id.into(),
        path: "disk.raw".into(),
        format: DiskFormat::Raw,
        read_only: false,
    };

    assert!(matches!(
        RestoreConfig {
            disks: vec![disk("")],
        }
        .validate(),
        Err(Error::InvalidDiskId(_))
    ));
    assert!(matches!(
        RestoreConfig {
            disks: vec![disk("root"), disk("root")],
        }
        .validate(),
        Err(Error::InvalidDiskId(id)) if id == "root"
    ));
    assert!(matches!(
        RestoreConfig {
            disks: (0..=MAX_DISKS).map(|i| disk(&format!("d{i}"))).collect(),
        }
        .validate(),
        Err(Error::InvalidDiskCount(n)) if n == MAX_DISKS + 1
    ));
    RestoreConfig {
        disks: (0..MAX_DISKS).map(|i| disk(&format!("d{i}"))).collect(),
    }
    .validate()
    .unwrap();
}

#[test]
fn device_resume_failure_terminates_vm_and_fails_resume_caller() {
    use crate::bus::{BusDevice, DeviceSnapshot, SnapshotSupport};

    struct FailingResume;
    impl BusDevice for FailingResume {
        fn read(&mut self, _: u64, _: &mut [u8]) {}
        fn write(&mut self, _: u64, _: &[u8]) {}
        fn snapshot_support(&self) -> SnapshotSupport {
            SnapshotSupport::Stopped
        }
        fn pause(&mut self) -> crate::Result<()> {
            Ok(())
        }
        fn resume(&mut self) -> crate::Result<()> {
            Err(Error::Snapshot(io::Error::other("injected resume failure")))
        }
        fn save_state(&self) -> crate::Result<DeviceSnapshot> {
            Ok(DeviceSnapshot {
                format: 1,
                version: 1,
                payload: vec![],
            })
        }
        fn restore_state(&mut self, _: DeviceSnapshot) -> crate::Result<()> {
            Ok(())
        }
    }

    let mut vm = Vm::with_backend(
        VmConfig {
            vcpu_count: 1,
            memory_mib: 1,
            kernel: "unused".into(),
            cmdline: String::new(),
            initramfs: None,
            disks: vec![],
            filesystem: None,
            vsock: None,
            network: None,
            virtio_console: false,
            hotplug_mib: 0,
        },
        || Ok(MockVm::new()),
        |_, _| Ok(X86BootRegisters::default()),
        |chipset, _| chipset.add("failing-resume", |_| Ok(FailingResume)),
    )
    .unwrap();
    let control = vm.control();
    control.request_pause().unwrap();
    let (run_result, resume_result) = thread::scope(|scope| {
        let caller = scope.spawn(|| {
            control.wait_paused(WAIT).unwrap();
            control.resume()
        });
        let run_result = vm.run();
        (run_result, caller.join().unwrap())
    });
    assert!(matches!(run_result, Err(Error::Snapshot(_))));
    assert!(matches!(
        resume_result,
        Err(Error::Control {
            operation: "resume",
            reason: ControlReason::TerminalOutcome
        })
    ));
}

fn build_virtio_mem_v2_snapshot(
    hotplug_base: u64,
    queue_in_hotplug: bool,
    active: bool,
    include_legacy: bool,
) -> (Vec<u8>, Vec<u8>) {
    use crate::{
        bus::{DeviceSnapshot, NamedDeviceSnapshot},
        chipset::ChipsetBuilder,
        control::ControlRegistry,
        devices::{
            add_restorable_devices,
            console::{ConsoleWorker, DEFAULT_QUEUE_BYTES},
        },
        events::EventLoop,
        hotplug::{HotplugMemory, HotplugWindow},
        memory::GuestRam,
        snapshot::image::write_to,
        virtio::{
            DeviceContext,
            interrupt::MmioInterruptState,
            mmio::{MmioTransportState, QueueConfig},
            queue::QueueSnapshot,
            worker::VirtioWorkers,
        },
    };
    use vm_memory::GuestAddressSpace;

    let boot_len = 2 * (1 << 20);
    let ram = GuestRam::new(&[(GuestAddress(0), boot_len)]).unwrap();
    let window = HotplugWindow::plan(&[(GuestAddress(0), boot_len)], 128, 1 << 36, 16).unwrap();

    // Capture authentic snapshots for all restorable devices (legacy + balloon + virtio-mem).
    let mut devices = if include_legacy {
        let events = EventLoop::new().unwrap();
        let workers = VirtioWorkers::new(events.sender()).unwrap();
        let host = Arc::new(MockVm::new());
        let mut chipset_builder = ChipsetBuilder::new(host.clone(), events.sender());
        let mut controls = ControlRegistry::default();
        let (writer, _console_worker) =
            ConsoleWorker::spawn(Box::new(io::sink()), DEFAULT_QUEUE_BYTES).unwrap();
        add_restorable_devices(
            &mut chipset_builder,
            &mut DeviceContext {
                memory: ram.memory(),
                workers: &workers,
                controls: &mut controls,
            },
            &[],
            writer,
            &host,
            Some(window),
        )
        .unwrap();
        chipset_builder.build().unwrap().save_state().unwrap()
    } else {
        vec![NamedDeviceSnapshot {
            name: "virtio-mem".into(),
            state: DeviceSnapshot {
                format: 0,
                version: 0,
                payload: vec![],
            },
        }]
    };

    let mut hp = HotplugMemory::new(Arc::new(MockVm::new()), ram.memory().clone(), window);
    hp.plug(hp.blocks(hotplug_base, 1).unwrap()).unwrap();
    let hp_snap = hp.snapshot(128 << 20);

    // Place a split virtqueue either in hotplug RAM (hotplug_base) or boot RAM (0x10000).
    let q_base = if queue_in_hotplug {
        hotplug_base
    } else {
        0x10_000
    };
    let desc = q_base;
    let avail = q_base + 0x1000;
    let used = q_base + 0x2000;
    let view = ram.memory().memory();
    view.write_obj(0u16, GuestAddress(avail)).unwrap();
    view.write_obj(0u16, GuestAddress(avail + 2)).unwrap();
    view.write_obj(0u16, GuestAddress(used)).unwrap();
    view.write_obj(0u16, GuestAddress(used + 2)).unwrap();

    let mem_payload = if active {
        #[derive(serde::Serialize)]
        struct MemSnap {
            negotiated_features: u64,
            queue: QueueSnapshot,
        }
        Some(DeviceSnapshot {
            format: u32::from_le_bytes(*b"VMEM"),
            version: 1,
            payload: postcard::to_allocvec(&MemSnap {
                negotiated_features: 1 << 1,
                queue: QueueSnapshot {
                    max_size: 128,
                    size: 16,
                    ready: true,
                    desc_table: desc,
                    avail_ring: avail,
                    used_ring: used,
                    next_avail: 0,
                    next_used: 0,
                    event_idx_enabled: false,
                },
            })
            .unwrap(),
        })
    } else {
        None
    };

    let mmio_state = MmioTransportState {
        device_id: 24,
        device_features_sel: 0,
        driver_features_sel: 0,
        driver_features: if active { (1 << 32) | (1 << 1) } else { 0 },
        features_ok: active,
        active,
        queue_sel: 0,
        queues: vec![QueueConfig {
            size: 16,
            ready: u32::from(active),
            desc,
            avail,
            used,
        }],
        interrupt: MmioInterruptState {
            status: 0,
            device_status: if active { 0x0f } else { 0 },
            config_generation: 0,
        },
        pending_kicks: 0,
        device: mem_payload,
    };
    let mmio_snap = DeviceSnapshot {
        format: u32::from_le_bytes(*b"VMMI"),
        version: 1,
        payload: postcard::to_allocvec(&mmio_state).unwrap(),
    };
    devices
        .iter_mut()
        .find(|d| d.name == "virtio-mem")
        .unwrap()
        .state = mmio_snap;

    let mut m = machine(1);
    m.devices = devices;
    m.hotplug = Some(hp_snap.clone());
    let mut state = Vec::new();
    let mut memory = Vec::new();
    write_to(
        &mut state,
        &mut memory,
        1,
        &m.encode().unwrap(),
        &ram,
        Some(&hp_snap),
    )
    .unwrap();
    (state, memory)
}

#[test]
fn virtio_mem_restore_validates_memory_len_and_unmaps_on_chipset_failure() {
    use crate::{
        RestoreConfig,
        snapshot::restore::{from_readers, from_readers_with_devices},
    };

    let (state, memory) = build_virtio_mem_v2_snapshot(1 << 32, true, true, false);
    let cfg = RestoreConfig::default();

    // Device-less restore rejects hotplug v2 snapshots before prepare/allocation.
    let err = from_readers::<MockVm, fn() -> boxlite_hypervisor::Result<MockVm>>(
        &mut state.as_slice(),
        &mut memory.as_slice(),
        |_| panic!("device-less hotplug snapshot reached prepare"),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));

    // Wrong memory_len is rejected before prepare is called.
    let err = from_readers_with_devices::<MockVm, _>(
        &mut state.as_slice(),
        &mut memory.as_slice(),
        Some(memory.len() as u64 - 1),
        &cfg,
        Box::new(io::sink()),
        |_, _| -> crate::Result<fn() -> boxlite_hypervisor::Result<MockVm>> {
            panic!("memory_len mismatch reached prepare")
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));

    // Missing legacy device snapshots causes chipset.restore_state to fail,
    // and Vm::drop must unmap both boot RAM and the hotplug slot.
    let host = MockVm::new();
    let calls = host.log();
    let err = from_readers_with_devices(
        &mut state.as_slice(),
        &mut memory.as_slice(),
        Some(memory.len() as u64),
        &cfg,
        Box::new(io::sink()),
        |_, _| Ok(move || Ok(host)),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(_)));
    let log = calls.lock().unwrap();
    let maps = log.iter().filter(|c| matches!(c, Call::Map { .. })).count();
    let unmaps = log
        .iter()
        .filter(|c| matches!(c, Call::Unmap { .. }))
        .count();
    assert_eq!(maps, 2); // 1 boot RAM + 1 hotplug slot
    assert_eq!(unmaps, 2);

    // Non-file stream (memory_len: None) rejects v2 truncation and trailing bytes.
    let (trunc_backend, _) = backend(Failure::None);
    let err = from_readers_with_devices(
        &mut state.as_slice(),
        &mut &memory[..memory.len() - 1],
        None,
        &cfg,
        Box::new(io::sink()),
        |_, _| Ok(move || Ok(trunc_backend)),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::UnexpectedEof));

    let mut trailing_mem = memory.clone();
    trailing_mem.push(0);
    let (trail_backend, _) = backend(Failure::None);
    let err = from_readers_with_devices(
        &mut state.as_slice(),
        &mut trailing_mem.as_slice(),
        None,
        &cfg,
        Box::new(io::sink()),
        |_, _| Ok(move || Ok(trail_backend)),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Snapshot(e) if e.kind() == io::ErrorKind::InvalidData));
}

#[test]
fn virtio_mem_restore_supports_queues_in_hotplug_memory_and_gates_controls() {
    use crate::snapshot::restore::from_readers_with_devices;

    struct StopOnDrop(VmControl);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.stop();
        }
    }

    // 1. Inactive virtio-mem snapshot round-trips cleanly and keeps controls inactive.
    let (inactive_state, inactive_mem) = build_virtio_mem_v2_snapshot(1 << 32, false, false, true);
    let (inactive_backend, _inactive_obs) = backend(Failure::None);
    let mut restored_inactive = from_readers_with_devices(
        &mut inactive_state.as_slice(),
        &mut inactive_mem.as_slice(),
        Some(inactive_mem.len() as u64),
        &crate::RestoreConfig::default(),
        Box::new(io::sink()),
        |_, _| Ok(move || Ok(inactive_backend)),
    )
    .unwrap();
    let r_ctl = restored_inactive.control();
    assert_eq!(
        r_ctl.memory_status(WAIT).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    r_ctl.request_pause().unwrap();
    let runner = thread::spawn(move || restored_inactive.run());
    {
        let _guard = StopOnDrop(r_ctl.clone());
        r_ctl.wait_paused(WAIT).unwrap();
        assert_eq!(
            r_ctl.memory_status(WAIT).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        r_ctl.resume().unwrap();
        // Inactive virtio-mem has no active driver yet, so controls remain WouldBlock.
        assert_eq!(
            r_ctl.memory_status(WAIT).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    assert_eq!(runner.join().unwrap().unwrap(), VmExit::StopRequested);

    // 2. Active virtio-mem whose virtqueue resides inside hotplug RAM (1 << 32).
    let (active_state, active_mem) = build_virtio_mem_v2_snapshot(1 << 32, true, true, true);
    let (active_backend, _active_obs) = backend(Failure::None);
    let mut restored_active = from_readers_with_devices(
        &mut active_state.as_slice(),
        &mut active_mem.as_slice(),
        Some(active_mem.len() as u64),
        &crate::RestoreConfig::default(),
        Box::new(io::sink()),
        |_, _| Ok(move || Ok(active_backend)),
    )
    .unwrap();
    let a_ctl = restored_active.control();
    // Created state blocks controls immediately.
    assert_eq!(
        a_ctl.memory_status(WAIT).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    // Reserved pause keeps controls blocked until resume().
    a_ctl.request_pause().unwrap();
    let a_runner = thread::spawn(move || restored_active.run());
    {
        let _guard = StopOnDrop(a_ctl.clone());
        a_ctl.wait_paused(WAIT).unwrap();
        assert_eq!(
            a_ctl.memory_status(WAIT).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            a_ctl.set_memory_target_mib(128, WAIT).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        a_ctl.resume().unwrap();
        let deadline = Instant::now() + WAIT;
        let status = loop {
            match a_ctl.memory_status(WAIT) {
                Ok(s) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("unexpected memory_status error after resume: {e}"),
            }
        };
        assert_eq!(status.capacity_mib, 128);
        assert_eq!(status.requested_mib, 128);
        assert_eq!(status.plugged_mib, 2);
        assert_eq!(status.mapped_mib, 128);
    }
    assert_eq!(a_runner.join().unwrap().unwrap(), VmExit::StopRequested);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires Linux x86_64 KVM, a virtio-mem VMM_KERNEL and VMM_HOTPLUG_INIT"]
fn kvm_linux_virtio_mem_snapshot_restore_and_grow_shrink() {
    struct StopOnDrop(VmControl);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.stop();
        }
    }

    fn wait_for_marker(log: &SerialSink, marker: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let text = log.text();
            assert!(!text.contains("HOTPLUG_FAIL"), "{text}");
            if text.contains(marker) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {marker}; log:\n{text}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_status(
        ctl: &VmControl,
        timeout: Duration,
        check: impl Fn(crate::MemoryStatus) -> bool,
    ) -> crate::MemoryStatus {
        let deadline = Instant::now() + timeout;
        loop {
            match ctl.memory_status(Duration::from_secs(2)) {
                Ok(status) if check(status) => return status,
                Ok(status) if Instant::now() >= deadline => {
                    panic!("timed out waiting for memory status, last={status:?}");
                }
                Ok(_) => thread::sleep(Duration::from_millis(50)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("memory_status failed: {e}"),
            }
        }
    }

    let init = fs::read(
        std::env::var_os("VMM_HOTPLUG_INIT")
            .expect("use make test:integration:vmm:linux for the guest init"),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let initramfs = dir.path().join("hotplug-snapshot.cpio");
    fs::write(&initramfs, linux_initramfs::newc_archive("init", &init)).unwrap();
    let log = SerialSink::default();
    let config = VmConfig {
        vcpu_count: 1,
        memory_mib: 256,
        kernel: std::env::var_os("VMM_KERNEL")
            .expect("run make vmm:boot:host and set VMM_KERNEL to its vmlinux")
            .into(),
        cmdline: "console=ttyS0,115200n8 earlyprintk=serial,ttyS0,115200 panic=-1 -- --hotplug-snapshot-test".into(),
        initramfs: Some(initramfs),
        disks: vec![],
        filesystem: None,
        vsock: None,
        network: None,
        virtio_console: false,
        hotplug_mib: 1024,
    };

    let mut vm = Vm::new(config, Box::new(log.clone())).unwrap();
    let ctl = vm.control();
    let state_path = dir.path().join("state");
    let memory_path = dir.path().join("memory");

    let sp = state_path.clone();
    let mp = memory_path.clone();
    let log_src = log.clone();
    let src_driver = thread::spawn(move || {
        let _guard = StopOnDrop(ctl.clone());
        let timeout = Duration::from_secs(2);
        let phase_wait = Duration::from_secs(60);
        wait_for_marker(&log_src, "HOTPLUG_BASE", phase_wait);
        let target_deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match ctl.set_memory_target_mib(512, timeout) {
                Ok(()) => break,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        && Instant::now() < target_deadline =>
                {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("set_memory_target_mib(512): {e}"),
            }
        }
        wait_for_marker(&log_src, "HOTPLUG_READY", phase_wait);
        // Wait for the guest to finish plugging all 512 MiB before pausing.
        wait_for_status(&ctl, phase_wait, |s| s.plugged_mib == 512);

        ctl.request_pause().unwrap();
        ctl.wait_paused(Duration::from_secs(10)).unwrap();
        assert_eq!(
            ctl.memory_status(timeout).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            ctl.set_memory_target_mib(768, timeout).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        ctl.export(&sp, &mp).unwrap();
        assert_eq!(fs::metadata(&mp).unwrap().len(), (256u64 + 512) << 20);

        ctl.resume().unwrap();
        ctl.set_memory_target_mib(768, timeout).unwrap();
        wait_for_marker(&log_src, "HOTPLUG_USED", phase_wait);
        ctl.set_memory_target_mib(256, timeout).unwrap();
        wait_for_marker(&log_src, "HOTPLUG_GUEST_OK", phase_wait);
        wait_for_status(&ctl, phase_wait, |s| {
            s.plugged_mib == 256 && s.mapped_mib == 256
        });
    });
    assert_eq!(vm.run().unwrap(), VmExit::StopRequested, "{}", log.text());
    src_driver.join().unwrap();
    drop(vm);

    // Cold restore into a fresh VM.
    let restored_log = SerialSink::default();
    let mut restored = Vm::from_state(
        &state_path,
        &memory_path,
        crate::RestoreConfig::default(),
        Box::new(restored_log.clone()),
    )
    .unwrap();
    let r_ctl = restored.control();
    assert_eq!(
        r_ctl
            .memory_status(Duration::from_secs(2))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    let log_dst = restored_log.clone();
    let dst_driver = thread::spawn(move || {
        let _guard = StopOnDrop(r_ctl.clone());
        let timeout = Duration::from_secs(2);
        let phase_wait = Duration::from_secs(60);
        let status = wait_for_status(&r_ctl, Duration::from_secs(10), |_| true);
        assert_eq!(status.capacity_mib, 1024);
        assert_eq!(status.requested_mib, 512);
        assert_eq!(status.plugged_mib, 512);
        assert_eq!(status.mapped_mib, 512);
        r_ctl.set_memory_target_mib(768, timeout).unwrap();
        wait_for_marker(&log_dst, "HOTPLUG_USED", phase_wait);
        r_ctl.set_memory_target_mib(256, timeout).unwrap();
        wait_for_marker(&log_dst, "HOTPLUG_GUEST_OK", phase_wait);
        wait_for_status(&r_ctl, phase_wait, |s| {
            s.plugged_mib == 256 && s.mapped_mib == 256
        });
    });
    assert_eq!(
        restored.run().unwrap(),
        VmExit::StopRequested,
        "{}",
        restored_log.text()
    );
    dst_driver.join().unwrap();
}
