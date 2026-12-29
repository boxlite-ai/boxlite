//! Ultra-only first enrollment. Neither bearer administration nor certificate
//! rotation is reachable on this listener. Both replicas use the same database.
mod authority;
mod store;
#[cfg(test)]
mod tests;

use crate::{Result, gcp::Config};
use authority::{Authority, RequestKey};
use bytes::Bytes;
use cp_database::Database;
use cp_gce::{Cloud, Instance, Pool};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode as Status, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;

const PATH: &str = "/internal/runner/certificate/issue";
const DOMAIN: &str = "autoscaler.ultra.internal";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    request_id: String,
    operation: String,
    identity_token: String,
    csr: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Issued {
    certificate: String,
    certificate_chain: String,
    issuer_id: String,
    serial_number: String,
    expires_at: i64,
}

trait Evidence: Send + Sync + 'static {
    fn verify(
        &self,
        pool: &Pool,
        jwt: &str,
        audience: &str,
    ) -> impl Future<Output = cp_gce::ResultOf<Instance>> + Send;
}
impl Evidence for Cloud {
    async fn verify(&self, pool: &Pool, jwt: &str, audience: &str) -> cp_gce::ResultOf<Instance> {
        self.verify_issuance(pool, jwt, audience).await
    }
}

struct Endpoint<C> {
    pool: Pool,
    cloud: C,
    ca: Authority,
    db: Database,
    tls: TlsAcceptor,
    expires: SystemTime,
}

impl<C: Evidence> Endpoint<C> {
    fn load(pool: Pool, cloud: C, db: Database, issuer: &Path, tls_dir: &Path) -> Result<Self> {
        let ca = Authority::load(issuer)?;
        let (tls, expires) = cp_rpc::tls::https(tls_dir, DOMAIN)?;
        let expires =
            expires.min(SystemTime::UNIX_EPOCH + Duration::from_secs(ca.expires.try_into()?));
        Ok(Self {
            pool,
            cloud,
            ca,
            db,
            tls,
            expires,
        })
    }

    async fn handle(&self, req: Request<Incoming>) -> std::result::Result<Bytes, Status> {
        if SystemTime::now() >= self.expires {
            return Err(Status::SERVICE_UNAVAILABLE);
        }
        if req.method() == Method::GET && req.uri() == "/ready" {
            return Ok(Bytes::from_static(b"{}"));
        }
        if req.method() != Method::POST || req.uri() != PATH {
            return Err(Status::NOT_FOUND);
        }
        let bytes = Limited::new(req.into_body(), 24576)
            .collect()
            .await
            .map_err(|_| Status::PAYLOAD_TOO_LARGE)?
            .to_bytes();
        let request: Enrollment =
            serde_json::from_slice(&bytes).map_err(|_| Status::BAD_REQUEST)?;
        if request.operation != "issue"
            || request.csr.len() > 4096
            || !Uuid::parse_str(&request.request_id)
                .is_ok_and(|v| v.get_version_num() == 4 && v.to_string() == request.request_id)
        {
            return Err(Status::BAD_REQUEST);
        }
        let key = RequestKey::parse(&request.csr).map_err(|_| Status::BAD_REQUEST)?;
        let audience = format!(
            "https://{DOMAIN}:8443{PATH}/{}/{}",
            request.request_id, key.digest
        );
        let vm = self
            .cloud
            .verify(&self.pool, &request.identity_token, &audience)
            .await
            .map_err(|err| match err {
                cp_gce::Error::Denied => Status::FORBIDDEN,
                cp_gce::Error::Unavailable => Status::SERVICE_UNAVAILABLE,
            })?;
        let cert = store::enroll(
            &self.db,
            &self.pool,
            &vm,
            &request.request_id,
            &key,
            &self.ca,
        )
        .await?;
        serde_json::to_vec(&cert)
            .map(Bytes::from)
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)
    }

    async fn listen(self, listener: TcpListener) -> Result<()> {
        let state = Arc::new(self);
        let connections = Arc::new(Semaphore::new(32));
        let work = Arc::new(Semaphore::new(12));
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            while tasks.try_join_next().is_some() {}
            let permit = connections.clone().acquire_owned().await?;
            let (stream, _) = listener.accept().await?;
            let state = state.clone();
            let work = work.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let _ = timeout(Duration::from_secs(15), async move {
                    let Ok(stream) = state.tls.accept(stream).await else {
                        return;
                    };
                    let service = service_fn(|request| async {
                        let result = match work.try_acquire() {
                            Ok(_permit) => state.handle(request).await,
                            Err(_) => Err(Status::TOO_MANY_REQUESTS),
                        };
                        let (status, body) = match result {
                            Ok(b) => (Status::OK, b),
                            Err(status) => (status, Bytes::from_static(b"{}")),
                        };
                        Response::builder()
                            .status(status)
                            .header("Content-Type", "application/json")
                            .header("Cache-Control", "no-store")
                            .body(Full::new(body))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                })
                .await;
            });
        }
    }
}

pub(super) async fn serve(cfg: &Config, url: &str) -> Result<()> {
    match std::env::var("CP_RUNNER_ISSUER") {
        Err(std::env::VarError::NotPresent) => return std::future::pending().await,
        Ok(value) if value == "1" && cfg.environment == "ultra" && !cfg.is_mock_pool() => {}
        _ => return Err("invalid issuer mode".into()),
    }
    let pool = Pool {
        env: cfg.environment.clone(),
        region: cfg.region.clone(),
        project: cfg.project.clone(),
        runner_port: 0,
    };
    let cloud = Cloud::new(Duration::from_secs(3))?;
    let db = Database::connect(
        url,
        &cp_database::Config {
            max_connections: 2,
            ..Default::default()
        },
    )
    .await?;
    sqlx::query("SELECT request_id,revoked_at FROM runner_certificate LIMIT 0")
        .execute(db.pool())
        .await?;
    let endpoint = Endpoint::load(
        pool,
        cloud,
        db,
        Path::new("/etc/boxlite/issuer"),
        Path::new("/etc/boxlite/issuer-tls"),
    )?;
    endpoint
        .listen(TcpListener::bind("0.0.0.0:8443").await?)
        .await
}
