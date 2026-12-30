//! Entry point for the Boxlite guest agent.

#[cfg(not(target_os = "linux"))]
compile_error!("BoxLite guest is Linux-only; build with a Linux target");

#[cfg(all(target_os = "linux", feature = "integration-test-init", not(test)))]
#[path = "../tests/support/mount_init.rs"]
mod mount_test_init;

#[cfg(target_os = "linux")]
mod bootstrap;
#[cfg(target_os = "linux")]
mod ca_trust;
#[cfg(target_os = "linux")]
mod container;
#[cfg(target_os = "linux")]
mod cpus;
#[cfg(target_os = "linux")]
mod layout;
#[cfg(target_os = "linux")]
mod lifecycle;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod overlayfs;
#[cfg(target_os = "linux")]
mod reaper;
#[cfg(target_os = "linux")]
mod service;
#[cfg(target_os = "linux")]
mod storage;
#[cfg(target_os = "linux")]
mod sysctl;
#[cfg(all(test, target_os = "linux"))]
#[path = "tests/syscalls.rs"]
mod test_syscalls;

#[cfg(target_os = "linux")]
use boxlite_shared::errors::BoxliteResult;
#[cfg(target_os = "linux")]
use service::server::GuestServer;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::time::Instant;
#[cfg(target_os = "linux")]
use tracing::debug;

/// Boot timestamp, recorded only when console timing is enabled.
#[cfg(target_os = "linux")]
static BOOT_T0: OnceLock<Instant> = OnceLock::new();

#[cfg(target_os = "linux")]
pub(crate) fn boot_timing_enabled() -> bool {
    std::env::var_os("BOXLITE_GUEST_BOOT_TIMING").as_deref() == Some(std::ffi::OsStr::new("1"))
}

