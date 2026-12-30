//! Authenticated GCE instance evidence for Runner enrollment and registration.
//! Derive lookup paths exclusively from verified instance claims. Callers must
//! independently authorize the resulting instance against its deployment plan.
use cp_contracts::{config::in_region, dispatch::RegisterRunnerRequest};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod instance;
pub use instance::{BootProgram, Instance};

pub type ResultOf<T> = Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Denied,
    Unavailable,
}
use Error::{Denied as DENIED, Unavailable as UNAVAILABLE};

/// Stable Runner UUIDv8. Use an unambiguous tuple of immutable VM identity fields.
pub fn runner_id(environment: &str, project: &str, zone: &str, instance: &str) -> String {
    let mut hash = Sha256::new();
    for field in [environment, project, zone, instance] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

pub struct Cloud {
    http: Client,
    jwks: String,
    metadata: String,
    compute: String,
}

pub struct Pool {
    pub env: String,
    pub region: String,
    pub project: String,
    pub runner_port: u16,
}

impl Pool {
    fn scope(&self) -> String {
        if self.env == "ultra" {
            "ultra".into()
        } else {
            format!("cp-{}", self.env)
        }
    }
    fn account(&self) -> String {
        format!(
            "{}-runner@{}.iam.gserviceaccount.com",
            self.scope(),
            self.project
        )
    }
    pub fn id(&self) -> String {
        format!("{}-{}-next", self.env, self.region)
    }
}

#[derive(Deserialize)]
struct Claims {
    aud: String,
    iat: u64,
    exp: u64,
    email: String,
    email_verified: bool,
    google: Google,
}
#[derive(Deserialize)]
struct Google {
    compute_engine: Identity,
}
#[derive(Deserialize)]
struct Identity {
    project_id: String,
    instance_name: String,
    instance_id: String,
    zone: String,
}
#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u64,
    token_type: String,
}

fn name(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

async fn json<T: DeserializeOwned>(request: RequestBuilder, metadata: bool) -> ResultOf<T> {
    let mut response = request.send().await.map_err(|_| UNAVAILABLE)?;
    if response.status() != reqwest::StatusCode::OK
        || metadata
            && response
                .headers()
                .get("metadata-flavor")
                .is_none_or(|h| h != "Google")
    {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(UNAVAILABLE);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)
}

impl Cloud {
    pub fn new(timeout: Duration) -> io::Result<Self> {
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| io::Error::other("GCE client unavailable"))?;
        Ok(Self {
            http,
            jwks: "https://www.googleapis.com/oauth2/v3/certs".into(),
            metadata: "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token".into(),
            compute: "https://compute.googleapis.com/compute/v1".into(),
        })
    }

    /// Only for integration fixtures. No arbitrary endpoints or credentials.
    pub fn loopback(port: u16) -> io::Result<Self> {
        let origin = format!("http://127.0.0.1:{port}");
        Ok(Self {
            jwks: format!("{origin}/keys"),
            metadata: format!("{origin}/token"),
            compute: origin,
            ..Self::new(Duration::from_secs(3))?
        })
    }

    async fn verify(&self, pool: &Pool, proof: &str, audience: &str) -> ResultOf<Identity> {
        if proof.len() > 16_384 || !name(&pool.project) || !name(&pool.region) {
            return Err(DENIED);
        }
        let header = decode_header(proof).map_err(|_| DENIED)?;
        let kid = header.kid.filter(|s| !s.is_empty()).ok_or(DENIED)?;
        if header.alg != Algorithm::RS256 {
            return Err(DENIED);
        }
        let keys: JwkSet = json(self.http.get(&self.jwks), false).await?;
        let key = DecodingKey::from_jwk(keys.find(&kid).ok_or(DENIED)?).map_err(|_| DENIED)?;
        let mut checks = Validation::new(Algorithm::RS256);
        checks.leeway = 0;
        checks.validate_nbf = true;
        checks.set_required_spec_claims(&["iss", "aud", "exp"]);
        checks.set_audience(&[audience]);
        checks.set_issuer(&["https://accounts.google.com"]);
        let claims = decode::<Claims>(proof, &key, &checks)
            .map_err(|_| DENIED)?
            .claims;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| UNAVAILABLE)?
            .as_secs();
        let vm = claims.google.compute_engine;
        if claims.aud != audience
            || claims.iat > now
            || claims.exp <= now
            || !claims.email_verified
            || claims.email != pool.account()
            || vm.project_id != pool.project
            || !name(&vm.instance_name)
            || !name(&vm.zone)
            || !in_region(&vm.zone, &pool.region)
            || !vm
                .instance_id
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == vm.instance_id)
        {
            return Err(DENIED);
        }
        Ok(vm)
    }

    /// Verify an enrollment proof before the new data disk has a local UUID.
    /// The expected audience is computed from the request ID and DER CSR digest
    /// by the issuer, never copied from the token.
    pub async fn verify_issuance(
        &self,
        pool: &Pool,
        jwt: &str,
        audience: &str,
    ) -> ResultOf<Instance> {
        let prefix = format!(
            "https://autoscaler.{}.internal:8443/internal/runner/certificate/issue/",
            pool.env
        );
        if !audience.starts_with(&prefix) || audience == prefix {
            return Err(DENIED);
        }
        let vm = self.verify(pool, jwt, audience).await?;
        self.lookup(pool, vm).await
    }

    /// Registration additionally binds the TLS peer, advertised RPC address
    /// and post-bind data disk identity to the verified host.
    pub async fn inspect(&self, pool: &Pool, r: &RegisterRunnerRequest) -> ResultOf<Instance> {
        let proof = std::str::from_utf8(&r.identity_proof).map_err(|_| DENIED)?;
        let audience = format!("https://api.{}.internal/runner", pool.env);
        let vm = self.verify(pool, proof, &audience).await?;
        if runner_id(&pool.env, &pool.project, &vm.zone, &vm.instance_id) != r.runner_id {
            return Err(DENIED);
        }
        self.lookup(pool, vm).await?.bind_registration(pool, r)
    }

    async fn lookup(&self, pool: &Pool, vm: Identity) -> ResultOf<Instance> {
        let token: Token = json(
            self.http
                .get(&self.metadata)
                .header("Metadata-Flavor", "Google"),
            true,
        )
        .await?;
        if token.expires_in == 0
            || token.access_token.is_empty()
            || !token.token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(UNAVAILABLE);
        }
        let url = format!(
            "{}/projects/{}/zones/{}/instances/{}",
            self.compute, pool.project, vm.zone, vm.instance_name
        );
        let body = json(self.http.get(url).bearer_auth(token.access_token), false).await?;
        Instance::check(pool, vm, body)
    }
}

#[cfg(test)]
extern crate self as cp_gce;
#[cfg(test)]
#[path = "../../http/tests/support/mod.rs"]
mod recorder;
#[cfg(test)]
mod tests;
