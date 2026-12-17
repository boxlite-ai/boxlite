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

pub(crate) struct VmRegistration {
    pub kind: VmmKind,
    pub create: fn(InstanceSpec) -> VmmResult<Box<dyn VmInstance>>,
}

inventory::collect!(VmRegistration);

pub(crate) struct VmRun {
    instance: Box<dyn VmInstance>,
    socket: PathBuf,
    kind: VmmKind,
    controls: Controls,
}

impl VmRun {
    pub(crate) fn create(spec: InstanceSpec) -> VmmResult<Self> {
        let mut matches = inventory::iter::<VmRegistration>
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
        spec.validate_capabilities()?;
        let socket = resolve_vmm_paths(&spec)?.vmm_socket_path;
        Ok(Self {
            kind: factory.kind,
            instance: (factory.create)(spec)?,
            socket,
            controls: Controls::default(),
        })
    }

    pub(crate) fn stop_handle(&self) -> StopHandle {
        StopHandle(self.controls.state.clone())
    }

    pub(crate) fn run(self) -> VmmResult<VmExitReason> {
        let state = self.controls.state.clone();
        self.instance.run(RunContext::new(move |control| {
            Controls::register(&state, control, &self.socket, self.kind)
        }))
    }
}

#[derive(Default)]
struct Controls {
    state: Arc<Mutex<State>>,
}

impl Drop for Controls {
    fn drop(&mut self) {
        // Revoke access first. A call already holding a clone can finish.
        let previous = std::mem::replace(&mut *self.state.lock(), State::Exited);
        drop(previous);
    }
}

#[derive(Default)]
enum State {
    #[default]
    Waiting,
    PendingStop,
    Ready {
        control: Arc<dyn VmControl>,
        listener: Option<ControlListener>,
    },
    Exited,
}

#[derive(Clone, Default)]
pub(crate) struct StopHandle(Arc<Mutex<State>>);

impl StopHandle {
    pub(crate) fn stop(&self) -> VmmResult<()> {
        let control = match &mut *self.0.lock() {
            state @ (State::Waiting | State::PendingStop) => {
                *state = State::PendingStop;
                return Ok(());
            }
            State::Ready { control, .. } => control.clone(),
            State::Exited => return Err(VmmError::Unavailable(io::ErrorKind::NotConnected.into())),
        };
        control.stop()
    }
}

impl Controls {
    fn register(
        shared: &Arc<Mutex<State>>,
        control: Arc<dyn VmControl>,
        socket: &Path,
        kind: VmmKind,
    ) -> VmmResult<()> {
        let pending = {
            let mut state = shared.lock();
            if matches!(*state, State::Exited) {
                return Err(VmmError::Unavailable(io::ErrorKind::NotConnected.into()));
            }
            let pending = matches!(*state, State::PendingStop);
            *state = State::Ready {
                control: control.clone(),
                listener: None,
            };
            pending
        };
        if pending {
            control.stop()?;
        }
        let state = Arc::downgrade(shared);
        let listener = serve_control(socket, kind, move || match &*state.upgrade()?.lock() {
            State::Ready { control, .. } => Some(control.clone()),
            _ => None,
        });
        match listener {
            Ok(server) => {
                if let State::Ready { listener, .. } = &mut *shared.lock() {
                    *listener = Some(server);
                }
            }
            Err(error) => {
                tracing::warn!(%error, path = %socket.display(), "VMM control socket unavailable")
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/lifecycle.rs"]
mod tests;