#[cfg(target_os = "linux")]
pub(crate) fn boot_timing_log(msg: impl std::fmt::Display) {
    if let Some(t0) = BOOT_T0.get() {
        eprintln!("[guest] T+{}ms: {msg}", t0.elapsed().as_millis());
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct GuestArgs {
    listen: String,
    notify: Option<String>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum ArgsAction {
    Run(GuestArgs),
    Help,
    Version,
}

#[cfg(target_os = "linux")]
impl GuestArgs {
    fn parse() -> Result<ArgsAction, String> {
        Self::parse_from(std::env::args_os().skip(1))
    }

    fn parse_from<I>(args: I) -> Result<ArgsAction, String>
    where
        I: IntoIterator<Item = std::ffi::OsString>,
    {
        let mut args = args.into_iter().peekable();
        let (mut listen, mut notify) = (None, None);
        while let Some(raw) = args.next() {
            let arg = raw
                .into_string()
                .map_err(|bad| format!("non-UTF-8 argument: {}", bad.to_string_lossy()))?;
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let slot = match (flag, value) {
                ("--help" | "-h", None) => return Ok(ArgsAction::Help),
                ("--version" | "-V", None) => return Ok(ArgsAction::Version),
                ("--listen" | "-l", _) => &mut listen,
                ("--notify" | "-n", _) => &mut notify,
                _ => return Err(format!("unknown argument: {arg}")),
            };
            if slot.is_some() {
                return Err(format!("duplicate argument: {flag}"));
            }
            let val = if let Some(v) = value {
                v.to_owned()
            } else {
                match args.peek() {
                    Some(next) => {
                        let next_str = next.to_str().ok_or_else(|| {
                            format!("non-UTF-8 argument: {}", next.to_string_lossy())
                        })?;
                        if next_str.starts_with('-') {
                            return Err(format!("{flag} requires a URI"));
                        }
                        args.next()
                            .expect("peeked element")
                            .into_string()
                            .expect("validated UTF-8")
                    }
                    None => return Err(format!("{flag} requires a URI")),
                }
            };
            if val.is_empty() {
                return Err(format!("{flag} requires a URI"));
            }
            *slot = Some(val);
        }
        Ok(ArgsAction::Run(Self {
            listen: listen.ok_or("--listen is required")?,
            notify,
        }))
    }
}

#[cfg(target_os = "linux")]
fn main() {
    #[cfg(all(feature = "integration-test-init", not(test)))]
    {
        mount_test_init::run();
    }

    lifecycle::install_panic_hook();
    if let Err(error) = run() {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "[guest] Error: {error:?}");
        lifecycle::exit(1);
    }
    lifecycle::exit(0);
}

#[cfg(target_os = "linux")]
fn run() -> BoxliteResult<()> {
    if boot_timing_enabled() {
        BOOT_T0
            .set(Instant::now())
            .expect("BOOT_T0 already initialized");
        eprintln!("[guest] T+0ms: agent starting");
    }

    let args = match GuestArgs::parse() {
        Ok(ArgsAction::Run(args)) => args,
        Ok(ArgsAction::Help) => {
            println!("Usage: boxlite-guest -l|--listen URI [-n|--notify URI]");
            lifecycle::exit(0);
        }
        Ok(ArgsAction::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            lifecycle::exit(0);
        }
        Err(error) => {
            eprintln!("[guest] Error: {error}. See --help for usage.");
            lifecycle::exit(2);
        }
    };
    let subscriber = tracing_subscriber::fmt()
        .with_target(true)
        .with_writer(std::io::stderr);
    let tracing_init = if std::env::var_os("RUST_LOG").is_some() {
        subscriber
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .try_init()
    } else {
        subscriber
            .with_max_level(tracing::level_filters::LevelFilter::WARN)
            .try_init()
    };
    if let Err(e) = tracing_init {
        eprintln!("[ERROR] Failed to initialize tracing: {e}");
    }
    boot_timing_log("tracing initialized");

    debug!("BoxLite Guest Agent starting");
    debug!(
        "Arguments parsed: listen={}, notify={:?}",
        args.listen, args.notify
    );

    // Native init supplies the mounts and defaults that init.krun provides
    // when the same binary runs as an ordinary process under libkrun.
    bootstrap::prepare()?;

    // Start zygote BEFORE tokio creates any threads.
    // The zygote builds container processes in a single-threaded context,
    // avoiding musl's __malloc_lock deadlock. See docs/contributing/investigations/concurrent-exec-deadlock.md
    use container::zygote::{Zygote, ZYGOTE};
    let zygote = Zygote::start()?;
    ZYGOTE.set(zygote).expect("zygote already initialized");
    boot_timing_log("zygote started");

    // With one schedulable CPU there is no parallelism to gain from a worker
    // pool. Blocking work can still use spawn_blocking on either runtime.
    let mut builder = if std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() == 1) {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    let rt = builder.enable_all().build().map_err(|e| {
        boxlite_shared::errors::BoxliteError::Internal(format!("tokio runtime: {e}"))
    })?;
    rt.block_on(async_main(args))
}

#[cfg(target_os = "linux")]
async fn async_main(args: GuestArgs) -> BoxliteResult<()> {
    // PID 1 already mounted these in bootstrap::prepare. Under libkrun,
    // ensure virtio-fs paths that need open-unlink-fstat are backed by tmpfs.
    if std::process::id() != 1 {
        mounts::mount_essential_tmpfs()?;
    }
    boot_timing_log("tmpfs mounted");

    // Install the child-reaper before serving: one waitpid(-1) loop reaps the
    // container init, exec tenants (both reparent to us via as_sibling), and
    // guest processes, so a finished command is observed and the box stops
    // itself. See the reaper module.
    let _ = reaper::REAPER.set(reaper::Reaper::install());

    tokio::spawn(async {
        if let Err(error) = service::memory_growth_client::run().await {
            tracing::warn!(%error, "guest memory growth client stopped");
        }
    });

    // Complete boot preparation, bind the listener, notify the host, and serve RPCs.
    debug!("Starting guest server on: {}", args.listen);
    GuestServer::new(layout::GuestLayout::new())
        .run(args.listen, args.notify)
        .await
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_from_accepts_valid_args() {
        let cases: &[(&[&str], ArgsAction)] = &[
            (
                &["--listen", "vsock://2695"],
                ArgsAction::Run(GuestArgs {
                    listen: "vsock://2695".into(),
                    notify: None,
                }),
            ),
            (
                &["-l", "vsock://2695"],
                ArgsAction::Run(GuestArgs {
                    listen: "vsock://2695".into(),
                    notify: None,
                }),
            ),
            (
                &["--listen=vsock://2695"],
                ArgsAction::Run(GuestArgs {
                    listen: "vsock://2695".into(),
                    notify: None,
                }),
            ),
            (
                &["-l", "vsock://2695", "--notify", "vsock://2696"],
                ArgsAction::Run(GuestArgs {
                    listen: "vsock://2695".into(),
                    notify: Some("vsock://2696".into()),
                }),
            ),
            (
                &[
                    "--listen=tcp://127.0.0.1:2695",
                    "-n",
                    "tcp://127.0.0.1:2696",
                ],
                ArgsAction::Run(GuestArgs {
                    listen: "tcp://127.0.0.1:2695".into(),
                    notify: Some("tcp://127.0.0.1:2696".into()),
                }),
            ),
            (&["--help"], ArgsAction::Help),
            (&["-h"], ArgsAction::Help),
            (&["--version"], ArgsAction::Version),
            (&["-V"], ArgsAction::Version),
        ];

        for (raw, expected) in cases {
            assert_eq!(
                GuestArgs::parse_from(os_args(raw)),
                Ok(expected.clone()),
                "args: {raw:?}"
            );
        }
    }

    #[test]
    fn parse_from_rejects_invalid_args() {
        let cases: &[(&[&str], &str)] = &[
            (&[], "--listen is required"),
            (&["--notify", "vsock://2696"], "--listen is required"),
            (&["--listen"], "--listen requires a URI"),
            (&["-l", "-n", "vsock://2696"], "-l requires a URI"),
            (&["--listen="], "--listen requires a URI"),
            (&["--listen", ""], "--listen requires a URI"),
            (
                &["--listen", "vsock://1", "--listen", "vsock://2"],
                "duplicate argument: --listen",
            ),
            (
                &["--listen", "vsock://1", "-l", "vsock://2"],
                "duplicate argument: -l",
            ),
            (&["--unknown-option"], "unknown argument: --unknown-option"),
        ];

        for (raw, expected_err) in cases {
            let err = GuestArgs::parse_from(os_args(raw)).unwrap_err();
            assert_eq!(err, *expected_err, "args: {raw:?}");
        }
    }

    #[test]
    fn parse_from_rejects_non_utf8_args() {
        let bad_flag = OsString::from_vec(vec![0xff, 0xfe]);
        assert!(GuestArgs::parse_from([bad_flag.clone()])
            .unwrap_err()
            .contains("non-UTF-8"));

        assert!(
            GuestArgs::parse_from([OsString::from("--listen"), bad_flag])
                .unwrap_err()
                .contains("non-UTF-8")
        );
    }
}
