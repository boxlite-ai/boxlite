//! Short, serialized decisions. No pool connection is held across a cloud call.
//! A lost commit response requires a fresh snapshot, never another POST.
use crate::{Result, leader_election::Grant};
use const_format::concatcp;
use cp_database::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;
type Tx = Transaction<'static, Postgres>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewPlan {
    pub plan_id: String,
    pub request_id: String,
    pub action: String,
    pub target_count: u32,
    pub config_version: u64,
    pub request_spec: Value,
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub spec: NewPlan,
    pub status: String,
    pub summary: Value,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Control {
    pub revision: i64,
    pub stable_candidate_tag: Option<String>,
    pub stable_manifest_sha256: Option<String>,
    pub pause_state: String,
    pub release_id: Option<String>,
    pub scale_in_suspended: bool,
    pub suspend_until_ms: Option<u64>,
    pub renew_until_ms: Option<u64>,
    pub pause_reason: Option<String>,
    pub pause_request_id: Option<String>,
    pub paused_at_ms: Option<u64>,
    pub(crate) pause_tag: Option<String>,
    pub(crate) pause_sha256: Option<String>,
    #[serde(skip_serializing)]
    pub(crate) writer_term: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub control: Control,
    pub plans: Vec<Plan>,
}

impl Snapshot {
    pub fn has_inflight(&self) -> bool {
        self.plans
            .iter()
            .any(|p| matches!(p.spec.action.as_str(), "create" | "grow_disk" | "drain"))
    }

