use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

type ConfigReadHook = Box<dyn FnOnce()>;
thread_local! {
    static BEFORE_CONFIG_READ: std::cell::RefCell<Option<ConfigReadHook>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn before_config_read() {
    BEFORE_CONFIG_READ.with_borrow_mut(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
}

#[tokio::test]
async fn registry_manifest_publication_releases_index_lock() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(registry.store(&dir));
    let probe = Arc::clone(&store);
    let (send, receive) = std::sync::mpsc::channel();
    crate::images::storage::tests::BEFORE_MANIFEST_WRITE.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move |_| {
            let available = std::thread::spawn(move || probe.inner.try_write().is_ok())
                .join()
                .unwrap();
            send.send(available).unwrap();
        }));
    });
    let pulled = store
        .pull_from_registry(&registry.reference("acme/app"))
        .await
        .unwrap();
    assert!(
        receive.try_recv().unwrap(),
        "manifest write held index lock"
    );
    assert!(
        store
            .storage()
            .await
            .manifest_path(&pulled.manifest_digest)
            .exists()
    );
}

#[tokio::test]
async fn registry_config_verification_releases_index_lock() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(registry.store(&dir));
    let probe = Arc::clone(&store);
    let (send, receive) = std::sync::mpsc::channel();
    BEFORE_CONFIG_READ.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let available = std::thread::spawn(move || probe.inner.try_write().is_ok())
                .join()
                .unwrap();
            send.send(available).unwrap();
        }));
    });
    let pulled = store
        .pull_from_registry(&registry.reference("acme/app"))
        .await
        .unwrap();
    assert!(
        receive.try_recv().unwrap(),
        "config verification held index lock"
    );
    assert!(pulled.verified_config.is_some());
}

#[derive(Default)]
struct RegistryState {
    requests: Vec<(String, String)>,
    token: String,
    token_status: u16,
    manifest_status: u16,
    manifest_status_once: bool,
    // Zero closes the connection before sending HTTP response headers.
    anonymous_manifest_status: Option<u16>,
    basic: bool,
    platform: bool,
}

