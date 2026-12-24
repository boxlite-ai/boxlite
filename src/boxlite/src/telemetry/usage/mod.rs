//! User-scoped daily usage, independent of the runtime's BoxLite home.
mod budget;
mod counts;
mod events;
mod launcher;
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
    if config::allowed(&root)?.is_none() {
        return Ok(false);
    }
    let state = state::State::producer(&root)?;
    let path = state.root.join("notice.json");
    let notice = state::open_private(&state.root.join("notice.lock"))?;
    if notice.try_lock().is_err() || state::read::<u8>(&path)? == Some(4) {
        return Ok(false);
    }
    state::replace(&path, &4)?;
    Ok(true)
}

use super::{Sdk, config};
pub use counts::Backend;
use counts::Context;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Default)]
pub struct Usage(Option<Arc<Origin>>);

/// The client that produced a record, shared by its runtime and resource handles.
/// The backend URL's origin is only used to classify the client at construction.
struct Origin {
    root: PathBuf,
    context: Context,
    target: schedule::Target,
    namespace: String,
    series: std::sync::Mutex<Option<record::Series>>,
}

impl Usage {
    /// Count-only clients, including CLI commands, need no Box namespace.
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
        Self::origin(root, sdk, url, resources)
    }

    fn origin(root: PathBuf, sdk: Sdk, url: Option<&str>, resources: &[u8]) -> Self {
        let backend = match url {
            None => Backend::Local,
            Some(raw) => match reqwest::Url::parse(raw) {
                Ok(url) if url.origin().ascii_serialization() == "https://api.boxlite.ai" => {
                    Backend::Cloud
                }
                Ok(url) if matches!(url.scheme(), "http" | "https") => Backend::SelfHosted,
                _ => Backend::Unknown,
            },
        };
        Self(Context::new(sdk, backend).map(|context| {
            Arc::new(Origin {
                namespace: counts::digest(resources),
                series: Default::default(),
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
    fn only_the_trusted_origin_marks_cloud() {
        for (url, backend) in [
            (None, Backend::Local),
            (Some("https://api.boxlite.ai:443/api"), Backend::Cloud),
            (
                Some("https://api.boxlite.ai.example.org"),
                Backend::SelfHosted,
            ),
            (Some("http://api.boxlite.ai"), Backend::SelfHosted),
        ] {
            let origin = Usage::origin("/tmp".into(), Sdk::Go, url, &[]).0.unwrap();
            assert_eq!(origin.context.backend, backend);
            assert_eq!(origin.context.sdk, Some(Sdk::Go));
        }
        assert!(
            Usage::origin("/tmp".into(), Sdk::Serve, None, &[])
                .0
                .is_none()
        );
    }
}