    pub fn manual(&self, action: &str, now_ms: u64) -> Option<u32> {
        self.plans
            .iter()
            .find(|p| {
                p.spec.action == action
                    && p.status == "active"
                    && p.spec.expires_at_ms.is_none_or(|t| t > now_ms)
            })
            .map(|p| p.spec.target_count)
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    pub(crate) db: Database,
    pub env: String,
    pub region: String,
    pub pool_id: String,
    project: String,
}

fn millis(row: &PgRow, key: &str) -> Result<Option<u64>> {
    Ok(row
        .try_get::<Option<i64>, _>(key)?
        .map(u64::try_from)
        .transpose()?)
}

fn read_plan(row: PgRow) -> Result<Plan> {
    Ok(Plan {
        spec: NewPlan {
            plan_id: row.try_get("plan_id")?,
            request_id: row.try_get("request_id")?,
            action: row.try_get("action")?,
            target_count: row.try_get::<i64, _>("target_count")?.try_into()?,
            config_version: row.try_get::<i64, _>("config_version")?.try_into()?,
            request_spec: serde_json::from_str(row.try_get("payload")?)?,
            expires_at_ms: millis(&row, "expires_ms")?,
        },
        status: row.try_get("status")?,
        summary: serde_json::from_str(row.try_get("progress")?)?,
        revision: row.try_get("revision")?,
    })
}

const PLAN_COLUMNS: &str = "SELECT plan_id,request_id,action,target_count,config_version,
    request_spec::text AS payload,(extract(epoch FROM expires_at)*1000)::bigint AS expires_ms,
    status,summary::text AS progress,revision FROM scaling_plan
    WHERE env=$1 AND pool_id=$2 AND region_id=$3";
const OPEN: &str = "status NOT IN ('delivered','deleted','failed','cancelled','expired')";

impl Store {
    pub fn new(db: Database, env: &str, region: &str, project: &str) -> Result<Self> {
        if [env, region, project].iter().any(|s| {
            s.is_empty()
                || s.len() > 63
                || !s.as_bytes()[0].is_ascii_lowercase()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err("invalid scaling scope".into());
        }
        Ok(Self {
            db,
            env: env.to_owned(),
            region: region.to_owned(),
            pool_id: format!("{env}-{region}-next"),
            project: project.to_owned(),
        })
    }

    async fn lock(&self, grant: &Grant) -> Result<Tx> {
        grant.authorize(&self.env)?;
        let mut tx = self.db.begin().await?;
        // Always pool first, then the shared project's quota and subnet budget.
        for scope in [
            format!("pool:{}", self.pool_id),
            format!("project:{}", self.project),
        ] {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
                .bind(scope)
                .execute(&mut *tx)
                .await?;
        }
        grant.check()?;
        Ok(tx)
    }

    async fn control(&self, tx: &mut Tx) -> Result<Control> {
        let r=sqlx::query("SELECT revision,writer_term,stable_candidate_tag,stable_manifest_sha256,
            pause_state,release_id,pause_reason,pause_request_id,pause_tag,pause_sha256,
            scale_in_suspended AND (suspend_until IS NULL OR suspend_until>clock_timestamp()) AS suspended,
            (extract(epoch FROM suspend_until)*1000)::bigint AS suspend_ms,
            (extract(epoch FROM paused_at)*1000)::bigint AS paused_ms,
            (extract(epoch FROM renew_until)*1000)::bigint AS renew_ms
            FROM pool_control WHERE env=$1 AND pool_id=$2 AND region_id=$3")
            .bind(&self.env).bind(&self.pool_id).bind(&self.region).fetch_one(&mut **tx).await?;
        Ok(Control {
            revision: r.try_get("revision")?,
            writer_term: r.try_get("writer_term")?,
            stable_candidate_tag: r.try_get("stable_candidate_tag")?,
            stable_manifest_sha256: r.try_get("stable_manifest_sha256")?,
            pause_state: r.try_get("pause_state")?,
            release_id: r.try_get("release_id")?,
            scale_in_suspended: r.try_get("suspended")?,
            suspend_until_ms: millis(&r, "suspend_ms")?,
            renew_until_ms: millis(&r, "renew_ms")?,
            pause_reason: r.try_get("pause_reason")?,
            pause_request_id: r.try_get("pause_request_id")?,
            paused_at_ms: millis(&r, "paused_ms")?,
            pause_tag: r.try_get("pause_tag")?,
            pause_sha256: r.try_get("pause_sha256")?,
        })
    }

    async fn read(&self, tx: &mut Tx) -> Result<Snapshot> {
        let control = self.control(tx).await?;
        let rows = sqlx::query(concatcp!(PLAN_COLUMNS, " AND ", OPEN, " ORDER BY plan_id"))
            .bind(&self.env)
            .bind(&self.pool_id)
            .bind(&self.region)
            .fetch_all(&mut **tx)
            .await?;
        Ok(Snapshot {
            control,
            plans: rows.into_iter().map(read_plan).collect::<Result<_>>()?,
        })
    }

    pub async fn complete_pause(&self, grant: &Grant) -> Result<bool> {
        let (mut tx, snapshot) = self.decision(grant).await?;
        let c = &snapshot.control;
        if c.pause_state != "pausing" || snapshot.has_inflight() {
            return Ok(false);
        }
        let revision: i64 = sqlx::query_scalar(
            "UPDATE pool_control SET pause_state='paused',revision=revision+1
            WHERE env=$1 AND pool_id=$2 AND revision=$3 AND release_id=$4 AND pause_state='pausing'
            RETURNING revision",
        )
        .bind(&self.env)
        .bind(&self.pool_id)
        .bind(c.revision)
        .bind(&c.release_id)
        .fetch_one(&mut *tx)
        .await?;
        let changed = sqlx::query(
            "UPDATE scaler_operation SET result=result ||
             jsonb_build_object('status','completed','revision',$4::bigint)
             WHERE env=$1 AND pool_id=$2 AND request_id=$3",
        )
        .bind(&self.env)
        .bind(&self.pool_id)
        .bind(&c.pause_request_id)
        .bind(revision)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err("missing pause operation".into());
        }
        self.commit(tx, grant).await?;
        Ok(true)
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        let mut tx = self.db.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let snapshot = self.read(&mut tx).await?;
        self.db.commit(tx).await?;
        Ok(snapshot)
    }

    pub async fn history(&self, plan_id: &str) -> Result<Option<Plan>> {
        sqlx::query(concatcp!(PLAN_COLUMNS, " AND plan_id=$4"))
            .bind(&self.env)
            .bind(&self.pool_id)
            .bind(&self.region)
            .bind(plan_id)
            .fetch_optional(self.db.pool())
            .await?
            .map(read_plan)
            .transpose()
    }

    pub async fn histories(&self, ids: &[String]) -> Result<Vec<Plan>> {
        let mut result = Vec::with_capacity(ids.len());
        let sql = concatcp!(PLAN_COLUMNS, " AND plan_id=ANY($4::text[])");
        for batch in ids.chunks(256) {
            let rows = sqlx::query(sql)
                .bind(&self.env)
                .bind(&self.pool_id)
                .bind(&self.region)
                .bind(batch)
                .fetch_all(self.db.pool())
                .await?;
            for row in rows {
                result.push(read_plan(row)?);
            }
        }
        Ok(result)
    }

    pub async fn takeover(&self, grant: &Grant) -> Result<Snapshot> {
        let mut tx = self.lock(grant).await?;
        let control = self.control(&mut tx).await?;
        if control.writer_term.as_deref() != Some(grant.id()) {
            let changed = sqlx::query(
                "UPDATE pool_control SET writer_term=$3
                WHERE env=$1 AND pool_id=$2 AND revision=$4",
            )
            .bind(&self.env)
            .bind(&self.pool_id)
            .bind(grant.id())
            .bind(control.revision)
            .execute(&mut *tx)
            .await?;
            if changed.rows_affected() != 1 {
                return Err("lost pool control revision".into());
            }
            sqlx::query(concatcp!(
                "UPDATE scaling_plan SET revision=revision+1,updated_at=now()
                WHERE env=$1 AND pool_id=$2 AND region_id=$3 AND ",
                OPEN
            ))
            .bind(&self.env)
            .bind(&self.pool_id)
            .bind(&self.region)
            .execute(&mut *tx)
            .await?;
        }
        let snapshot = self.read(&mut tx).await?;
        self.commit(tx, grant).await?;
        Ok(snapshot)
    }

    pub(crate) async fn commit(&self, tx: Tx, grant: &Grant) -> Result<()> {
        grant.authorize(&self.env)?;
        self.db.commit(tx).await?;
        grant.check()
    }

    pub(crate) async fn decision(&self, grant: &Grant) -> Result<(Tx, Snapshot)> {
        let mut tx = self.lock(grant).await?;
        let snapshot = self.read(&mut tx).await?;
        if snapshot.control.writer_term.as_deref() != Some(grant.id()) {
            return Err("takeover required before mutation".into());
        }
        Ok((tx, snapshot))
    }

    pub async fn create(&self, grant: &Grant, expected: &Snapshot, spec: &NewPlan) -> Result<Plan> {
        let (mut tx, current) = self.decision(grant).await?;
        if &current != expected
            || current.control.pause_state != "active"
            || current.control.stable_candidate_tag.is_none()
            || !matches!(spec.action.as_str(), "create" | "grow_disk" | "drain")
            || (spec.action == "create"
                && (spec.request_spec["tag"].as_str()
                    != current.control.stable_candidate_tag.as_deref()
                    || spec.request_spec["manifest_sha256"].as_str()
                        != current.control.stable_manifest_sha256.as_deref()
                    || spec.request_spec["config_version"] != spec.config_version
                    || spec.request_spec["project"] != self.project
                    || spec.request_spec["pool_id"] != self.pool_id
                    || spec.request_spec["region"] != self.region
                    || spec.request_spec["plan_id"] != spec.plan_id
                    || spec.request_spec["request_id"] != spec.request_id
                    || spec.request_spec["count"] != spec.target_count))
            || spec.target_count == 0
            || (spec.action == "drain" && spec.target_count != 1)
        {
            return Err("plan no longer authorized".into());
        }
        let plan = self.insert(&mut tx, spec, "planned").await?;
        self.commit(tx, grant).await?;
        Ok(plan)
    }

    pub(crate) async fn insert(&self, tx: &mut Tx, spec: &NewPlan, status: &str) -> Result<Plan> {
        if spec.plan_id.is_empty()
            || Uuid::parse_str(&spec.request_id)?.is_nil()
            || !spec.request_spec.is_object()
            || spec.config_version == 0
        {
            return Err("invalid scaling plan".into());
        }
        sqlx::query(
            "INSERT INTO scaling_plan(plan_id,request_id,env,pool_id,region_id,action,target_count,
            config_version,request_spec,expires_at,status,target_instances,revision)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::text::jsonb,to_timestamp($10::bigint/1000.0),$11,
             CASE WHEN $6='drain' THEN jsonb_build_array($9::text::jsonb) END,1)",
        )
        .bind(&spec.plan_id)
        .bind(&spec.request_id)
        .bind(&self.env)
        .bind(&self.pool_id)
        .bind(&self.region)
        .bind(&spec.action)
        .bind(i64::from(spec.target_count))
        .bind(i64::try_from(spec.config_version)?)
        .bind(spec.request_spec.to_string())
        .bind(spec.expires_at_ms.map(i64::try_from).transpose()?)
        .bind(status)
        .execute(&mut **tx)
        .await?;
        Ok(Plan {
            spec: spec.clone(),
            status: status.into(),
            summary: serde_json::json!({}),
            revision: 1,
        })
    }