struct Registry {
    host: String,
    state: Arc<Mutex<RegistryState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Registry {
    async fn new() -> Self {
        use sha2::{Digest, Sha256};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let realm = format!("http://{host}/token");
        let state = Arc::new(Mutex::new(RegistryState {
            token: "opaque-first".into(),
            token_status: 200,
            manifest_status: 200,
            ..Default::default()
        }));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let target = line.split_whitespace().nth(1).unwrap().to_string();
                let mut authorization = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        authorization = value.trim().to_string();
                    }
                }
                let path = target.split('?').next().unwrap();
                // Copy the response under the test-state mutex; socket I/O is outside it.
                let (status, body, basic) = {
                    let mut state = shared.lock().unwrap();
                    state.requests.push((target.clone(), authorization.clone()));
                    let (status, body) = if path == "/token" {
                        if state.token_status == 200 {
                            (200, serde_json::json!({"token": state.token}).to_string())
                        } else if state.token_status >= 500 {
                            (state.token_status, "service unavailable".into())
                        } else {
                            (
                                state.token_status,
                                r#"{"errors":[{"code":"DENIED","message":"no"}]}"#.into(),
                            )
                        }
                    } else if path.contains("/manifests/")
                        && authorization.is_empty()
                        && let Some(status) = state.anonymous_manifest_status
                    {
                        (status, String::new())
                    } else if path == "/v2/"
                        || authorization
                            != if state.basic {
                                "Basic dXNlcjpwYXNz".into()
                            } else {
                                format!("Bearer {}", state.token)
                            }
                    {
                        (401, String::new())
                    } else if path.contains("/manifests/") && state.manifest_status != 200 {
                        let status = state.manifest_status;
                        if state.manifest_status_once {
                            state.manifest_status = 200;
                        }
                        (status, String::new())
                    } else if path.contains("/manifests/") {
                        let config = r#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
                        let digest = format!("sha256:{}", hex::encode(Sha256::digest(config)));
                        let manifest = serde_json::json!({
                            "schemaVersion": 2,
                            "mediaType": "application/vnd.oci.image.manifest.v1+json",
                            "config": {"mediaType":"application/vnd.oci.image.config.v1+json", "digest":digest, "size":config.len()},
                            "layers": []
                        }).to_string();
                        if state.platform && path.ends_with("/v1") {
                            let (os, architecture) = ImageStore::detect_platform();
                            let digest =
                                format!("sha256:{}", hex::encode(Sha256::digest(&manifest)));
                            (200, serde_json::json!({
                                "schemaVersion": 2,
                                "mediaType": "application/vnd.oci.image.index.v1+json",
                                "manifests": [{"mediaType":"application/vnd.oci.image.manifest.v1+json",
                                    "digest":digest, "size":manifest.len(), "platform":{"os":os,"architecture":architecture}}]
                            }).to_string())
                        } else {
                            (200, manifest)
                        }
                    } else {
                        (200, r#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#.into())
                    };
                    (status, body, state.basic)
                };
                if status == 0 {
                    continue;
                }
                let challenge = if basic {
                    "Basic realm=\"registry\"".into()
                } else {
                    format!("Bearer realm=\"{realm}\",service=\"registry\"")
                };
                let response = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Type: application/vnd.oci.image.manifest.v1+json\r\n\
                     WWW-Authenticate: {challenge}\r\n\
                     Docker-Content-Digest: sha256:{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    hex::encode(Sha256::digest(&body)),
                    body.len(),
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        Self { host, state, task }
    }

    fn counts(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for (target, _) in &self.state.lock().unwrap().requests {
            let slot = if target == "/v2/" {
                0
            } else if target.starts_with("/token?") {
                1
            } else if target.contains("/manifests/") {
                2
            } else {
                3
            };
            counts[slot] += 1;
        }
        counts
    }

    fn clear(&self) {
        self.state.lock().unwrap().requests.clear();
    }

    fn store(&self, dir: &tempfile::TempDir) -> ImageStore {
        ImageStore::new(
            dir.path().join("images"),
            Database::open(&dir.path().join("test.db")).unwrap(),
            vec![ImageRegistry::http(&self.host)],
            None,
        )
        .unwrap()
    }

    fn reference(&self, repo: &str) -> Reference {
        format!("{}/{repo}:v1", self.host).parse().unwrap()
    }
}

#[tokio::test]
async fn cold_and_warm_pulls_reuse_opaque_tokens_and_isolate_repositories() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(
        registry.counts(),
        [1, 1, 1, 1],
        "cold: probe/token/manifest/config"
    );
    registry.clear();
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [0, 0, 1, 0], "warm token: manifest only");
    registry.clear();
    store
        .pull_from_registry(&registry.reference("acme/other"))
        .await
        .unwrap();
    assert_eq!(
        registry.counts(),
        [1, 1, 1, 0],
        "new repository needs its own token"
    );
    registry.clear();
    let other_dir = tempfile::tempdir().unwrap();
    registry
        .store(&other_dir)
        .pull_from_registry(&reference)
        .await
        .unwrap();
    assert_eq!(
        registry.counts(),
        [1, 1, 1, 1],
        "another store must not inherit tokens"
    );
}

#[tokio::test]
async fn basic_and_configured_bearer_credentials_work_without_token_exchange() {
    for basic in [true, false] {
        let registry = Registry::new().await;
        registry.state.lock().unwrap().basic = basic;
        let dir = tempfile::tempdir().unwrap();
        let mut store = registry.store(&dir);
        store.image_registries[0].auth = if basic {
            ImageRegistryAuth::Basic {
                username: "user".into(),
                password: "pass".into(),
            }
        } else {
            ImageRegistryAuth::Bearer {
                token: "opaque-first".into(),
            }
        };
        let reference = registry.reference("acme/app");
        store.pull_from_registry(&reference).await.unwrap();
        assert_eq!(registry.counts(), [usize::from(basic), 0, 1, 1]);
        registry.clear();
        store.pull_from_registry(&reference).await.unwrap();
        assert_eq!(registry.counts(), [0, 0, 1, 0]);
    }
}

