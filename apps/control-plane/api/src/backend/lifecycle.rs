//! Primary-only lifecycle writes and recovery. Never hold a transaction across Runner I/O.
use crate::ApiError;
use base64::{Engine, engine::general_purpose::STANDARD};
use cp_contracts::rpc::{Event, Item, ReservationRef, RouteRef, RunnerResult};
use cp_database::Database;
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};

const UNKNOWN: ApiError = ApiError::new(422, "creation_result_unknown");
const UNAVAILABLE: ApiError = ApiError::new(503, "database_unavailable");
const STALE: ApiError = ApiError::new(409, "stale_box_version");

fn bigint(value: u64) -> Result<i64, ApiError> {
    value.try_into().map_err(|_| UNKNOWN)
}

fn binding(item: &Item) -> Result<&ReservationRef, ApiError> {
    item.reservation
        .as_ref()
        .filter(|r| {
            !r.org_id.is_empty() && !r.operation_id.is_empty() && !item.request_hash.is_empty()
        })
        .ok_or(UNKNOWN)
}

fn receipt(bytes: &[u8]) -> Result<RunnerResult, ApiError> {
    let r = RunnerResult::decode(bytes).map_err(|_| UNKNOWN)?;
    let valid = match r.kind.as_str() {
        "STARTED" => {
            r.instance_id.as_ref().is_some_and(|id| !id.is_empty())
                && r.run_epoch.is_some_and(|v| v > 0)
        }
        "FAILED" => r.instance_id.is_none() && r.run_epoch.is_none(),
        _ => false,
    };
    if !valid || r.wire_version != 1 || r.result_id.is_empty() {
        return Err(UNKNOWN);
    }
    Ok(r)
}

fn verify_stored(row: PgRow, item: &Item) -> Result<Value, ApiError> {
    if row.get::<&str, _>("request_hash") != item.request_hash {
        return Err(ApiError::new(409, "idempotency_request_mismatch"));
    }
    if row.get::<bool, _>("superseded") {
        return Err(STALE);
    }
    let stored: Value =
        serde_json::from_slice(row.get("creation_response")).map_err(|_| UNKNOWN)?;
    let raw = STANDARD
        .decode(stored["result"].as_str().ok_or(UNKNOWN)?)
        .map_err(|_| UNKNOWN)?;
    let original = receipt(&raw)?;
    let body = &stored["body"];
    let request = binding(item)?;
    if original.org_id != request.org_id
        || original.operation_id != request.operation_id
        || original.box_id != row.get::<&str, _>("box_id")
        || i64::from(original.attempt_no) != row.get::<i64, _>("attempt_no")
        || original.result_id != row.get::<&str, _>("creation_result_id")
        || format!("{:x}", Sha256::digest(&raw)) != row.get::<&str, _>("creation_result_hash")
        || (original.kind == "STARTED" && body["box_id"] != original.box_id)
        || (original.kind == "FAILED" && *body != json!({"error":"startup_failed"}))
    {
        return Err(UNKNOWN);
    }
    // A later run or a new owner can replace routing fields, never the creation response.
    if row.get::<i64, _>("owner_version") == 1
        && row.get::<i64, _>("box_version") == 1
        && (original.runner_id != row.get::<&str, _>("runner_id")
            || original.instance_id != row.get::<Option<String>, _>("instance_id")
            || bigint(original.run_epoch.unwrap_or_default())? != row.get::<i64, _>("run_epoch")
            || original.kind != row.get::<&str, _>("state"))
    {
        return Err(UNKNOWN);
    }
    Ok(body.clone())
}

/// Read only on a targeted conflict or recovery path. Absence does not authorize a new attempt.
pub async fn lookup(db: &Database, item: &Item) -> Result<Option<Value>, ApiError> {
    let r = binding(item)?;
    let row = sqlx::query(
        "SELECT box_id,request_hash,attempt_no,creation_result_id,creation_result_hash,
        creation_response,runner_id::text,owner_version,box_version,instance_id,run_epoch,state,
        EXISTS(SELECT FROM box_lifecycle_intent i WHERE i.org_id=b.org_id AND i.box_id=b.box_id
            AND i.target_version>b.box_version) AS superseded
        FROM box_lifecycle b WHERE org_id=$1::text::uuid AND operation_id=$2",
    )
    .bind(&r.org_id)
    .bind(&r.operation_id)
    .fetch_optional(db.pool())
    .await
    .map_err(|_| UNAVAILABLE)?;
    row.map(|row| verify_stored(row, item)).transpose()
}