    /// Only a successful transition into submitting or deleting authorizes a
    /// cloud request. A same-state receipt update cannot authorize a retry.
    pub async fn advance(
        &self,
        grant: &Grant,
        plan: &Plan,
        status: &str,
        summary: Value,
    ) -> Result<Plan> {
        let expected = self.snapshot().await?;
        self.advance_checked(grant, plan, status, summary, &expected)
            .await
    }

    pub async fn advance_checked(
        &self,
        grant: &Grant,
        plan: &Plan,
        status: &str,
        summary: Value,
        expected: &Snapshot,
    ) -> Result<Plan> {
        let (mut tx, snapshot) = self.decision(grant).await?;
        if &snapshot != expected
            || !snapshot.plans.contains(plan)
            || !transition(plan, status, &snapshot.control.pause_state)
        {
            return Err("stale plan, invalid phase or paused pool".into());
        }
        let revision=sqlx::query_scalar("UPDATE scaling_plan SET status=$6,revision=revision+1,updated_at=now(),
            summary=$7::text::jsonb,
            operation_id=coalesce($7::text::jsonb->>'operation_id',operation_id),
            operation_group_id=coalesce($7::text::jsonb->>'operation_group_id',operation_group_id),
            target_instances=CASE WHEN action='drain' THEN jsonb_build_array(
                request_spec || coalesce($7::text::jsonb->'target','{}'::jsonb)
                  || jsonb_strip_nulls(jsonb_build_object('operation_id',
                      coalesce($7::text::jsonb->>'operation_id',operation_id)))) END
            WHERE plan_id=$1 AND revision=$2 AND status=$3 AND env=$4 AND pool_id=$5
            AND ($3<>'planned' OR $6='cancelled' OR expires_at IS NULL OR expires_at>clock_timestamp())
            RETURNING revision")
            .bind(&plan.spec.plan_id).bind(plan.revision).bind(&plan.status).bind(&self.env)
            .bind(&self.pool_id).bind(status).bind(summary.to_string()).fetch_one(&mut *tx).await?;
        self.commit(tx, grant).await?;
        Ok(Plan {
            spec: plan.spec.clone(),
            status: status.into(),
            summary,
            revision,
        })
    }
}

fn transition(plan: &Plan, next: &str, pause: &str) -> bool {
    if next == plan.status {
        return true;
    }
    match (plan.spec.action.as_str(), plan.status.as_str(), next) {
        ("create" | "grow_disk", "planned", "submitting")
        | ("drain", "planned", "draining")
        | ("drain", "draining", "deleting") => pause == "active",
        ("create" | "grow_disk" | "drain", "planned", "cancelled")
        | ("create" | "grow_disk", "submitting", "delivered" | "failed")
        | ("drain", "draining", "cancelling")
        | ("drain", "cancelling", "cancelled" | "resuming")
        | ("drain", "resuming", "cancelled")
        | ("drain", "deleting", "deleted") => true,
        _ => false,
    }
}

impl Store {
    pub async fn recent(&self, now_ms: u64) -> Result<(u64, u32)> {
        self.recent_for(now_ms, crate::observations::ScaleIn::STANDARD)
            .await
    }

