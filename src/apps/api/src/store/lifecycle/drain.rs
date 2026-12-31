//! Compare one execution grant with the primary's original request and current
//! projection. A missing policy on an older plan is not permission to proceed.
use super::LifecycleStore;
use crate::{ApiError, ResultOf, RunnerAuthority, UNAVAILABLE};
use cp_contracts::runner::drain::Target;
use sqlx::Row;

const CHANGED: ApiError = ApiError::new(409, "runner_control_changed");

pub(crate) struct DrainPlan {
    pub initial_revision: u64,
    pub retry_only: bool,
    pub operation_id: Option<String>,
    pub attachments: Option<String>,
}

impl LifecycleStore {
    pub(crate) async fn check_drain_plan(
        &self,
        environment: &str,
        authority: &RunnerAuthority,
        status: &str,
        target: &Target,
    ) -> ResultOf<DrainPlan> {
        let row=sqlx::query(
            "SELECT p.request_id, p.request_spec::text AS original, (p.summary->'target')::text AS current_target,
                    p.operation_id, (p.summary#>'{vm,disks}')::text AS attachments,
                    p.status='draining' AND (c.pause_state='pausing' OR
                        (p.expires_at IS NOT NULL AND p.expires_at <= statement_timestamp())) AS retry_only
             FROM scaling_plan p JOIN pool_control c USING (env, region_id, pool_id)
             WHERE p.env=$1 AND p.region_id=$2 AND p.pool_id=$1||'-'||$2||'-next'
               AND p.plan_id=$3 AND p.action='drain' AND p.status=$4
               AND p.revision=$5 AND c.revision=$6 AND c.writer_term=$7
               AND p.config_version=$8 AND p.target_count=1
               AND (p.status IN ('cancelling','resuming','deleting')
                 OR (p.status='draining' AND c.pause_state IN ('active','pausing')))
               AND CASE WHEN p.status='deleting' THEN
                 p.summary#>'{vm,id}' = p.request_spec->'vm_instance_id'
                 AND p.summary#>'{vm,project}' = p.request_spec->'project_id'
                 AND p.summary#>'{vm,zone}' = p.request_spec->'zone'
                 AND p.summary#>'{vm,name}' = p.request_spec->'name'
                 AND p.target_instances = jsonb_build_array(
                   p.request_spec || (p.summary->'target') ||
                   jsonb_strip_nulls(jsonb_build_object('operation_id',p.operation_id)))
                 AND ((p.operation_id IS NULL AND NOT (p.summary ? 'operation_id')) OR
                     (p.operation_id IS NOT NULL AND p.summary->'operation_id'=to_jsonb(p.operation_id)))
               ELSE p.operation_id IS NULL AND NOT (p.summary ? 'operation_id') END
               AND p.request_spec IS NOT NULL AND p.summary ? 'target'
               AND NOT EXISTS (
                 SELECT FROM scaling_plan other
                 WHERE other.env=p.env AND other.pool_id=p.pool_id AND other.region_id=p.region_id
                   AND other.plan_id<>p.plan_id AND other.action='drain'
                   AND other.status NOT IN ('deleted','failed','cancelled','expired')
                   AND (other.request_spec->>'runner_id'=p.request_spec->>'runner_id'
                     OR other.request_spec->>'vm_instance_id'=p.request_spec->>'vm_instance_id'))",
        )
        .bind(environment)
        .bind(&self.region)
        .bind(&authority.plan_id)
        .bind(status)
        .bind(authority.plan_revision)
        .bind(authority.pool_revision)
        .bind(&authority.writer_term)
        .bind(authority.config_version)
        .fetch_optional(self.db.pool())
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(CHANGED)?;

        let original: &str = row.try_get("original").map_err(|_| UNAVAILABLE)?;
        let current: &str = row.try_get("current_target").map_err(|_| UNAVAILABLE)?;
        let request_id: &str = row.try_get("request_id").map_err(|_| UNAVAILABLE)?;
        let current: Target = serde_json::from_str(current).map_err(|_| CHANGED)?;
        let spec = serde_json::from_str(original).map_err(|_| UNAVAILABLE)?;
        let (initial, _) = Target::original(&authority.plan_id, request_id, spec).ok_or(CHANGED)?;
        if current != *target || !initial.allows_projection(&current) {
            return Err(CHANGED);
        }
        Ok(DrainPlan {
            initial_revision: initial.control_rev,
            retry_only: row.try_get("retry_only").map_err(|_| UNAVAILABLE)?,
            operation_id: row.try_get("operation_id").map_err(|_| UNAVAILABLE)?,
            attachments: row.try_get("attachments").map_err(|_| UNAVAILABLE)?,
        })
    }
}
