//! Opt-in VM execution on the creating thread, with a separate stop path.
use super::{
    InstanceSpec, RunContext, VmControl, VmExitReason, VmInstance, VmmError, VmmKind, VmmResult,
    checkpoint::resolve_vmm_paths,
    vmm_socket::dispatch::{ControlListener, serve_control},
};
use parking_lot::Mutex;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(any(test, feature = "krun"))]
pub(crate) struct VmRegistration {
    pub kind: VmmKind,
    pub create: fn(InstanceSpec) -> VmmResult<Box<dyn VmInstance>>,
}

#[cfg(any(test, feature = "krun"))]
inventory::collect!(VmRegistration);

pub(crate) struct VmRun {
    instance: Box<dyn VmInstance>,
    socket: PathBuf,
    tmp_dir: PathBuf,
    kind: VmmKind,
    controls: Controls,
}

impl VmRun {
    #[cfg(any(test, feature = "krun"))]
    pub(crate) fn create(spec: InstanceSpec) -> VmmResult<Self> {
        Self::from_registry(spec, inventory::iter::<VmRegistration>)
    }

    pub(crate) fn create_with(
        spec: InstanceSpec,
        create: impl FnOnce(InstanceSpec) -> VmmResult<Box<dyn VmInstance>>,
    ) -> VmmResult<Self> {
        spec.validate_capabilities()?;
        let paths = resolve_vmm_paths(&spec)?;
        Ok(Self {
            kind: spec.engine,
            instance: create(spec)?,
            socket: paths.vmm_socket_path,
            tmp_dir: paths.box_tmp_dir,
            controls: Controls::default(),
        })
    }

    #[cfg(any(test, feature = "krun"))]
    fn from_registry<'a>(
        spec: InstanceSpec,
        entries: impl IntoIterator<Item = &'a VmRegistration>,
    ) -> VmmResult<Self> {
        let mut matches = entries
            .into_iter()
            .filter(|entry| entry.kind == spec.engine);
        let factory = matches
            .next()
            .ok_or(VmmError::Unsupported(spec.engine.as_checkpoint_engine_id()))?;
        if matches.next().is_some() {
            return Err(boxlite_shared::BoxliteError::Engine(format!(
                "multiple factories for {:?}",
                spec.engine
            ))
            .into());
        }
        Self::create_with(spec, factory.create)
    }

    pub(crate) fn stop_handle(&self) -> StopHandle {
        StopHandle(self.controls.0.clone())
    }

    pub(crate) fn run(self) -> VmmResult<VmExitReason> {
        let state = self.controls.0.clone();
        self.instance.run(RunContext::new(move |control| {
            Controls::register(&state, control, &self.socket, &self.tmp_dir, self.kind)
        }))
    }
}

#[derive(Default)]
struct Controls(Arc<Mutex<State>>);

impl Drop for Controls {
    fn drop(&mut self) {
        // Revoke access first. A call already holding a clone can finish.
        let previous = std::mem::replace(&mut *self.0.lock(), State::Exited);
        drop(previous);
    }
}

#[derive(Default)]
enum State {
    #[default]
    Waiting,
    Ready {
        control: Arc<dyn VmControl>,
        listener: Option<ControlListener>,
    },
    Exited,
}

#[derive(Clone, Default)]
pub(crate) struct StopHandle(Arc<Mutex<State>>);

impl StopHandle {
    /// Stops the VM when its control is registered and reports whether it was.
    ///
    /// A signal thread that cannot stop the VM keeps its own fallback instead
    /// of waiting for a control that may never come.
    pub(crate) fn stop_if_ready(&self) -> VmmResult<bool> {
        let control = match &*self.0.lock() {
            State::Ready { control, .. } => control.clone(),
            _ => return Ok(false),
        };
        control.stop()?;
        Ok(true)
    }
}

impl Controls {
    fn register(
        shared: &Arc<Mutex<State>>,
        control: Arc<dyn VmControl>,
        socket: &Path,
        tmp_dir: &Path,
        kind: VmmKind,
    ) -> VmmResult<()> {
        {
            let mut state = shared.lock();
            if matches!(*state, State::Exited) {
                return Err(VmmError::Unavailable(io::ErrorKind::NotConnected.into()));
            }
            *state = State::Ready {
                control,
                listener: None,
            };
        }
        let state = Arc::downgrade(shared);
        let server = serve_control(socket, tmp_dir, kind, move || {
            match &*state.upgrade()?.lock() {
                State::Ready { control, .. } => Some(control.clone()),
                _ => None,
            }
        })
        .inspect_err(|error| {
            tracing::warn!(%error, path = %socket.display(), "VMM control socket unavailable");
        });
        if let State::Ready { listener, .. } = &mut *shared.lock() {
            *listener = server.ok();
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/lifecycle.rs"]
mod tests;
