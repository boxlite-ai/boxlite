//! Serialized VM pause/save/resume state machine owned by a single shim.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::vmstate_capture_path;
use crate::vmm::vmm_socket::{ControlError as Error, VmCommand, VmReply};

const TEMP_VMSTATE_FILENAME: &str = ".vmstate.krun.tmp";

pub(crate) trait Vm: Send + 'static {
    /// Success means CPUs stopped and disk writes drained. A recoverable
    /// error guarantees the VM is running. Ambiguity must be ShimShutdown.
    fn pause(&mut self) -> Result<(), Error>;
    /// Write VM state to this fresh temporary path without resuming the VM.
    fn save_vm_state(&mut self, path: &Path) -> Result<(), Error>;
    fn resume(&mut self) -> Result<(), Error>;
}

pub(crate) struct Owner<V>(Mutex<Executor<V>>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Paused,
    Terminated,
}

struct Executor<V> {
    vm: V,
    tmp_dir: PathBuf,
    state: State,
}

struct AbortOnUnwind(bool);

impl AbortOnUnwind {
    fn new() -> Self {
        Self(true)
    }

    fn disarm(mut self) {
        self.0 = false;
    }
}

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        if self.0 {
            std::process::abort();
        }
    }
}

fn run_unguarded<T>(f: impl FnOnce() -> T) -> T {
    let guard = AbortOnUnwind::new();
    let out = f();
    guard.disarm();
    out
}

fn rejected() -> Error {
    Error::InvalidInput("stale or out-of-order VM operation".into())
}

fn failed(err: io::Error) -> Error {
    Error::Failed(err.to_string())
}

fn validate_tmp_dir(path: &Path) -> io::Result<()> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other("untrusted VM control directory"));
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::InvalidInput(
            "vmstate capture path must not be a symlink".into(),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(failed(err)),
    }
}

fn remove_file_ignore_not_found(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

impl<V: Vm> Owner<V> {
    pub(crate) fn new(vm: V, tmp_dir: PathBuf) -> Self {
        Self(Mutex::new(Executor {
            vm,
            tmp_dir,
            state: State::Running,
        }))
    }

    pub(crate) fn execute(&self, command: VmCommand) -> Result<VmReply, Error> {
        let mut owner = self.0.try_lock().map_err(|_| rejected())?;
        match (owner.state, command) {
            (State::Terminated, _) => Err(rejected()),
            (State::Running, VmCommand::Pause) => match run_unguarded(|| owner.vm.pause()) {
                Ok(()) => {
                    owner.state = State::Paused;
                    Ok(VmReply::Paused)
                }
                Err(Error::ShimShutdown(msg)) => {
                    owner.state = State::Terminated;
                    Err(Error::ShimShutdown(msg))
                }
                Err(err) => Err(err),
            },
            (State::Paused, VmCommand::Save) => {
                validate_tmp_dir(&owner.tmp_dir).map_err(failed)?;
                let slot_path = vmstate_capture_path(&owner.tmp_dir);
                let temp_path = owner.tmp_dir.join(TEMP_VMSTATE_FILENAME);
                reject_symlink(&slot_path)?;
                reject_symlink(&temp_path)?;
                remove_file_ignore_not_found(&temp_path).map_err(failed)?;
                ignore_sigxfsz()?;
                match run_unguarded(|| owner.vm.save_vm_state(&temp_path)) {
                    Ok(()) => {
                        if let Err(err) = fs::rename(&temp_path, &slot_path) {
                            let _ = fs::remove_file(&temp_path);
                            return Err(failed(err));
                        }
                        Ok(VmReply::Saved)
                    }
                    Err(Error::ShimShutdown(msg)) => {
                        let _ = fs::remove_file(&temp_path);
                        owner.state = State::Terminated;
                        Err(Error::ShimShutdown(msg))
                    }
                    Err(err) => {
                        let _ = fs::remove_file(&temp_path);
                        Err(err)
                    }
                }
            }
            (State::Paused, VmCommand::Resume) => match run_unguarded(|| owner.vm.resume()) {
                Ok(()) => {
                    owner.state = State::Running;
                    Ok(VmReply::Resumed)
                }
                Err(err) => {
                    owner.state = State::Terminated;
                    Err(Error::ShimShutdown(err.to_string()))
                }
            },
            _ => Err(rejected()),
        }
    }
}

fn ignore_sigxfsz() -> Result<(), Error> {
    static IGNORED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // SAFETY: process-wide shim policy makes oversized writes report EFBIG.
    if *IGNORED
        .get_or_init(|| unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) != libc::SIG_ERR })
    {
        Ok(())
    } else {
        Err(Error::Failed(
            "could not establish VM save file limit handling".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::run_unguarded;

    #[test]
    fn abort_on_unwind_disarm_does_not_abort() {
        assert_eq!(run_unguarded(|| 42), 42);
    }
}
