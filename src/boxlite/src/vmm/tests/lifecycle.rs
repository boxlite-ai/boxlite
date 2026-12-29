use super::*;
use crate::net::socket_path::BoxSockets;
use crate::vmm::VmmInstance;
use crate::vmm::vmm_socket::{self, ControlError, ControlOp, ControlReply, VmCommand, VmReply};
use std::{cell::Cell, sync::mpsc, thread, time::Duration};

const WAIT: Duration = Duration::from_secs(5);
const NATIVE: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));
const ENGINE: VmmKind = if NATIVE {
    VmmKind::Native
} else {
    VmmKind::Libkrun
};

fn spec() -> InstanceSpec {
    let mut spec = crate::vmm::tests::instance_spec();
    spec.engine = ENGINE;
    if NATIVE {
        spec.nested_virtualization = true;
        spec.guest_rootfs = None;
    }
    spec
}

struct Fake(Box<dyn FnOnce(RunContext) -> VmmResult<VmExitReason>>);

// The test factory runs on the calling thread. Taking the fixture also
// detects duplicate creation without sharing state across parallel tests.
thread_local! { static NEXT: Cell<Option<Fake>> = const { Cell::new(None) }; }

impl VmInstance for Fake {
    fn create(spec: InstanceSpec) -> VmmResult<Self> {
        assert_eq!(spec.engine, ENGINE);
        assert_eq!(spec.nested_virtualization, NATIVE);
        NEXT.take()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM).into())
    }

    fn run(self: Box<Self>, ctx: RunContext) -> VmmResult<VmExitReason> {
        (self.0)(ctx)
    }
}

fn create(spec: InstanceSpec) -> VmmResult<VmRun> {
    let factory = VmRegistration {
        kind: ENGINE,
        create: |spec| Ok(Box::new(Fake::create(spec)?)),
    };
    let duplicate = VmRegistration {
        kind: VmmKind::Firecracker,
        create: |_| panic!("duplicate factory ran"),
    };
    VmRun::from_registry(spec, [&factory, &duplicate, &duplicate])
}

#[test]
fn requires_one_matching_registration_and_valid_input() {
    let missing = if NATIVE {
        VmmKind::Libkrun
    } else {
        VmmKind::Native
    };
    let mut duplicate = spec();
    duplicate.engine = VmmKind::Firecracker;
    assert!(matches!(
        create(duplicate),
        Err(VmmError::Runtime(boxlite_shared::BoxliteError::Engine(_)))
    ));
    let mut absent = spec();
    absent.engine = missing;
    assert!(
        matches!(create(absent), Err(VmmError::Unsupported(id)) if id == missing.as_checkpoint_engine_id())
    );
    let mut input = spec();
    input.checkpoint_restore = Some(crate::vmm::CheckpointFiles::in_dir("checkpoint"));
    if NATIVE && cfg!(feature = "native") {
        // Nested checkpoint restore is valid on native Linux x86_64 and
        // reaches the test factory (which returns ENOMEM when NEXT is empty).
        assert!(
            matches!(create(input), Err(VmmError::Io(e)) if e.raw_os_error() == Some(libc::ENOMEM))
        );
    } else {
        assert!(matches!(create(input), Err(VmmError::Unsupported(_))));
    }
    let mut invalid = spec();
    invalid.cpus = Some(0);
    assert!(matches!(
        create(invalid),
        Err(VmmError::Runtime(
            boxlite_shared::BoxliteError::InvalidArgument(_)
        ))
    ));
}

#[test]
fn preserves_creation_error_and_optional_control() {
    assert!(
        matches!(create(spec()), Err(VmmError::Io(e)) if e.raw_os_error() == Some(libc::ENOMEM))
    );
    let (tx, rx) = mpsc::channel();
    NEXT.set(Some(Fake(Box::new(move |_| {
        tx.send(thread::current().id()).unwrap();
        Ok(VmExitReason::Unknown)
    }))));
    let vm = create(spec()).unwrap();
    assert_eq!(vm.run().unwrap(), VmExitReason::Unknown);
    assert_eq!(rx.try_recv().unwrap(), thread::current().id());
}

