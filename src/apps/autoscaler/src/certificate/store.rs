//! Enrollment and drain admission share the controller's pool lock. Concurrent
//! enrollments may proceed; only the same VM's first key must be serialized.
use super::{Authority, Issued, RequestKey};
use crate::gcp::Batch;
use cp_database::Database;
use cp_gce::{Instance, Pool};
use hyper::StatusCode as Status;
use sqlx::Row;

type Outcome<T> = Result<T, Status>;
fn unavailable<E>(_: E) -> Status {
    Status::SERVICE_UNAVAILABLE
}

pub(super) async fn enroll(
    db: &Database,
    pool: &Pool,
    vm: &Instance,
    request: &str,
    key: &RequestKey,
    ca: &Authority,
) -> Outcome<Issued> {
    let scope = pool.id();
    let mut tx = db.begin().await.map_err(unavailable)?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))")
        .bind(format!("pool:{scope}"))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("issuer:{scope}:{}", vm.id))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;

    let row=sqlx::query("SELECT request_spec::text AS batch,
        (summary->'issuer_targets'->$5::text)::text AS target
        FROM scaling_plan WHERE env=$1 AND pool_id=$2 AND region_id=$3 AND plan_id=$4
        AND action='create' AND status IN ('submitting','delivered')
        AND request_spec->>'request_id'=request_id AND request_spec->>'config_version'=config_version::text
        AND request_spec->>'count'=target_count::text
        AND NOT EXISTS(SELECT 1 FROM scaling_plan d WHERE d.env=$1 AND d.pool_id=$2 AND d.action='drain'
          AND d.status NOT IN ('failed','cancelled','expired')
          AND (d.request_spec->>'vm_instance_id'=$5 OR d.request_spec->>'runner_id'=$6))")
        .bind(&pool.env).bind(&scope).bind(&pool.region).bind(&vm.plan).bind(&vm.id).bind(&vm.runner_id)
        .fetch_optional(&mut *tx).await.map_err(unavailable)?.ok_or(Status::FORBIDDEN)?;
    let batch: Batch = serde_json::from_str(row.get("batch")).map_err(unavailable)?;
    if batch.project != pool.project
        || batch.pool_id != scope
        || batch.region != pool.region
        || batch.plan_id != vm.plan
        || batch.count == 0
        || batch.candidate.machine != vm.machine
        || !(batch.candidate.zone == vm.zone || batch.fallback_zones.contains(&vm.zone))
        || batch.candidate.physical.disk_bytes > vm.disk_bytes
        || !batch
            .native
            .is_some_and(|n| n.runtime == vm.runtime && n.image == vm.image_digest)
        || key.name != format!("{}.runner.{}.internal", vm.runner_id, pool.env)
    {
        return Err(Status::FORBIDDEN);
    }
    // The VM may boot before its insert operation becomes visible. A matching
    // label alone does not prove that this batch created the observed VM.
    let proof = row
        .get::<Option<&str>, _>("target")
        .ok_or(Status::SERVICE_UNAVAILABLE)?;
    let target: [String; 4] = serde_json::from_str(proof).map_err(unavailable)?;
    if target != [&vm.name, &vm.zone, &vm.boot_disk, &vm.disk].map(String::as_str) {
        return Err(Status::FORBIDDEN);
    }

    let existing = sqlx::query(
        "SELECT *,extract(epoch FROM expires_at)::bigint AS expires,
        (expires_at>clock_timestamp() AND revoked_at IS NULL) AS valid
        FROM runner_certificate WHERE env=$1 AND
          (request_id=$2 OR (pool_id=$3 AND vm_instance_id=$4)) FOR UPDATE",
    )
    .bind(&pool.env)
    .bind(request)
    .bind(&scope)
    .bind(&vm.id)
    .fetch_all(&mut *tx)
    .await
    .map_err(unavailable)?;
    let issued = match existing.as_slice() {
        [] => {
            let cert = ca.sign(key).map_err(unavailable)?;
            let inserted=sqlx::query("INSERT INTO runner_certificate
                (env,pool_id,request_id,plan_id,vm_instance_id,runner_id,csr_sha256,issuer_id,
                 serial_number,certificate,certificate_chain,expires_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,to_timestamp($12::bigint)) ON CONFLICT DO NOTHING")
                .bind(&pool.env).bind(&scope).bind(request).bind(&vm.plan).bind(&vm.id).bind(&vm.runner_id)
                .bind(&key.digest).bind(&cert.issuer_id).bind(&cert.serial_number)
                .bind(&cert.certificate).bind(&cert.certificate_chain).bind(cert.expires_at)
                .execute(&mut *tx).await.map_err(unavailable)?;
            if inserted.rows_affected() != 1 {
                return Err(Status::CONFLICT);
            }
            cert
        }
        [r] if r.get::<&str, _>("request_id") == request
            && r.get::<&str, _>("runner_id") == vm.runner_id
            && r.get::<&str, _>("plan_id") == vm.plan
            && r.get::<&str, _>("csr_sha256") == key.digest =>
        {
            if !r.get::<bool, _>("valid") || r.get::<&str, _>("issuer_id") != ca.id {
                return Err(Status::FORBIDDEN);
            }
            Issued {
                certificate: r.get("certificate"),
                certificate_chain: r.get("certificate_chain"),
                issuer_id: r.get("issuer_id"),
                serial_number: r.get("serial_number"),
                expires_at: r.get("expires"),
            }
        }
        _ => return Err(Status::CONFLICT),
    };
    db.commit(tx).await.map_err(unavailable)?;
    Ok(issued)
}