#[tokio::test]
async fn library_refreshes_expired_tokens_without_application_metadata() {
    use base64::Engine;

    let registry = Registry::new().await;
    // Cache an already expired JWT through the same public API as the baseline.
    // Its next use must cause the library to exchange it, without application expiry state.
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":1}"#);
    registry.state.lock().unwrap().token = format!("eyJhbGciOiJIUzI1NiJ9.{claims}.signature");
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    let client = store.client_for(&reference).await.unwrap();
    client
        .auth(
            &reference,
            &OciRegistryAuth::Anonymous,
            oci_client::RegistryOperation::Pull,
        )
        .await
        .unwrap();
    registry.clear();
    registry.state.lock().unwrap().token = "opaque-renewed".into();
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [1, 1, 1, 1]);
}

#[tokio::test]
async fn platform_manifest_uses_the_same_token_without_another_exchange() {
    let registry = Registry::new().await;
    registry.state.lock().unwrap().platform = true;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [1, 1, 2, 1]);
    registry.clear();
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [0, 0, 2, 0]);
}

#[tokio::test]
async fn revoked_token_reauthenticates_once_and_retries_manifest() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    store.pull_from_registry(&reference).await.unwrap();
    registry.clear();
    registry.state.lock().unwrap().token = "opaque-replacement".into();
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [1, 1, 2, 0]);
    registry.clear();
    store.pull_from_registry(&reference).await.unwrap();
    assert_eq!(registry.counts(), [0, 0, 1, 0]);
}

#[tokio::test]
async fn refused_reauthentication_cannot_serve_the_cached_image() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    store.pull_from_registry(&reference).await.unwrap();
    registry.clear();
    {
        let mut state = registry.state.lock().unwrap();
        state.token = "revoked".into();
        state.token_status = 403;
    }
    let error = store.refresh(&reference.whole()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failed to pull a registry token [DENIED]"),
        "{error}"
    );
    assert_eq!(registry.counts(), [1, 1, 1, 0]);
}

#[tokio::test]
async fn cold_auth_failure_is_classified_by_explicit_fallback() {
    let registry = Registry::new().await;
    registry.state.lock().unwrap().token_status = 403;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let error = store
        .pull_from_registry(&registry.reference("acme/app"))
        .await
        .unwrap_err();
    assert!(matches!(error, RegistryPullError::Failed(_)));
    assert!(
        error
            .to_string()
            .contains("failed to pull a registry token [DENIED]")
    );
    assert_eq!(registry.counts(), [2, 2, 1, 0]);
}

#[tokio::test]
async fn a_second_unauthorized_manifest_stops_without_offline_success() {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = registry.store(&dir);
    let reference = registry.reference("acme/app");
    store.pull_from_registry(&reference).await.unwrap();
    registry.clear();
    registry.state.lock().unwrap().manifest_status = 401;
    let error = store.refresh(&reference.whole()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failed to pull manifest [UNAUTHORIZED]"),
        "{error}"
    );
    assert_eq!(registry.counts(), [1, 1, 2, 0], "only one fallback");
}

#[tokio::test]
async fn definitive_manifest_errors_are_not_replaced_by_auth_outages() {
    for status in [403, 404] {
        let registry = Registry::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = registry.store(&dir);
        let reference = registry.reference("acme/app");
        store.pull_from_registry(&reference).await.unwrap();
        registry.clear();
        {
            let mut state = registry.state.lock().unwrap();
            state.manifest_status = status;
            state.token_status = 503;
        }
        let error = store.refresh(&reference.whole()).await.unwrap_err();
        assert!(
            error.to_string().contains("failed to pull manifest"),
            "{error}"
        );
        assert_eq!(registry.counts(), [0, 0, 1, 0]);
    }
}

