use super::*;
use crate::{
    BoxCredential, Identity,
    store::{
        accounts::{Accounts, PRINCIPAL, Principal},
        runner::Lease,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_contracts::dispatch::{ExecRequest, ExecutionOutcome, ExecutionResult};
use prost::Message;
use uuid::Uuid;

pub(super) const DENIED: ApiError = ApiError::new(403, "permission_denied");
pub(super) const UNAUTHENTICATED: ApiError = ApiError::new(401, "unauthenticated");
const DATABASE: ApiError = ApiError::new(503, "database_error");
pub(crate) const STATE: ApiError = ApiError::new(409, "invalid_state");

#[derive(Clone)]
pub(crate) struct Authorization {
    pub who: Identity,
    pub target: ResultOf<Target>,
    pub(super) principal: Option<Principal>,
}

#[derive(Clone)]
pub(crate) struct Target {
    pub binding: ExecRequest,
    pub lease: Option<Lease>,
    pub state: String,
    pub pending: bool,
    pub body: Option<Value>,
    pub resume: bool,
    pub admitted: bool,
    pub failure: Option<ApiError>,
}

// Keep authentication and target selection in a single primary snapshot.
// A tombstoned exact ID still shadows a namesake. The UNION branches have
// separate index probes, and the second match is enough to prove ambiguity.
const LOOKUP: &str = r#"
, exact AS (
    SELECT b.box_id FROM principal p JOIN box_lifecycle b ON b.org_id=p.org
    WHERE b.box_id=$2 AND b.region_id=$3
), matches AS (
    SELECT box_id FROM exact
    UNION ALL
    SELECT b.box_id FROM principal p JOIN box_lifecycle b ON b.org_id=p.org
    WHERE b.name=$2 AND b.region_id=$3 AND NOT b.delete_requested
      AND b.state <> 'DESTROYED' AND NOT EXISTS (SELECT FROM exact)
    LIMIT 2
)
SELECT p.*, p.org::text AS account_org, b.box_id, b.state,
       b.runner_id::text, b.instance_id, b.owner_version, b.box_version, b.run_epoch,
       (b.usage_start_ms IS NOT NULL AND b.usage_epoch=b.run_epoch) IS TRUE AS admitted,
       EXISTS(SELECT FROM box_lifecycle_intent i WHERE i.org_id=p.org
              AND i.box_id=b.box_id AND i.target_version>b.box_version) AS pending,
       CASE WHEN NOT $4 OR b.state IN ('STOPPED','FAILED') THEN b.creation_response END AS proof,
       CASE WHEN NOT $4 THEN to_char(b.updated_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') END AS updated
FROM principal p LEFT JOIN matches m ON true
LEFT JOIN box_lifecycle b ON b.box_id=m.box_id AND b.org_id=p.org AND b.region_id=$3
    AND NOT b.delete_requested AND b.state <> 'DESTROYED'
"#;

const VERIFIED: &str = "WITH principal AS (SELECT $5::text::uuid AS org, $1::text AS caller)";

impl LifecycleStore {
    pub(crate) async fn authorize(
        &self,
        credential: BoxCredential,
        org: Option<Uuid>,
        id: &str,
        write: bool,
    ) -> ResultOf<Authorization> {
        let (query, key, org, verified) = match credential {
            BoxCredential::ApiKeyDigest(hash) => (
                const_format::concatcp!(
                    "WITH requested AS (SELECT $5::text::uuid AS org), ",
                    PRINCIPAL,
                    LOOKUP
                ),
                hash,
                org,
                None,
            ),
            BoxCredential::Verified(mut who) => {
                let current = Uuid::parse_str(&who.org_id).map_err(|_| UNAUTHENTICATED)?;
                if org.is_some_and(|id| id != current) {
                    return Err(DENIED);
                }
                who.org_id = current.to_string();
                (
                    const_format::concatcp!(VERIFIED, LOOKUP),
                    who.caller_id.clone(),
                    Some(current),
                    Some(who),
                )
            }
        };
        let deadline = Accounts::deadline();
        let rows = sqlx::query(query)
            .bind(key)
            .bind(id)
            .bind(&self.region)
            .bind(write)
            .bind(org.map(|u| u.to_string()))
            .fetch_all(self.db.pool())
            .await
            .map_err(|_| DATABASE)?;
        let row = rows.first().ok_or(UNAUTHENTICATED)?;
        let (who, principal) = if let Some(who) = verified {
            (who, None)
        } else {
            let p = Principal::from_row(row, deadline);
            if p.expires <= crate::now() {
                return Err(UNAUTHENTICATED);
            }
            if !p.active
                || (!p.admin && (!p.home || !p.member || (write && !p.who.permissions.write)))
            {
                return Err(DENIED);
            }
            (p.who.clone(), Some(p))
        };
        if who.caller_id.is_empty() {
            return Err(UNAUTHENTICATED);
        }
        let target = if rows.len() > 1 {
            Err(STATE)
        } else {
            target(row, &who, write)
        };
        Ok(Authorization {
            who,
            target,
            principal,
        })
    }
}

fn target(row: &PgRow, who: &Identity, write: bool) -> ResultOf<Target> {
    let id = row.get::<Option<String>, _>("box_id").ok_or(NOT_FOUND)?;
    let state: String = row.get("state");
    let mut body = None;
    let mut resume = false;
    let mut failure = None;
    if let Some(bytes) = row.get::<Option<&[u8]>, _>("proof") {
        let mut proof = value(bytes)?;
        let mut response = proof["body"].take();
        if state == "FAILED" {
            // Failed Creates have a null response; their dispatch receipt is
            // the only evidence of the failure. Never expose its diagnostic.
            if !write {
                return Err(NOT_FOUND);
            }
            let wire = STANDARD
                .decode(proof["dispatch"].as_str().ok_or(DATABASE)?)
                .map_err(|_| DATABASE)?;
            let saved = ExecutionResult::decode(wire.as_slice()).map_err(|_| DATABASE)?;
            if saved.box_id != id
                || saved.org_id != who.org_id
                || saved.outcome() != ExecutionOutcome::Failed
            {
                return Err(DATABASE);
            }
            failure = Some(match saved.error_code.as_str() {
                "IMAGE_PULL_FAILED" => ApiError::new(422, "image_pull_failed"),
                "INVALID_INPUT" => crate::INVALID,
                "NAME_CONFLICT" => STATE,
                _ => ApiError::new(503, "engine_unavailable"),
            });
        } else {
            if response["box_id"] != id {
                return Err(DATABASE);
            }
            resume = response["auto_resume"] == true;
            if !write {
                response["status"] = match state.as_str() {
                    "STARTED" => "running",
                    "STOPPED" => "stopped",
                    _ => return Err(NOT_FOUND),
                }
                .into();
                response["updated_at"] = Value::String(row.get("updated"));
                if response["auto_stop"].is_null() {
                    response["auto_stop"] = 0.into();
                }
                body = Some(response);
            }
        }
    }
    Ok(Target {
        lease: None,
        state,
        body,
        resume,
        failure,
        admitted: row.get("admitted"),
        pending: row.get("pending"),
        binding: ExecRequest {
            org_id: who.org_id.clone(),
            box_id: id,
            runner_id: row.get("runner_id"),
            instance_id: row
                .get::<Option<String>, _>("instance_id")
                .unwrap_or_default(),
            owner_version: row.get::<i64, _>("owner_version") as u64,
            box_version: row.get::<i64, _>("box_version") as u64,
            run_epoch: row.get::<i64, _>("run_epoch") as u64,
            ..Default::default()
        },
    })
}
