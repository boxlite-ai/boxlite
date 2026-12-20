//! Local Box telemetry. Only the native runtime owns a collector.
//!
//! ```text
//! operation -> bounded channel -> sender -> HTTPS
//!                                  |  ^
//!                              changes| replay at startup
//!                                  v  |
//!                               SQLite
//! ```
mod event;
mod http;
mod queue;
mod store;
mod worker;

#[cfg(test)]
#[path = "tests/receiver.rs"]
pub(crate) mod receiver;
#[cfg(test)]
mod tests;

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use crate::BoxID;
use event::Event;
pub(crate) use event::{Kind, Trigger};
pub use http::ENDPOINT;
use worker::Control;

const CHANNEL_SIZE: usize = 256;
const EXIT_BUDGET: Duration = Duration::from_millis(100);
static PROCESS: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(true).0);

/// Enable or disable local Box telemetry for this process, including existing
/// runtimes. A disabled home preference still takes precedence. Call before
/// creating a runtime to opt out for the entire process.
pub fn set_telemetry_enabled(enabled: bool) {
    PROCESS.send_if_modified(|current| {
        let changed = *current != enabled;
        *current = enabled;
        changed
    });
}

/// Binding entry point, never inferred from process names or arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sdk {
    Cli,
    Serve,
    Python,
    Node,
    Rust,
    Go,
    C,
    Unknown,
}

#[derive(Deserialize, Serialize)]
struct Preference {
    enabled: bool,
}

/// None means the user has never set a preference for this home.
pub fn preference(home: &Path) -> io::Result<Option<bool>> {
    match std::fs::read(home.join("telemetry.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice::<Preference>(&bytes)?.enabled)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Atomic replacement lets a serving runtime read the setting without its home lock.
pub fn set_preference(home: &Path, enabled: bool) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer(&file, &Preference { enabled })?;
    file.persist(home.join("telemetry.json"))?;
    Ok(())
}

/// An offline example independent of the current home and host.
pub fn preview() -> serde_json::Result<String> {
    event::preview()
}

enum Input {
    Event(Event),
    // Remove a local mapping even when collection is turned off.
    Forget,
}

struct Collector {
    control: Arc<Control>,
    references: Arc<Mutex<store::References>>,
    tx: tokio::sync::mpsc::Sender<Input>,
    dropped: AtomicU64,
    finished: Mutex<mpsc::Receiver<()>>,
}

impl Collector {
    fn enqueue(&self, make: impl FnOnce() -> Event) -> Option<(Uuid, Option<Uuid>)> {
        let enabled = PROCESS.borrow();
        if !*enabled
            || !self.control.enabled.load(Ordering::Acquire)
            || self.control.deadline.get().is_some()
        {
            return None;
        }
        let Ok(permit) = self.tx.try_reserve() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let event = make();
        let ids = (event.event_id, event.box_ref);
        permit.send(Input::Event(event));
        Some(ids)
    }
}

#[derive(Default)]
pub(crate) struct Telemetry(Option<Arc<Collector>>);

impl Telemetry {
    pub(crate) fn new(home: &Path, sdk: Sdk) -> Self {
        Self::connect(home, sdk, None)
    }

    fn connect(home: &Path, sdk: Sdk, client: Option<reqwest::Client>) -> Self {
        let stored = store::load(home).unwrap_or_else(|_| {
            tracing::debug!("Telemetry storage unavailable");
            store::Stored::default()
        });
        let references = Arc::new(Mutex::new(stored.refs));
        let control = Arc::new(Control::default());
        control.enabled.store(
            preference(home).is_ok_and(|v| v.unwrap_or(true)),
            Ordering::Release,
        );
        let (tx, input) = tokio::sync::mpsc::channel(CHANNEL_SIZE);
        let (storage, writes) = mpsc::sync_channel(CHANNEL_SIZE);
        // The receiver disconnects when BOTH threads finish. Shutdown never joins
        // a thread stuck in a system call or gives one side a second budget.
        let (done, finished) = mpsc::channel::<()>();
        let writer_done = done.clone();
        let refs = references.clone();
        let deadline = control.deadline.clone();
        let path = home.to_owned();
        let _ = std::thread::Builder::new()
            .name("boxlite-telemetry-db".into())
            .spawn(move || {
                store::write_loop(path, writes, refs, deadline);
                drop(writer_done);
            });
        let worker = worker::Worker {
            control: control.clone(),
            home: home.to_owned(),
            sdk,
            installation: stored.installation,
            queue: stored.queue,
            input,
            storage,
            client,
        };
        if std::thread::Builder::new()
            .name("boxlite-telemetry".into())
            .spawn(move || {
                worker.run();
                drop(done);
            })
            .is_err()
        {
            return Self::default();
        }
        Self(Some(Arc::new(Collector {
            control,
            references,
            tx,
            dropped: AtomicU64::new(0),
            finished: Mutex::new(finished),
        })))
    }

    pub(crate) fn record(
        &self,
        kind: Kind,
        id: Option<&BoxID>,
        success: bool,
        trigger: Option<Trigger>,
    ) {
        let Some(inner) = &self.0 else { return };
        if kind == Kind::Remove
            && success
            && let Some(id) = id
        {
            let previous = inner.references.lock().remove(id);
            let recorded = inner.enqueue(|| {
                Event::new(
                    kind,
                    true,
                    trigger,
                    Some(previous.unwrap_or_else(Uuid::new_v4)),
                )
            });
            if previous.is_some() && recorded.is_none() {
                let _ = inner.tx.try_send(Input::Forget);
            }
            return;
        }
        inner.enqueue(|| {
            let box_ref = id.map(|id| inner.references.lock().get(id));
            Event::new(kind, success, trigger, box_ref)
        });
    }

    pub(crate) fn accepted(&self, id: &BoxID) -> Option<Execution> {
        let inner = self.0.as_ref()?;
        let started = Instant::now();
        let (parent, box_ref) = inner.enqueue(|| {
            Event::new(
                Kind::Exec,
                true,
                None,
                Some(inner.references.lock().get(id)),
            )
        })?;
        Some(Execution {
            parent,
            box_ref: box_ref?,
            started,
            collector: Arc::downgrade(inner),
        })
    }

    pub(crate) fn finish(&self) {
        let Some(inner) = &self.0 else { return };
        let deadline = *inner
            .control
            .deadline
            .get_or_init(|| Instant::now() + EXIT_BUDGET);
        inner.control.shutdown.cancel();
        let _ = inner
            .finished
            .lock()
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Consumed by the first observed guest exit. A cancelled wait simply drops it.
pub(crate) struct Execution {
    parent: Uuid,
    box_ref: Uuid,
    started: Instant,
    collector: Weak<Collector>,
}

impl Execution {
    pub(crate) fn completed(self, code: i32) {
        if let Some(collector) = self.collector.upgrade() {
            collector.enqueue(|| {
                Event::completed(
                    self.parent,
                    self.box_ref,
                    self.started.elapsed().as_millis() as u64,
                    code,
                )
            });
        }
    }
}
