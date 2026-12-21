//! Local recording and HTTP transfer run separately from the client.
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
        .and_then(|rt| {
            rt.block_on(async {
                if std::env::args_os()
                    .nth(2)
                    .is_some_and(|arg| arg == "--collect")
                {
                    boxlite::telemetry::usage::collect().await
                } else {
                    boxlite::telemetry::usage::send(&home).await
                }
            })
        }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
