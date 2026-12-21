//! User-scoped daily usage, independent of the runtime's BoxLite home.
mod counts;
mod events;
mod launcher;
mod rotation;
mod schedule;
mod state;
mod upload;
pub use upload::send;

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
    namespace: String,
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
