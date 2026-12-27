//! Join a signed, live instance to the Autoscaler's frozen create request.
//! Both the plan and the prior registration are read only on registration.
use super::Cache;
use crate::{
    ResultOf, UNAVAILABLE, VerifiedRunner,
    service::gce::{DENIED, Instance, Pool},
};
use cp_contracts::{
    dispatch::{ControlState, RegisterRunnerRequest},
    redis::{
        Fields, HashRecord, Key,
        native::{RunnerInfo, valid_binary_digest},
    },
    types::Resources,
};
use cp_database::Database;
use serde::Deserialize;

#[derive(Deserialize)]
struct Batch {
    project: String,
    region: String,
    pool_id: String,
    plan_id: String,
    request_id: String,
    config_version: u64,
    count: u64,
    binary_digest: String,
    native: Native,
    candidate: Candidate,
    #[serde(default)]
    fallback_zones: Vec<String>,
}
#[derive(Deserialize)]
struct Native {
    runtime: String,
    image: String,
}
#[derive(Deserialize)]
struct Candidate {
    zone: String,
    machine: String,
    physical: Resources,
    capabilities: Vec<String>,
}
#[derive(Deserialize)]
struct Drain {
    plan_id: String,
    runner_id: String,
    project_id: String,
    zone: String,
    name: String,
    vm_instance_id: String,
    data_disk_ref: String,
}

impl Batch {
    fn check(&self, pool: &Pool, vm: &Instance, r: &RegisterRunnerRequest) -> ResultOf<()> {
        let c = &self.candidate;
        let physical = r.physical.ok_or(DENIED)?;
        let mut offered = r.capabilities.clone();
        let mut approved = c.capabilities.clone();
        offered.sort_unstable();
        approved.sort_unstable();
        if self.project != pool.project
            || self.region != pool.region
            || self.pool_id != pool.id()
            || self.plan_id != vm.plan
            || self.request_id.is_empty()
            || self.config_version == 0
            || self.count == 0
            || !valid_binary_digest(&self.binary_digest)
            || self.native.image != r.image_digest
            || !valid_binary_digest(&r.image_digest)
            || self.native.runtime != vm.runtime
            || !valid_binary_digest(&format!("sha256:{}", vm.runtime))
            || vm.zone != c.zone && !self.fallback_zones.contains(&vm.zone)
            || c.machine != vm.machine
            || approved != offered
            || physical.cpu_milli != c.physical.cpu_milli
            || physical.cpu_milli == 0
            || !(1..=c.physical.memory_mib).contains(&physical.mem_mib)
            || !(1..=c.physical.disk_bytes).contains(&physical.disk_bytes)
            || physical.disk_bytes > vm.disk_bytes
        {
            return Err(DENIED);
        }
        Ok(())
    }
}

async fn plan(
    db: &Database,
    pool: &Pool,
    vm: &Instance,
    r: &RegisterRunnerRequest,
) -> ResultOf<(Batch, Option<String>)> {
    // A missing or ambiguous decision cannot authorize a host. The same
    // statement sees both the immutable create and any outstanding drain.
    let (create, drains): (String, Vec<Option<String>>) = sqlx::query_as(
        r#"
        SELECT request_spec::text, ARRAY(
            SELECT CASE WHEN request_spec->>'plan_id'=plan_id THEN request_spec::text END
            FROM scaling_plan
            WHERE env=$1 AND pool_id=$2 AND region_id=$3 AND action='drain'
              AND status NOT IN ('deleted','failed','cancelled','expired')
              AND (request_spec->>'runner_id'=$5 OR request_spec->>'vm_instance_id'=$6)
            LIMIT 2
        ) FROM scaling_plan
        WHERE env=$1 AND pool_id=$2 AND region_id=$3 AND action='create'
          AND plan_id=$4 AND status IN ('submitting','delivered')
          AND request_spec->>'request_id'=request_id
          AND request_spec->>'config_version'=config_version::text
          AND request_spec->>'count'=target_count::text
    "#,
    )
    .bind(&pool.env)
    .bind(pool.id())
    .bind(&pool.region)
    .bind(&vm.plan)
    .bind(&r.runner_id)
    .bind(&vm.id)
    .fetch_optional(db.pool())
    .await
    .map_err(|_| UNAVAILABLE)?
    .ok_or(DENIED)?;
    let batch: Batch = serde_json::from_str(&create).map_err(|_| DENIED)?;
    batch.check(pool, vm, r)?;
    let owner = match drains.as_slice() {
        [] => None,
        [Some(row)] => {
            let drain: Drain = serde_json::from_str(row).map_err(|_| DENIED)?;
            if drain.runner_id != r.runner_id
                || drain.project_id != pool.project
                || drain.zone != vm.zone
                || drain.name != vm.name
                || drain.vm_instance_id != vm.id
                || drain.data_disk_ref != vm.disk
                || drain.plan_id.is_empty()
            {
                return Err(DENIED);
            }
            Some(drain.plan_id)
        }
        _ => return Err(DENIED),
    };
    Ok((batch, owner))
}

impl Cache {
    pub async fn verify(
        &self,
        db: &Database,
        pool: &Pool,
        vm: Instance,
        r: &RegisterRunnerRequest,
    ) -> ResultOf<VerifiedRunner> {
        let (batch, drain) = plan(db, pool, &vm, r).await?;
        let old: Fields = self
            .read(redis::cmd("HGETALL").arg(self.key(Key::Registration(&r.runner_id))?))
            .await?;
        let mut verified = VerifiedRunner {
            project_id: pool.project.clone(),
            zone: vm.zone,
            vm_instance_id: vm.id,
            data_disk_ref: vm.disk,
            binary_digest: batch.binary_digest,
            control: ControlState {
                control_version: 1,
                ..Default::default()
            },
            drain_plan_id: None,
        };
        if !old.is_empty() {
            let previous = RunnerInfo::read(&old).map_err(|_| DENIED)?;
            previous
                .check_identity(&pool.project, &pool.region)
                .map_err(|_| DENIED)?;
            if previous.runner_id != r.runner_id
                || previous.vm_instance_id != verified.vm_instance_id
                || previous.zone != verified.zone
                || previous.data_disk_ref != verified.data_disk_ref
                || old.get("disk_identity") != Some(&r.disk_identity)
            {
                return Err(DENIED);
            }
            // A qualified rollout may have superseded the creation binary.
            verified.binary_digest = previous.binary_digest;
            verified.control = ControlState {
                control_version: previous.control_rev,
                draining: previous.draining,
                retiring: match old.get("retiring").map(String::as_str) {
                    Some("0") => false,
                    Some("1") => true,
                    _ => return Err(DENIED),
                },
            };
            verified.drain_plan_id = old.get("drain_plan_id").cloned();
        }
        // Only the owner of an existing stop can change it. If an open plan
        // and the persisted fence disagree, registration must wait.
        if drain.is_some() && (!verified.control.draining || drain != verified.drain_plan_id)
            || verified.binary_digest != r.binary_digest
        {
            return Err(DENIED);
        }
        Ok(verified)
    }
}
