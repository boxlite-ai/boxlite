//! Only the pre-created Lease in this environment can grant write authority.
//! Followers measure an unchanged record with a monotonic clock. A skewed
//! renewTime on another host can never shorten the wait for takeover.
use crate::Result;
use chrono::{SecondsFormat, Utc};
use reqwest::{Certificate, Client, Url};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

const ACCOUNT: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
const LEASE: &str = "autoscaler-next";
pub const RENEW: Duration = Duration::from_secs(5);
const DURATION: u64 = 15;
// Stop writers one renewal interval before the earliest safe takeover.
const DEADLINE: Duration = Duration::from_secs(DURATION - RENEW.as_secs());

#[derive(Clone, Debug)]
pub struct Grant {
    term: String,
    env: String,
    valid_until: Arc<Mutex<Option<Instant>>>,
}

impl Grant {
    pub fn id(&self) -> &str {
        &self.term
    }

    pub fn check(&self) -> Result<()> {
        if self
            .valid_until
            .lock()
            .expect("grant lock")
            .is_some_and(|t| Instant::now() < t)
        {
            Ok(())
        } else {
            Err("autoscaler lease lost".into())
        }
    }

    pub(crate) fn authorize(&self, env: &str) -> Result<()> {
        if env != self.env {
            return Err("lease environment mismatch".into());
        }
        self.check()
    }
}

#[derive(Default, Debug)]
struct State {
    observed: Option<(String, Instant)>,
    grant: Option<Grant>,
}

impl State {
    fn revoke(&mut self) {
        if let Some(old) = self.grant.take() {
            *old.valid_until.lock().expect("grant lock") = None;
        }
    }

    fn propose(
        &mut self,
        mut lease: Value,
        namespace: &str,
        identity: &str,
    ) -> Result<Option<Value>> {
        let rv = version(&lease, namespace)?;
        let (_, since) = match &self.observed {
            Some((last, since)) if last == rv => (last.clone(), *since),
            _ => {
                let record = (rv.to_owned(), Instant::now());
                self.observed = Some(record.clone());
                record
            }
        };
        let spec = &mut lease["spec"];
        if spec.is_null() {
            *spec = json!({});
        }
        if !spec.is_object() {
            return Err("invalid lease spec".into());
        }
        let holder = match &spec["holderIdentity"] {
            Value::Null => "",
            Value::String(value) => value.as_str(),
            _ => return Err("invalid lease holder".into()),
        };
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
        if holder != identity {
            self.revoke();
            if !holder.is_empty() {
                let seconds = spec["leaseDurationSeconds"]
                    .as_u64()
                    .filter(|&s| s > 0 && s <= i32::MAX as u64)
                    .ok_or("invalid lease duration")?;
                if since.elapsed() < Duration::from_secs(seconds) {
                    return Ok(None);
                }
            }
            let transitions = spec["leaseTransitions"].as_u64().unwrap_or_default();
            spec["leaseTransitions"] = json!(
                i32::try_from(transitions)?
                    .checked_add(1)
                    .ok_or("lease transition overflow")?
            );
            spec["acquireTime"] = json!(stamp);
        }
        spec["holderIdentity"] = json!(identity);
        spec["renewTime"] = json!(stamp);
        spec["leaseDurationSeconds"] = json!(DURATION);
        Ok(Some(lease))
    }

    fn confirm(&mut self, env: &str, started: Instant) -> Result<Grant> {
        if started.elapsed() >= DEADLINE {
            return Err("lease acknowledgment too late".into());
        }
        if self.grant.as_ref().is_some_and(|g| g.check().is_err()) {
            self.revoke();
        }
        let grant = self.grant.get_or_insert_with(|| Grant {
            term: Uuid::new_v4().to_string(),
            env: env.into(),
            valid_until: Arc::new(Mutex::new(None)),
        });
        *grant.valid_until.lock().expect("grant lock") = Some(started + DEADLINE);
        Ok(grant.clone())
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.revoke();
    }
}

fn version<'a>(lease: &'a Value, namespace: &str) -> Result<&'a str> {
    let meta = &lease["metadata"];
    if meta["namespace"] != namespace
        || meta["name"] != LEASE
        || lease["apiVersion"] != "coordination.k8s.io/v1"
        || lease["kind"] != "Lease"
    {
        return Err("unexpected Kubernetes Lease scope".into());
    }
    meta["resourceVersion"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing lease resourceVersion".into())
}

#[derive(Debug)]
pub struct Election {
    client: Client,
    url: Url,
    token: Option<PathBuf>,
    identity: String,
    namespace: String,
    env: String,
    state: tokio::sync::Mutex<State>,
}

impl Election {
    pub fn in_cluster(env: &str) -> Result<Self> {
        let path = PathBuf::from(ACCOUNT);
        let ns = std::fs::read_to_string(path.join("namespace"))?;
        let pod = std::env::var("POD_UID")?;
        if ns.trim() != crate::namespace(env) || Uuid::parse_str(&pod)?.is_nil() {
            return Err("wrong namespace or pod identity".into());
        }
        let ca = Certificate::from_pem(&std::fs::read(path.join("ca.crt"))?)?;
        Self::build(
            env,
            &pod,
            Url::parse("https://kubernetes.default.svc/")?,
            Some(ca),
        )
    }