pub async fn persist(
    db: &Database,
    item: &Item,
    event: &Event,
    body: &Value,
) -> Result<Value, ApiError> {
    let r = binding(item)?;
    let terminal = receipt(&event.result_bytes)?;
    if event.org_id != r.org_id
        || event.operation_id != r.operation_id
        || event.attempt_no != r.attempt_no
        || terminal.kind != event.status
        || terminal.org_id != r.org_id
        || terminal.operation_id != r.operation_id
        || terminal.attempt_no != r.attempt_no
        || terminal.box_id != r.box_id
        || terminal.runner_id != r.runner_id
        || terminal.host_epoch != r.host_epoch
        || terminal.hold_id != r.hold_id
        || r.hold_id.is_empty()
        || r.attempt_no == 0
    {
        return Err(UNKNOWN);
    }
    let response = if terminal.kind == "FAILED" {
        json!({"error":"startup_failed"})
    } else if body["box_id"] == r.box_id {
        body.clone()
    } else {
        return Err(UNKNOWN);
    };
    // Keep the byte-exact proof alongside the response, even after a stop or deletion.
    let stored =
        serde_json::to_vec(&json!({"result":STANDARD.encode(&event.result_bytes),"body":response}))
            .map_err(|_| UNKNOWN)?;
    let mut tx = db.begin().await.map_err(|_| UNAVAILABLE)?;
    // Early Stop/Delete writers use this same transaction lock before allocating a target version.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("{}:{}", r.org_id, r.box_id))
        .execute(&mut *tx)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let row=sqlx::query("INSERT INTO box_lifecycle
        (box_id,org_id,operation_id,request_hash,attempt_no,creation_result_id,creation_result_hash,
         creation_response,region_id,runner_id,owner_version,box_version,run_epoch,instance_id,state,
         created_at,updated_at)
        VALUES ($1,$2::text::uuid,$3,$4,$5,$6,$7,$8,$9,$10::text::uuid,1,1,$11,$12,$13,now(),now())
        ON CONFLICT (org_id,operation_id) DO NOTHING
        RETURNING EXISTS(SELECT FROM box_lifecycle_intent i
            WHERE i.org_id=box_lifecycle.org_id AND i.box_id=box_lifecycle.box_id
            AND i.target_version>box_lifecycle.box_version) AS superseded")
        .bind(&r.box_id).bind(&r.org_id).bind(&r.operation_id).bind(&item.request_hash)
        .bind(i64::from(r.attempt_no)).bind(&terminal.result_id)
        .bind(format!("{:x}",Sha256::digest(&event.result_bytes))).bind(stored)
        .bind(&r.region_id).bind(&r.runner_id).bind(bigint(terminal.run_epoch.unwrap_or_default())?)
        .bind(&terminal.instance_id).bind(&terminal.kind)
        .fetch_optional(&mut *tx).await.map_err(|_|UNAVAILABLE)?;
    match db.commit(tx).await {
        Ok(()) if row.is_some() => {
            if row.is_some_and(|row| row.get("superseded")) {
                return Err(STALE);
            }
            Ok(response)
        }
        Ok(()) | Err(cp_database::Error::UnknownWrite(_)) => lookup(db, item).await?.ok_or(UNKNOWN),
        Err(_) => Err(UNAVAILABLE),
    }
}

/// Only the current committed owner may authorize a new access.
pub async fn route(
    db: &Database,
    org: &str,
    id: &str,
    host_epoch: u64,
) -> Result<RouteRef, ApiError> {
    let row = sqlx::query(
        "SELECT runner_id::text,owner_version,box_version,instance_id,run_epoch
        FROM box_lifecycle b WHERE org_id=$1::text::uuid AND box_id=$2 AND state='STARTED'
        AND NOT delete_requested AND instance_id IS NOT NULL AND run_epoch>0
        AND NOT EXISTS(SELECT FROM box_lifecycle_intent i WHERE i.org_id=b.org_id
            AND i.box_id=b.box_id AND i.target_version>b.box_version)",
    )
    .bind(org)
    .bind(id)
    .fetch_optional(db.pool())
    .await
    .map_err(|_| UNAVAILABLE)?
    .ok_or(ApiError::new(404, "box_not_found"))?;
    Ok(RouteRef {
        org_id: org.to_owned(),
        box_id: id.to_owned(),
        runner_id: row.get("runner_id"),
        host_epoch,
        owner_version: row.get::<i64, _>("owner_version") as u64,
        box_version: row.get::<i64, _>("box_version") as u64,
        run_epoch: row.get::<i64, _>("run_epoch") as u64,
        instance_id: row.get("instance_id"),
        execution_id: None,
    })
}

pub async fn stopped(db: &Database, route: &RouteRef) -> Result<(), ApiError> {
    let changed=sqlx::query("UPDATE box_lifecycle SET state='STOPPED',box_version=box_version+1,updated_at=now()
        WHERE org_id=$1::text::uuid AND box_id=$2 AND runner_id=$3::text::uuid AND owner_version=$4
        AND box_version=$5 AND run_epoch=$6 AND instance_id=$7 AND state='STARTED' AND NOT delete_requested")
        .bind(&route.org_id).bind(&route.box_id).bind(&route.runner_id)
        .bind(bigint(route.owner_version)?).bind(bigint(route.box_version)?)
        .bind(bigint(route.run_epoch)?).bind(&route.instance_id)
        .execute(db.pool()).await.map_err(|_|UNKNOWN)?;
    if changed.rows_affected() != 1 {
        return Err(STALE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn attempt(org: &str, op: &str, state: &str) -> (Item, Event, Value) {
        let binding = ReservationRef {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: 1,
            box_id: Uuid::new_v4().simple().to_string()[..12].into(),
            runner_id: Uuid::new_v4().to_string(),
            host_epoch: 7,
            hold_id: "hold".into(),
            region_id: "local".into(),
            ..Default::default()
        };
        let receipt = RunnerResult {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: 1,
            host_epoch: 7,
            box_id: binding.box_id.clone(),
            runner_id: binding.runner_id.clone(),
            hold_id: "hold".into(),
            wire_version: 1,
            kind: state.into(),
            instance_id: (state == "STARTED").then(|| "instance".into()),
            run_epoch: (state == "STARTED").then_some(1),
            result_id: Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let event = Event {
            org_id: org.into(),
            operation_id: op.into(),
            status: state.into(),
            attempt_no: 1,
            result_bytes: receipt.encode_to_vec(),
            ..Default::default()
        };
        let body = json!({"box_id":binding.box_id});
        (
            Item {
                reservation: Some(binding),
                request_hash: "hash".into(),
                ..Default::default()
            },
            event,
            body,
        )
    }

    #[tokio::test]
    #[ignore = "isolated CP_DATABASE_URL"]
    async fn original_result_wins_and_stale_start_cannot_reopen_access() {
        let url = url::Url::parse(&std::env::var("CP_DATABASE_URL").unwrap()).unwrap();
        assert_eq!(url.scheme(), "postgres");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.query().is_none() && url.port().is_some());
        let db = Database::connect(url.as_str(), &Default::default())
            .await
            .unwrap();
        let org = Uuid::new_v4().to_string();
        let (item, event, body) = attempt(&org, "one", "STARTED");
        let id = body["box_id"].as_str().unwrap();
        let mut stale = event.clone();
        stale.attempt_no += 1;
        assert_eq!(
            persist(&db, &item, &stale, &body).await.unwrap_err().status,
            422
        );
        assert!(lookup(&db, &item).await.unwrap().is_none());

        let write = persist(&db, &item, &event, &body);
        let retry = persist(&db, &item, &event, &body);
        let (a, b) = tokio::try_join!(write, retry).unwrap();
        assert_eq!(a, body);
        assert_eq!(b, body);
        let (mut alt, extra, other) = attempt(&org, "one", "STARTED");
        assert_eq!(persist(&db, &alt, &extra, &other).await.unwrap(), body);
        alt.request_hash = "different".into();
        assert_eq!(
            persist(&db, &alt, &extra, &other).await.unwrap_err().code,
            "idempotency_request_mismatch"
        );
        let owner = route(&db, &org, id, 7).await.unwrap();
        let mut stale = owner.clone();
        stale.owner_version += 1;
        assert_eq!(stopped(&db, &stale).await.unwrap_err().status, 409);
        stopped(&db, &owner).await.unwrap();
        assert_eq!(lookup(&db, &item).await.unwrap(), Some(body));
        assert_eq!(
            route(&db, &org, &owner.box_id, 7).await.unwrap_err().status,
            404
        );

        let (failure, failed, body) = attempt(&org, "two", "FAILED");
        let failure_body = persist(&db, &failure, &failed, &body).await.unwrap();
        assert_eq!(failure_body, json!({"error":"startup_failed"}));
        assert_eq!(lookup(&db, &failure).await.unwrap(), Some(failure_body));
        assert!(
            route(&db, &org, body["box_id"].as_str().unwrap(), 7)
                .await
                .is_err()
        );

        let (late, result, body) = attempt(&org, "three", "STARTED");
        let id = body["box_id"].as_str().unwrap();
        sqlx::query("INSERT INTO box_lifecycle_intent VALUES ($1::text::uuid,$2,'stop','three','STOPPED',2)")
            .bind(&org).bind(id).execute(db.pool()).await.unwrap();
        assert_eq!(
            persist(&db, &late, &result, &body)
                .await
                .unwrap_err()
                .status,
            409
        );
        assert!(route(&db, &org, id, 7).await.is_err());
        assert!(lookup(&db, &late).await.is_err());

        sqlx::query("DELETE FROM box_lifecycle_intent WHERE org_id=$1::text::uuid")
            .bind(&org)
            .execute(db.pool())
            .await
            .unwrap();
        let deleted = sqlx::query("DELETE FROM box_lifecycle WHERE org_id=$1::text::uuid")
            .bind(&org)
            .execute(db.pool())
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 3);
        db.close().await.unwrap();
    }
}