    pub(crate) async fn recent_for(
        &self,
        now_ms: u64,
        scale_in: crate::observations::ScaleIn,
    ) -> Result<(u64, u32)> {
        let (last, count): (i64, i64) = sqlx::query_as(
            "SELECT
            coalesce((SELECT (extract(epoch FROM updated_at)*1000)::bigint FROM scaling_plan
                WHERE env=$1 AND pool_id=$2 AND region_id=$3 AND status='delivered'
                ORDER BY updated_at DESC LIMIT 1),0),
            (SELECT count(*) FROM scaling_plan WHERE env=$1 AND pool_id=$2 AND region_id=$3
                AND status='deleted' AND updated_at > to_timestamp($4::bigint/1000.0))",
        )
        .bind(&self.env)
        .bind(&self.pool_id)
        .bind(&self.region)
        .bind(i64::try_from(now_ms.saturating_sub(scale_in.rate_ms))?)
        .fetch_one(self.db.pool())
        .await?;
        Ok((last.try_into()?, count.try_into()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "make cp-scaler-ha-test creates a migrated, disposable PostgreSQL database"]
    async fn rolling_reclamation_window() -> Result<()> {
        let url = std::env::var("CP_HA_DATABASE")?;
        assert!(
            url.starts_with("postgres://cp:")
                && url.contains("@127.0.0.1:")
                && url.ends_with("/scaler_ha")
        );
        let db = Database::connect(&url, &Default::default()).await?;
        sqlx::query(
            "INSERT INTO scaling_plan
            (plan_id,request_id,region_id,target_count,status,revision,env,pool_id,updated_at)
            SELECT e,e,'us-east5',1,'deleted',1,e,e || '-us-east5-next',to_timestamp(1000)
            FROM unnest(ARRAY['ultra','stage']) AS e",
        )
        .execute(db.pool())
        .await?;
        let store = Store::new(db, "ultra", "us-east5", "example-ultra")?;
        let timing = crate::observations::ScaleIn::ULTRA_TEST;
        assert_eq!(store.recent_for(1_059_999, timing).await?, (0, 1));
        assert_eq!(store.recent_for(1_060_000, timing).await?, (0, 0));
        assert_eq!(store.recent(1_060_000).await?, (0, 1));
        assert_eq!(store.recent(1_600_000).await?, (0, 0));
        Ok(())
    }

    #[test]
    fn pausing_allows_receipts_and_cancellation_only() {
        let mut plan = Plan {
            spec: NewPlan {
                plan_id: "x".into(),
                action: "create".into(),
                request_id: Uuid::new_v4().to_string(),
                target_count: 2,
                config_version: 42,
                expires_at_ms: None,
                request_spec: serde_json::json!({}),
            },
            status: "planned".into(),
            revision: 1,
            summary: Value::Null,
        };
        assert!(!transition(&plan, "submitting", "pausing"));
        assert!(transition(&plan, "submitting", "active"));
        assert!(!transition(&plan, "delivered", "active"));
        plan.status = "submitting".into();
        assert!(transition(&plan, "delivered", "paused"));
        plan.spec.action = "drain".into();
        plan.status = "draining".into();
        assert!(!transition(&plan, "deleting", "pausing"));
        assert!(transition(&plan, "cancelling", "pausing"));
        plan.status = "deleting".into();
        assert!(!transition(&plan, "cancelled", "active"));
    }
}