    /// A dedicated loopback kubectl proxy scoped to a disposable kind cluster.
    pub fn local_proxy(env: &str, pod: Uuid, origin: &str) -> Result<Self> {
        let url = Url::parse(origin)?;
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !env.starts_with("local-")
        {
            return Err("expected isolated Kubernetes proxy".into());
        }
        Self::build(env, &pod.to_string(), url, None)
    }

    fn build(env: &str, pod: &str, origin: Url, ca: Option<Certificate>) -> Result<Self> {
        if env.is_empty()
            || env.len() > 60
            || !env
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("invalid deployment environment".into());
        }
        let namespace = crate::namespace(env);
        let url = origin.join(&format!(
            "apis/coordination.k8s.io/v1/namespaces/{namespace}/leases/{LEASE}"
        ))?;
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(2));
        let token = if let Some(ca) = ca {
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(ca);
            Some(PathBuf::from(ACCOUNT).join("token"))
        } else {
            None
        };
        Ok(Self {
            client: builder.build()?,
            url,
            token,
            identity: format!("{pod}:{}", Uuid::new_v4()),
            namespace,
            env: env.to_owned(),
            state: Default::default(),
        })
    }

    pub async fn tick(&self) -> Result<Option<Grant>> {
        let mut state = self.state.lock().await;
        let result = tokio::time::timeout(RENEW, self.update(&mut state)).await;
        if !matches!(result, Ok(Ok(Some(_)))) {
            state.revoke();
        }
        result?
    }

    async fn update(&self, state: &mut State) -> Result<Option<Grant>> {
        let started = Instant::now();
        let mut read = self.client.get(self.url.clone());
        let mut write = self.client.put(self.url.clone());
        if let Some(path) = &self.token {
            let token = tokio::fs::read_to_string(path).await?;
            read = read.bearer_auth(token.trim());
            write = write.bearer_auth(token.trim());
        }
        let lease = read.send().await?.error_for_status()?.json().await?;
        let Some(proposal) = state.propose(lease, &self.namespace, &self.identity)? else {
            return Ok(None);
        };
        let reply = write.json(&proposal).send().await?;
        if reply.status() == reqwest::StatusCode::CONFLICT {
            return Ok(None);
        }
        let receipt: Value = reply.error_for_status()?.json().await?;
        if version(&receipt, &self.namespace)? == version(&proposal, &self.namespace)?
            || receipt["spec"]["holderIdentity"] != self.identity
            || receipt["spec"]["leaseDurationSeconds"] != DURATION
        {
            return Err("unconfirmed lease update".into());
        }
        Ok(Some(state.confirm(&self.env, started)?))
    }
}

#[cfg(test)]
pub(crate) fn held_term(env: &str) -> Result<(impl Drop, Grant)> {
    let mut state = State::default();
    let grant = state.confirm(env, Instant::now())?;
    Ok((state, grant))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn takeover_uses_resource_version_and_revokes_late_callbacks() -> Result<()> {
        let mut a = State::default();
        let mut b = State::default();
        let empty = json!({"apiVersion":"coordination.k8s.io/v1","kind":"Lease",
            "metadata":{"name":LEASE,"namespace":"cp-local","resourceVersion":"1"}});
        for field in ["namespace", "name", "resourceVersion"] {
            let mut wrong = empty.clone();
            wrong["metadata"][field] = json!("");
            assert!(a.propose(wrong, "cp-local", "A").is_err());
        }
        let mut held = a.propose(empty, "cp-local", "A")?.unwrap();
        let first = a.confirm("local", Instant::now())?;
        assert!(first.authorize("other").is_err());
        assert!(b.propose(held.clone(), "cp-local", "B")?.is_none());
        tokio::time::advance(RENEW).await;
        held["metadata"]["resourceVersion"] = json!("2");
        held = a.propose(held, "cp-local", "A")?.unwrap();
        assert_eq!(first.id(), a.confirm("local", Instant::now())?.id());
        assert!(b.propose(held.clone(), "cp-local", "B")?.is_none());
        tokio::time::advance(DEADLINE).await;
        assert!(first.check().is_err());
        assert!(b.propose(held.clone(), "cp-local", "B")?.is_none());
        tokio::time::advance(RENEW).await;
        let claim = b.propose(held, "cp-local", "B")?.unwrap();
        assert_eq!(claim["metadata"]["resourceVersion"], "2");
        assert_eq!(claim["spec"]["leaseTransitions"], 2);
        let second = b.confirm("local", Instant::now())?;
        b.revoke();
        assert!(second.check().is_err());
        assert_ne!(second.id(), b.confirm("local", Instant::now())?.id());
        Ok(())
    }
}
