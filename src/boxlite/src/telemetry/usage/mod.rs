//! User-scoped daily usage, independent of the runtime's BoxLite home.
mod counts;
mod events;
mod operation;
pub(crate) use operation::Operation;
pub(crate) mod options;
mod record;
mod recorder;
mod spool;
mod state;
mod upload;
pub use state::directory;

impl std::fmt::Debug for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Usage").finish_non_exhaustive()
    }
}

/// Save the user's choice. Disabling also deletes everything not yet uploaded.
pub fn set_user_preference(enabled: bool) -> std::io::Result<()> {
    let root = directory()?;
    state::prepare(&root)?;
    let preference = config::updated(&root, enabled)?;
    state::save(&root.join(config::FILE), &preference)?;
    if !enabled {
        // A flush checks the saved choice under the lock this takes.
        spool::Spool::clear(&root)?;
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
    state::prepare(root)?;
    let path = root.join("notice.json");
    if path.try_exists()? {
        return Ok(false);
    }
    state::publish(&path, b"4")
}

use super::{Sdk, config};
pub use counts::Backend;
use counts::Context;
use recorder::Recorder;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Default)]
pub struct Usage(Option<Arc<TelemetryProducer>>);

/// The client that produced a record, shared by its runtime and resource handles.
/// The backend URL's origin is only used to classify the client at construction.
struct TelemetryProducer {
    recorder: Arc<Recorder>,
    context: Context,
    target: spool::Target,
    namespace: String,
    recent: std::sync::Mutex<std::collections::VecDeque<uuid::Uuid>>,
}

impl Drop for TelemetryProducer {
    fn drop(&mut self) {
        self.recorder.leave();
    }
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
        // before the flush thread can need them.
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
        let Some(context) = Context::new(sdk, backend) else {
            return Self::default();
        };
        let Some(recorder) = Recorder::shared(&root) else {
            return Self::default();
        };
        Self(Some(Arc::new(TelemetryProducer {
            namespace: counts::digest(resources),
            recent: Default::default(),
            recorder,
            context,
            target: spool::Target::current(),
        })))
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
            let usage = Usage::producer("/tmp".into(), Sdk::Go, url, &[]);
            let producer = usage.0.as_ref().unwrap();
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
