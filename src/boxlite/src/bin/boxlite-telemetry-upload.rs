//! One detached transfer. Never initialize a runtime or re-execute the host.
use std::{path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    let Some(home) = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return ExitCode::FAILURE;
    };
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|rt| rt.block_on(boxlite::telemetry::usage::send(&home)))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
