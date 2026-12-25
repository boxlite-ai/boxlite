//! User-scoped daily usage, independent of the runtime's BoxLite home.
mod budget;
mod counts;
mod events;
mod launcher;
mod operation;
pub(crate) use operation::Operation;
pub(crate) mod options;
mod record;
mod rotation;
mod schedule;
mod state;
mod upload;
pub use state::directory;
pub use upload::send;

impl std::fmt::Debug for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Usage").finish_non_exhaustive()
    }
}

pub fn set_user_preference(enabled: bool) -> std::io::Result<()> {
    let state = state::State::acquire(&directory()?)?;
    let _pause = state.pause_writers()?;
    let preference = config::updated(&state.root, enabled)?;
    state::save(&state.root.join(config::FILE), &preference)?;
    let pending = state.root.join("pending");
    if !enabled {
        if pending.try_exists()? {
            std::fs::remove_dir_all(pending)?;
        }
        state.cancel_unclaimed()?;
        let path = state.root.join("dropped");
        if path.try_exists()? {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Claim a notice only for an interactive, enabled CLI invocation.
pub fn claim_notice() -> std::io::Result<bool> {
    let root = directory()?;
    claim_notice_at(&root)
}

fn claim_notice_at(root: &std::path::Path) -> std::io::Result<bool> {
    if config::allowed(root)?.is_none() {
        return Ok(false);
    }
    let now = std::time::Instant::now();
    let state = state::State::producer(root, now, now)?;
    let path = state.root.join("notice.json");
    if path.try_exists()? {
        return Ok(false);
    }
    state::publish(&path, b"4")
}

use super::{Sdk, config};
pub use counts::Backend;
use counts::Context;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Default)]
pub struct Usage(Option<Arc<TelemetryProducer>>);

/// The client that produced a record, shared by its runtime and resource handles.
/// The backend URL's origin is only used to classify the client at construction.
struct TelemetryProducer {
    root: PathBuf,
    context: Context,
    target: schedule::Target,
    namespace: String,
    recent: std::sync::Mutex<std::collections::VecDeque<uuid::Uuid>>,
    series: std::sync::Mutex<Option<record::Series>>,
    // Set when registration last timed out. Until then calls do not wait for it.
    registration_retry: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Usage {
    /// Count-only producers need no Box namespace.
    pub fn new(sdk: Sdk, url: Option<&str>) -> Self {
        Self::scoped(sdk, url, &[])
    }

    // Resource paths and routing slots only contribute to the local Box digest.
    pub(crate) fn local(sdk: Sdk, resources: &Path) -> Self {
        Self::scoped(sdk, None, resources.as_os_str().as_encoded_bytes())
    }

    #[cfg(feature = "rest")]
    pub(crate) fn remote_client(sdk: Sdk, url: &str, prefix: Option<&str>) -> Self {
        let mut scope = url.as_bytes().to_vec();
        if let Some(prefix) = prefix.filter(|p| !p.is_empty()) {
            scope.push(0);
            scope.extend_from_slice(prefix.as_bytes());
        }
        Self::scoped(sdk, Some(url), &scope)
    }

    fn scoped(sdk: Sdk, url: Option<&str>, resources: &[u8]) -> Self {
        if cfg!(test) {
            return Self::default();
        }
        let Ok(root) = directory() else {
            return Self::default();
        };
        Self::producer(root, sdk, url, resources)
    }

    fn producer(root: PathBuf, sdk: Sdk, url: Option<&str>, resources: &[u8]) -> Self {
        // Read the environment controls while the caller constructs its client,
        // before any recording thread can need them.
        config::environment();
        let backend = match url {
            None => Backend::Local,
            Some(raw) => match reqwest::Url::parse(raw) {
                Ok(url)
                    if url.origin().ascii_serialization()
                        == crate::runtime::constants::CLOUD_API_ORIGIN =>
                {
                    Backend::Cloud
                }
                Ok(url) if matches!(url.scheme(), "http" | "https") => Backend::SelfHosted,
                _ => Backend::Unknown,
            },
        };
        Self(Context::new(sdk, backend).map(|context| {
            Arc::new(TelemetryProducer {
                namespace: counts::digest(resources),
                recent: Default::default(),
                series: Default::default(),
                registration_retry: Default::default(),
                root,
                context,
                target: schedule::Target::current(),
            })
        }))
    }
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    #[test]
    fn concurrent_notice_is_published_once_without_a_notice_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| claim_notice_at(&root).unwrap()))
                .collect();
            assert_eq!(
                threads
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .filter(|claimed| *claimed)
                    .count(),
                1
            );
        });
        assert!(!root.join("notice.lock").exists());
    }

    #[test]
    fn only_the_trusted_origin_marks_cloud() {
        for (url, backend) in [
            (None, Backend::Local),
            (Some("https://api.boxlite.ai:443/api"), Backend::Cloud),
            (
                Some("https://api.boxlite.ai.example.org"),
                Backend::SelfHosted,
            ),
            (Some("http://api.boxlite.ai"), Backend::SelfHosted),
            (Some("http://127.0.0.1:8080"), Backend::SelfHosted),
            (Some("https://api.boxlite.ai:8443"), Backend::SelfHosted),
            (Some("file:///tmp/test"), Backend::Unknown),
            (Some("invalid"), Backend::Unknown),
        ] {
            let producer = Usage::producer("/tmp".into(), Sdk::Go, url, &[]).0.unwrap();
            assert_eq!(producer.context.backend, backend);
            assert_eq!(producer.context.sdk, Some(Sdk::Go));
        }
        assert!(
            Usage::producer("/tmp".into(), Sdk::Serve, None, &[])
                .0
                .is_none()
        );
    }
}
