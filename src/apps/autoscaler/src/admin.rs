//! Private management endpoints. A command and its operation receipt commit
//! together. Do all slow external verification before taking the pool lock.
pub mod cli;
mod commands;
mod http;
mod replacement;
use crate::{
    Result,
    leader_election::Grant,
    plan_store::{Snapshot, Store},
};
pub use http::serve;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, future::Future};
use uuid::Uuid;

pub trait Verifier: Send + Sync + 'static {
    fn native_replacement(&self) -> bool {
        false
    }
    fn candidates(
        &self,
        _tag: &str,
        _sha: &str,
        _inventory: &Inventory,
    ) -> impl Future<Output = Result<Vec<crate::gcp::Batch>>> + Send {
        async { Err("no delegated delivery capability".into()) }
    }
    fn inventory(&self) -> impl Future<Output = Result<Inventory>> + Send;
    fn manifest(&self, tag: &str, sha256: &str) -> impl Future<Output = Result<()>> + Send;
    fn running(&self, tag: &str, sha256: &str) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Debug, Clone, Serialize)]
pub struct Inventory {
    pub mode: String,
    pub config_version: u64,
    pub min_instances: u32,
    pub max_instances: u32,
    pub instances: u32,
    pub ready: u32,
    pub inflight: u32,
    pub deficit: u32,
    pub verified: bool,
    #[serde(skip_serializing)]
    pub runners: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    request_id: String,
    #[serde(default)]
    reason: String,
    count: Option<u32>,
    ttl_ms: Option<u64>,
    runner: Option<String>,
    release_id: Option<String>,
    expected_revision: Option<i64>,
    expected_tag: Option<String>,
    expected_sha256: Option<String>,
    tag: Option<String>,
    sha256: Option<String>,
    outcome: Option<String>,
    no_dispatch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_request_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    Read,
    Ops,
    Release,
}

impl Role {
    fn allows(self, action: &str) -> bool {
        match action {
            "status" | "operations" => true,
            "reserve" | "scale" | "auto" | "drain" | "suspend-scale-in" | "resume-scale-in" => {
                self == Self::Ops
            }
            "pause" | "renew" | "resume" | "set-stable" | "candidates" | "release-drain" => {
                self == Self::Release
            }
            _ => false,
        }
    }
}

pub struct Admin<V> {
    store: Store,
    verifier: V,
}

fn now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

impl<V: Verifier> Admin<V> {
    pub fn new(store: Store, verifier: V) -> Self {
        Self { store, verifier }
    }

