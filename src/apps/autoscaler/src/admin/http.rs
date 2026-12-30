use super::{Admin, Grant, Result, Role, Store, Verifier};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    time::timeout,
};

struct Endpoint<V> {
    admin: Admin<V>,
    peers: Option<String>,
    client: reqwest::Client,
    leader: watch::Receiver<Option<Grant>>,
    credentials: Vec<(Role, [u8; 32])>,
}

fn credentials() -> Result<Vec<(Role, [u8; 32])>> {
    let mut tokens = Vec::new();
    for (role, name) in [
        (Role::Read, "READ"),
        (Role::Ops, "OPS"),
        (Role::Release, "RELEASE"),
    ] {
        let token = std::env::var(format!("CP_SCALER_{name}_TOKEN"))?;
        let digest = Sha256::digest(format!("Bearer {token}")).into();
        if token.len() < 24 || token.trim() != token || tokens.iter().any(|(_, d)| *d == digest) {
            return Err("distinct scaler credentials of at least 24 bytes required".into());
        }
        tokens.push((role, digest));
    }
    Ok(tokens)
}

type Reply = (u16, Value);

#[test]
fn distinct_credentials_require_24_utf8_bytes_per_role() {
    use std::{env, process::Command};

    // Exercise the startup reader without changing the parent test process's environment.
    if let Ok(expected) = env::var("CP_TEST_CREDENTIALS_VALID") {
        assert_eq!(credentials().is_ok(), expected == "true");
        return;
    }
    let names = ["READ", "OPS", "RELEASE"];
    let tokens = ["a".repeat(24), "b".repeat(24), "é".repeat(12)];
    let check = |index: usize, value: Option<&str>, valid: bool| {
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .env_clear()
            .args([
                "--exact",
                "admin::http::distinct_credentials_require_24_utf8_bytes_per_role",
            ])
            .env("CP_TEST_CREDENTIALS_VALID", valid.to_string());
        for (i, name) in names.iter().enumerate() {
            if let Some(token) = if i == index {
                value
            } else {
                Some(tokens[i].as_str())
            } {
                child.env(format!("CP_SCALER_{name}_TOKEN"), token);
            }
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed")
        );
    };
    for (i, token) in tokens.iter().enumerate() {
        check(i, Some(token), true);
        check(i, None, false);
        check(i, Some(&tokens[(i + 1) % 3]), false);
        check(i, Some(&"c".repeat(23)), false);
        check(i, Some(&format!("{token} ")), false);
        check(i, Some(&format!(" {token}")), false);
    }
}

impl<V: Verifier> Endpoint<V> {
    async fn handle(&self, request: Request<Incoming>) -> Reply {
        let (parts, body) = request.into_parts();
        let Some(auth) = parts.headers.get("Authorization") else {
            return (401, Value::Null);
        };
        let digest: [u8; 32] = Sha256::digest(auth.as_bytes()).into();
        let Some((role, _)) = self.credentials.iter().find(|(_, d)| *d == digest) else {
            return (403, Value::Null);
        };
        let path = parts.uri.path();
        let Some(action) =
            path.strip_prefix(&format!("/internal/v1/pools/{}/", self.admin.store.pool_id))
        else {
            return (404, Value::Null);
        };
        if parts.method == Method::GET {
            return if action == "status" {
                self.admin
                    .status()
                    .await
                    .map(|s| (200, s))
                    .unwrap_or((503, Value::Null))
            } else if let Some(id) = action.strip_prefix("delivery/") {
                if *role != Role::Release {
                    return (403, Value::Null);
                }
                match self.admin.delivery(id).await {
                    Ok(value) => (200, value),
                    Err(_) => (409, Value::Null),
                }
            } else if let Some(id) = action.strip_prefix("operations/") {
                match self.admin.operation(id).await {
                    Ok(Some(op)) => (200, op),
                    Ok(None) => (404, Value::Null),
                    Err(_) => (503, Value::Null),
                }
            } else {
                (404, Value::Null)
            };
        }
        if parts.method != Method::POST
            || !role.allows(action)
            || matches!(action, "status" | "operations")
        {
            return (403, Value::Null);
        }
        let Ok(data) = Limited::new(body, 16384).collect().await else {
            return (413, Value::Null);
        };
        let bytes = data.to_bytes();
        let Ok(cmd) = serde_json::from_slice(&bytes) else {
            return (400, Value::Null);
        };
        let grant = self.leader.borrow().clone();
        if let Some(g) = grant.filter(|g| g.check().is_ok()) {
            return match self.admin.mutate(&g, *role, action, cmd).await {
                Ok(v) => (200, v),
                Err(e) => {
                    tracing::warn!(action,error=%e,"management operation unconfirmed");
                    (409, Value::Null)
                }
            };
        }
        // Forward at most once. Never replay a request after an ambiguous write.
        if !parts.headers.contains_key("x-scaler-forwarded")
            && let Some(dns) = &self.peers
            && let Ok(addresses) = tokio::net::lookup_host((dns.as_str(), 8081)).await
        {
            for peer in addresses {
                let host = format!("http://{peer}");
                if self
                    .client
                    .get(format!("http://{}:8080/leader", peer.ip()))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    let response = self
                        .client
                        .post(format!("{host}{path}"))
                        .header("Authorization", auth)
                        .header("x-scaler-forwarded", "1")
                        .body(bytes)
                        .send()
                        .await;
                    if let Ok(r) = response {
                        return (r.status().as_u16(), r.json().await.unwrap_or(Value::Null));
                    }
                    break;
                }
            }
        }
        (503, Value::Null)
    }
}

pub async fn serve<V: Verifier>(
    addr: SocketAddr,
    store: Store,
    leader: watch::Receiver<Option<Grant>>,
    verifier: V,
) -> Result<()> {
    let endpoint = Arc::new(Endpoint {
        admin: Admin::new(store, verifier),
        leader,
        credentials: credentials()?,
        peers: std::env::var("CP_SCALER_PEERS").ok(),
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(25))
            .build()?,
    });
    let listener = TcpListener::bind(addr).await?;
    let slots = Arc::new(Semaphore::new(32));
    let mut connections = tokio::task::JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let permit = slots.clone().acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let api = endpoint.clone();
        connections.spawn(async move {
            let _permit = permit;
            let service = service_fn(move |request| {
                let api = api.clone();
                async move {
                    let (code, value) = api.handle(request).await;
                    Response::builder()
                        .status(code)
                        .header("Content-Type", "application/json")
                        .body(Full::new(Bytes::from(value.to_string())))
                }
            });
            let _ = timeout(
                Duration::from_secs(30),
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(stream), service),
            )
            .await;
        });
    }
}
