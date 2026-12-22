//! User-scoped daily usage, independent of the runtime's BoxLite home.
mod budget;
mod collector;
pub use collector::collect;
mod counts;
mod events;
mod launcher;
pub(crate) mod options;
mod record;
mod rotation;
mod schedule;
mod state;
mod upload;
pub use upload::send;

impl std::fmt::Debug for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Usage").finish_non_exhaustive()
    }
}

pub fn set_user_preference(enabled: bool) -> std::io::Result<()> {
    let state = state::State::acquire(&directory()?)?;
    let _pause = state.pause_writers()?;
    state::save(&state.root.join("enabled.json"), &enabled)?;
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

pub(super) fn user_enabled() -> std::io::Result<Option<bool>> {
    if cfg!(test) {
        return Ok(None);
    }
    state::read(&directory()?.join("enabled.json"))
}

/// Claim a notice only for an interactive, enabled CLI invocation.
pub fn claim_notice(home: &Path) -> std::io::Result<bool> {
    if upload::allowed(home)?.is_none() {
        return Ok(false);
    }
    let state = state::State::producer(&directory()?)?;
    let path = state.root.join("notice.json");
    let notice = state::open_private(&state.root.join("notice.lock"))?;
    if notice.try_lock().is_err() || state::read::<u8>(&path)? == Some(4) {
        return Ok(false);
    }
    state::replace(&path, &4)?;
    Ok(true)
}

use super::Sdk;
pub use counts::Backend;
use counts::Context;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Default)]
pub struct Usage(Option<Arc<Origin>>);

struct Origin {
    home: PathBuf,
    context: Context,
    target: schedule::Target,
    namespace: String,
    timer: std::sync::OnceLock<()>,
    series: std::sync::Mutex<Option<record::Series>>,
    #[cfg(test)]
    root: PathBuf,
}

impl Usage {
    pub fn new(home: &Path, sdk: Sdk, url: Option<&str>) -> Self {
        if cfg!(test) {
            return Self::default();
        }
        Self::origin(home, sdk, url)
    }

    fn origin(home: &Path, sdk: Sdk, url: Option<&str>) -> Self {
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
                target: schedule::Target::current(),
                timer: Default::default(),
                series: Default::default(),
                #[cfg(test)]
                root: home.join("test-state"),
                context,
                home: home.into(),
                namespace: counts::digest(
                    url.map(str::as_bytes)
                        .unwrap_or_else(|| home.as_os_str().as_encoded_bytes()),
                ),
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
            let origin = Usage::origin(Path::new("/tmp"), Sdk::Go, url).0.unwrap();
            assert_eq!(origin.context.backend, backend);
            assert_eq!(origin.context.sdk, Some(Sdk::Go));
        }
        assert!(
            Usage::origin(Path::new("/tmp"), Sdk::Serve, None)
                .0
                .is_none()
        );
    }
}

pub use state::directory;
