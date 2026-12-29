//! Loopback OTLP/HTTP JSON sink for a short local debugging session.
#[path = "support/spans.rs"]
mod spans;
#[allow(dead_code)]
mod support;

use std::{env, fs::OpenOptions, io::Write};
use tokio::{net::TcpListener, sync::mpsc};

#[tokio::main]
async fn main() -> support::Result<()> {
    let path = env::args_os().nth(1).ok_or("usage: trace_file NEW_FILE")?;
    let listener = TcpListener::bind("127.0.0.1:4318").await?;
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.write(true).create_new(true).open(path)?;
    let (tx, mut rx) = mpsc::channel(64);
    eprintln!(
        "Listening on http://{}; press Ctrl-C to stop",
        listener.local_addr()?
    );
    tokio::spawn(support::receive(listener, tx));
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => { rx.close(); break; }
            Some(batch) = rx.recv() => {
                spans::write(&mut file, &batch)?;
                file.flush()?;
            }
        }
    }
    while let Some(batch) = rx.recv().await {
        spans::write(&mut file, &batch)?;
    }
    Ok(())
}