async fn denied_token_prevents_offline_refresh(manifest_status: u16) {
    let registry = Registry::new().await;
    let dir = tempfile::tempdir().unwrap();
    let reference = registry.reference("acme/app");
    let warm = registry.store(&dir);
    warm.pull_from_registry(&reference).await.unwrap();
    drop(warm);
    // Reopen the real disk cache with a fresh client and no cached token.
    let store = registry.store(&dir);
    registry.clear();
    {
        let mut state = registry.state.lock().unwrap();
        state.token_status = 403;
        state.anonymous_manifest_status = Some(manifest_status);
    }
    let result = store.refresh(&reference.whole()).await;
    assert!(
        result.is_err(),
        "DENIED token must not serve the cached image after manifest {manifest_status}"
    );
    let error = result.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("failed to pull a registry token [DENIED]"),
        "{error}"
    );
    assert_eq!(registry.counts(), [2, 2, 1, 0]);
    let state = registry.state.lock().unwrap();
    assert!(
        state
            .requests
            .iter()
            .any(|(path, auth)| { path.contains("/manifests/") && auth.is_empty() })
    );
}

#[tokio::test]
async fn denied_token_and_manifest_503_cannot_use_offline_cache() {
    denied_token_prevents_offline_refresh(503).await;
}

#[tokio::test]
async fn denied_token_and_manifest_429_cannot_use_offline_cache() {
    denied_token_prevents_offline_refresh(429).await;
}

#[tokio::test]
async fn denied_token_and_manifest_disconnect_cannot_use_offline_cache() {
    denied_token_prevents_offline_refresh(0).await;
}

#[tokio::test]
async fn transient_auth_failure_preserves_offline_refresh() {
    for status in [503, 429, 0] {
        let registry = Registry::new().await;
        let dir = tempfile::tempdir().unwrap();
        let reference = registry.reference("acme/app");
        let warm = registry.store(&dir);
        let original = warm.pull_from_registry(&reference).await.unwrap();
        drop(warm);
        let store = registry.store(&dir);
        registry.clear();
        {
            let mut state = registry.state.lock().unwrap();
            state.token_status = 503;
            state.anonymous_manifest_status = Some(status);
        }
        let cached = store.refresh(&reference.whole()).await.unwrap();
        assert_eq!(cached.manifest_digest, original.manifest_digest);
        assert_eq!(registry.counts(), [2, 2, 1, 0]);
    }
}

#[tokio::test]
async fn unanswered_or_throttled_manifest_retries_at_most_once() {
    for status in [503, 429, 0] {
        let registry = Registry::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = registry.store(&dir);
        let reference = registry.reference("acme/app");
        let original = store.pull_from_registry(&reference).await.unwrap();
        registry.clear();
        registry.state.lock().unwrap().manifest_status = status;
        let cached = store.refresh(&reference.whole()).await.unwrap();
        assert_eq!(cached.manifest_digest, original.manifest_digest);
        assert_eq!(
            registry.counts(),
            [1, 1, 2, 0],
            "one explicit auth and retry"
        );
    }
}

#[tokio::test]
async fn successful_authentication_retries_a_transient_manifest_failure() {
    for status in [503, 429, 0] {
        let registry = Registry::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = registry.store(&dir);
        let reference = registry.reference("acme/app");
        store.pull_from_registry(&reference).await.unwrap();
        registry.clear();
        {
            let mut state = registry.state.lock().unwrap();
            state.manifest_status = status;
            state.manifest_status_once = true;
        }
        // Calling the registry path directly cannot hide a failed retry behind
        // the disk cache. Both manifest requests must really reach the server.
        store.pull_from_registry(&reference).await.unwrap();
        assert_eq!(registry.counts(), [1, 1, 2, 0]);
        registry.clear();
        store.pull_from_registry(&reference).await.unwrap();
        assert_eq!(registry.counts(), [0, 0, 1, 0]);
    }
}
