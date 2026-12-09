//! Project-scoped URL and temporary test sessions for repeated App requests.
use super::Api;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Write, path::Path};

pub(super) struct Scope<'a> {
    id: String,
    key: &'a str,
}
impl<'a> Scope<'a> {
    pub fn new(api: &'a Api, app: &str, environment: &str) -> Self {
        Self {
            id: format!(
                "{}|{app}|{environment}",
                api.base.as_str().trim_end_matches('/')
            ),
            key: api.token.expose_secret(),
        }
    }
    fn sig(&self, url: &str) -> String {
        format!(
            "{:x}",
            Sha256::digest(format!("{}|{}|{url}", self.key, self.id).as_bytes())
        )
    }
    fn user(&self, email: &str, role: &str) -> String {
        format!("{}|{}|{role}", self.id, email.to_lowercase())
    }
}
#[derive(Serialize, Deserialize)]
struct Address {
    url: String,
    sig: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Session {
    pub cookie: String,
    pub email: String,
    pub expires_at: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Cache {
    urls: BTreeMap<String, Address>,
    sessions: BTreeMap<String, Session>,
}
impl Cache {
    pub fn read() -> Self {
        fs::read(".boxlite/cache.json")
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        let dir = Path::new(".boxlite");
        if dir.is_dir()
            && let Ok(mut file) = tempfile::NamedTempFile::new_in(dir)
            && serde_json::to_writer(file.as_file_mut(), self).is_ok()
            && file.write_all(b"\n").is_ok()
        {
            let _ = file.persist(dir.join("cache.json"));
        }
    }
    pub fn url(&self, scope: &Scope<'_>) -> Option<&str> {
        let addr = self.urls.get(&scope.id)?;
        (addr.sig == scope.sig(&addr.url)).then_some(&addr.url)
    }
    pub fn set_url(&mut self, scope: &Scope<'_>, url: Option<&str>) {
        if let Some(url) = url {
            self.urls.insert(
                scope.id.clone(),
                Address {
                    url: url.to_owned(),
                    sig: scope.sig(url),
                },
            );
        } else {
            self.urls.remove(&scope.id);
        }
        self.save()
    }
    pub fn session(&self, scope: &Scope<'_>, email: &str, role: &str) -> Option<&Session> {
        let value = self.sessions.get(&scope.user(email, role))?;
        let expires = DateTime::parse_from_rfc3339(value.expires_at.as_deref()?).ok()?;
        (expires.timestamp() > Utc::now().timestamp() + 60).then_some(value)
    }
    pub fn remember(&mut self, scope: &Scope<'_>, email: &str, role: &str, session: &Session) {
        if session.expires_at.is_some() {
            self.sessions
                .insert(scope.user(email, role), session.clone());
            self.save();
        }
    }
}