struct Control {
    stopped: mpsc::Sender<()>,
    pausing: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl VmControl for Control {
    fn stop(&self) -> VmmResult<()> {
        self.stopped.send(()).unwrap();
        Ok(())
    }

    fn pause(&self, _: Duration) -> VmmResult<()> {
        self.pausing.send(()).unwrap();
        self.release.lock().recv_timeout(WAIT).unwrap();
        Ok(())
    }
}

#[test]
fn stop_callback_is_accepted_only_while_a_control_is_registered() {
    let (stopped, requests) = mpsc::channel();
    let (registered, ready) = mpsc::channel();
    NEXT.set(Some(Fake(Box::new(move |ctx| {
        ctx.register_control(Arc::new(Control {
            stopped,
            pausing: mpsc::channel().0,
            release: Mutex::new(mpsc::channel().1),
        }))?;
        registered.send(()).unwrap();
        requests.recv_timeout(WAIT).unwrap();
        Ok(VmExitReason::StopRequested)
    }))));
    let instance = VmmInstance::new(create(spec()).unwrap());
    let stop = instance.stop_callback();
    assert!(!stop(), "the VM has not registered its control yet");

    thread::scope(|scope| {
        let signal = &stop;
        scope.spawn(move || {
            ready.recv_timeout(WAIT).unwrap();
            assert!(signal());
        });
        instance.enter().unwrap();
    });
    assert!(!stop(), "the run ended and revoked its control");
}

#[test]
fn listener_failure_keeps_stop_available_until_run_error() {
    let input = spec();
    let path = resolve_vmm_paths(&input).unwrap().vmm_socket_path;
    assert!(!path.parent().unwrap().exists());
    let (ready, registered) = mpsc::channel();
    let (stopped, rx) = mpsc::channel();
    let retained = Arc::new(Control {
        stopped,
        pausing: mpsc::channel().0,
        release: Mutex::new(mpsc::channel().1),
    });
    let control = retained.clone();
    NEXT.set(Some(Fake(Box::new(move |ctx| {
        ctx.register_control(control)?;
        ready.send(()).unwrap();
        rx.recv_timeout(WAIT).unwrap();
        Err(io::Error::from_raw_os_error(libc::EIO).into())
    }))));
    let vm = create(input).unwrap();
    let stop = vm.stop_handle();
    thread::scope(|scope| {
        let signal_stop = stop.clone();
        let signal = scope.spawn(move || {
            registered.recv_timeout(WAIT).unwrap();
            assert!(signal_stop.stop_if_ready().unwrap());
        });
        assert!(matches!(vm.run(), Err(VmmError::Io(e)) if e.raw_os_error() == Some(libc::EIO)));
        signal.join().unwrap();
    });
    assert!(!stop.stop_if_ready().unwrap());
    assert_eq!(Arc::strong_count(&retained), 1);
}

#[test]
fn stop_and_exit_are_independent_of_busy_socket_dispatch() {
    let input = spec();
    let dir = tempfile::tempdir().unwrap();
    let sockets = BoxSockets::new(&input.box_id, dir.path());
    sockets.ensure().unwrap();
    let (stopped, rx) = mpsc::channel();
    let (pausing, busy) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let retained = Arc::new(Control {
        stopped,
        pausing,
        release: Mutex::new(resume),
    });
    let control = retained.clone();
    let (ready, registered) = mpsc::channel();
    NEXT.set(Some(Fake(Box::new(move |ctx| {
        ctx.register_control(control)?;
        ready.send(()).unwrap();
        rx.recv_timeout(WAIT).unwrap();
        Ok(VmExitReason::StopRequested)
    }))));
    let vm = create(input).unwrap();
    let stop = vm.stop_handle();
    let pause = || {
        let op = ControlOp::Vm {
            command: VmCommand::Pause,
        };
        vmm_socket::exchange(&sockets.vmm_sock(), op, None, WAIT)
    };
    thread::scope(|scope| {
        let client = scope.spawn(move || {
            registered.recv_timeout(WAIT).unwrap();
            pause().unwrap().unwrap()
        });
        let signal = stop.clone();
        scope.spawn(move || {
            busy.recv_timeout(WAIT).unwrap();
            assert!(signal.stop_if_ready().unwrap());
        });
        assert_eq!(vm.run().unwrap(), VmExitReason::StopRequested);
        assert!(!stop.stop_if_ready().unwrap());
        release.send(()).unwrap();
        assert_eq!(client.join().unwrap(), ControlReply::Vm(VmReply::Paused));
    });
    assert!(matches!(pause(), Err(_) | Ok(Err(ControlError::Failed(_)))));
    sockets.remove();
    assert_eq!(Arc::strong_count(&retained), 1);
}

#[test]
fn retained_context_cannot_register_after_exit() {
    let (send, retained) = mpsc::channel();
    NEXT.set(Some(Fake(Box::new(move |ctx| {
        send.send(ctx).unwrap();
        Ok(VmExitReason::GuestShutdown)
    }))));
    let vm = create(spec()).unwrap();
    let stop = vm.stop_handle();
    vm.run().unwrap();
    let control = Arc::new(Control {
        stopped: mpsc::channel().0,
        pausing: mpsc::channel().0,
        release: Mutex::new(mpsc::channel().1),
    });
    let result = retained.try_recv().unwrap().register_control(control);
    assert!(matches!(result, Err(VmmError::Unavailable(_))));
    assert!(!stop.stop_if_ready().unwrap());
}

#[cfg(not(feature = "krun"))]
#[test]
fn production_registry_has_no_libkrun_without_feature() {
    let mut input = spec();
    input.engine = VmmKind::Libkrun;
    assert!(matches!(
        VmRun::create(input),
        Err(VmmError::Unsupported(_))
    ));
}

#[test]
fn signal_stop_only_dispatches_to_a_registered_control() {
    let controls = Controls::default();
    let state = controls.0.clone();
    let stop = StopHandle(state.clone());
    assert!(!stop.stop_if_ready().unwrap());
    let (stopped, rx) = mpsc::channel();
    let control = Arc::new(Control {
        stopped,
        pausing: mpsc::channel().0,
        release: Mutex::new(mpsc::channel().1),
    });
    let dir = tempfile::tempdir().unwrap();
    Controls::register(
        &state,
        control,
        &dir.path().join("vm.sock"),
        dir.path(),
        VmmKind::Libkrun,
    )
    .unwrap();
    assert!(rx.try_recv().is_err());
    assert!(stop.stop_if_ready().unwrap());
    rx.try_recv().unwrap();
    drop(controls);
    assert!(!stop.stop_if_ready().unwrap());
}