    pub async fn status(&self) -> Result<Value> {
        let snap = self.store.snapshot().await?;
        let mut response = serde_json::to_value(&snap.control)?;
        let ms = now()?;
        let map = response.as_object_mut().ok_or("invalid control status")?;
        map.extend(
            json!({"env":self.store.env,"region":self.store.region,"pool_id":self.store.pool_id,
            "floor":snap.manual("floor",ms),"takeover":snap.manual("takeover",ms),
            "renewal_expired":snap.control.renew_until_ms.is_some_and(|t|t<=ms),
            "unresolved":snap.has_inflight()})
            .as_object()
            .unwrap()
            .clone(),
        );
        if self.verifier.native_replacement() {
            map.insert("native_replacement".into(), Value::Bool(true));
        }
        match self.verifier.inventory().await {
            Ok(inventory) => map.extend(
                serde_json::to_value(inventory)?
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            Err(_) => {
                map.insert("verified".into(), Value::Bool(false));
            }
        }
        Ok(response)
    }

    async fn stored(&self, id: &str) -> Result<Option<(String, String, String)>> {
        Ok(sqlx::query_as(
            "SELECT actor,command::text,result::text FROM scaler_operation
            WHERE env=$1 AND pool_id=$2 AND request_id=$3",
        )
        .bind(&self.store.env)
        .bind(&self.store.pool_id)
        .bind(id)
        .fetch_optional(self.store.db.pool())
        .await?)
    }

    pub async fn operation(&self, id: &str) -> Result<Option<Value>> {
        let Some((_, _, result)) = self.stored(id).await? else {
            return Ok(None);
        };
        let mut value: Value = serde_json::from_str(&result)?;
        if matches!(value["action"].as_str(), Some("drain" | "release-drain"))
            && let Some(p) = self.store.history(id).await?
        {
            value["phase"] = json!(p.status);
            value["status"] = json!(match p.status.as_str() {
                "deleted" => "completed",
                "cancelled" | "failed" => "failed",
                _ => "in_progress",
            });
        }
        Ok(Some(value))
    }

    async fn mutate(&self, grant: &Grant, role: Role, action: &str, cmd: Command) -> Result<Value> {
        if !role.allows(action)
            || Uuid::parse_str(&cmd.request_id)?.is_nil()
            || cmd.reason.len() > 512
        {
            return Err("invalid operation".into());
        }
        grant.check()?;
        let actor = format!("{role:?}");
        let command = json!({"action":action,"parameters":cmd});
        if let Some((owner, prior, _)) = self.stored(&cmd.request_id).await? {
            if owner != actor || serde_json::from_str::<Value>(&prior)? != command {
                return Err("conflicting request ID".into());
            }
            return self
                .operation(&cmd.request_id)
                .await?
                .ok_or_else(|| "missing receipt".into());
        }
        let prior = self.store.snapshot().await?;
        // Pause, renewal and operator safety switches remain available while
        // GCE or registration is unreachable.
        let inventory = if matches!(
            action,
            "reserve"
                | "scale"
                | "drain"
                | "set-stable"
                | "resume"
                | "candidates"
                | "release-drain"
        ) {
            Some(self.verifier.inventory().await?)
        } else {
            None
        };
        if matches!(action, "set-stable" | "resume") {
            let (tag, hash) = cmd.pointer()?;
            self.verifier.manifest(tag, hash).await?;
            if prior.control.stable_candidate_tag.is_some() {
                self.verifier.running(tag, hash).await?;
            }
        }
        let batches = if matches!(action, "candidates" | "release-drain") {
            let inv = inventory.as_ref().ok_or("missing replacement inventory")?;
            self.replacement(action, &cmd, &prior, inv).await?
        } else {
            Vec::new()
        };
        let (mut tx, current) = self.store.decision(grant).await?;
        if inventory.is_some() && prior != current {
            return Err("pool changed while verifying".into());
        }
        let mut change = commands::decide(action, &cmd, &current, inventory.as_ref(), now()?)?;
        if action == "candidates" {
            change.result["plans"] = self.record_candidates(&mut tx, &cmd, batches).await?;
        }
        if let Some(action) = change.replace {
            sqlx::query(
                "UPDATE scaling_plan SET status='cancelled',revision=revision+1,updated_at=now()
                WHERE env=$1 AND pool_id=$2 AND action=$3 AND status='active'",
            )
            .bind(&self.store.env)
            .bind(&self.store.pool_id)
            .bind(action)
            .execute(&mut *tx)
            .await?;
        }
        if action == "pause" {
            // Planned work has not crossed the durable dispatch barrier.
            sqlx::query(
                "UPDATE scaling_plan SET status='cancelled',revision=revision+1,updated_at=now()
                WHERE env=$1 AND pool_id=$2 AND status='planned'",
            )
            .bind(&self.store.env)
            .bind(&self.store.pool_id)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(plan) = &change.plan {
            self.store
                .insert(
                    &mut tx,
                    plan,
                    if matches!(action, "drain" | "release-drain") {
                        "planned"
                    } else {
                        "active"
                    },
                )
                .await?;
        }
        let c = &change.control;
        let ms = |t: Option<u64>| t.map(i64::try_from).transpose();
        let revision:i64=sqlx::query_scalar("UPDATE pool_control SET
            revision=revision+1, pause_state=$4, release_id=$5, pause_reason=$6, pause_request_id=$7,
            paused_at=to_timestamp($8::bigint/1000.0),renew_until=to_timestamp($9::bigint/1000.0),
            scale_in_suspended=$10,suspend_until=to_timestamp($11::bigint/1000.0),
            stable_candidate_tag=$12,stable_manifest_sha256=$13,pause_tag=$14,pause_sha256=$15
            WHERE env=$1 AND pool_id=$2 AND revision=$3 RETURNING revision")
            .bind(&self.store.env).bind(&self.store.pool_id).bind(c.revision)
            .bind(&c.pause_state).bind(&c.release_id).bind(&c.pause_reason).bind(&c.pause_request_id)
            .bind(ms(c.paused_at_ms)?).bind(ms(c.renew_until_ms)?).bind(c.scale_in_suspended)
            .bind(ms(c.suspend_until_ms)?).bind(&c.stable_candidate_tag).bind(&c.stable_manifest_sha256)
            .bind(&c.pause_tag).bind(&c.pause_sha256).fetch_one(&mut *tx).await?;
        change.result["revision"] = json!(revision);
        sqlx::query(
            "INSERT INTO scaler_operation(env,pool_id,request_id,actor,command,result)
            VALUES ($1,$2,$3,$4,$5::text::jsonb,$6::text::jsonb)",
        )
        .bind(&self.store.env)
        .bind(&self.store.pool_id)
        .bind(&cmd.request_id)
        .bind(actor)
        .bind(command.to_string())
        .bind(change.result.to_string())
        .execute(&mut *tx)
        .await?;
        self.store.commit(tx, grant).await?;
        Ok(change.result)
    }
}
