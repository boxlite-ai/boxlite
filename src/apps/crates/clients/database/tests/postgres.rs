//! Isolated local PostgreSQL only. No default connection or credential fallback.
use cp_database::{Config, Database, Error};
use sqlx::Row;
use std::{net::SocketAddr, time::Duration};
use tokio::net::TcpListener;
mod cancelled_begin;
mod support;
use support::{drop_commit_ack, local_url};

const INSERT: &str = "
    INSERT INTO box_lifecycle
    (box_id, org_id, operation_id, request_hash, attempt_no, creation_result_id,
     creation_result_hash, creation_response, region_id, runner_id, owner_version,
     box_op_seq, run_epoch, instance_id, state, created_at, updated_at)
    SELECT id, '00000000-0000-4000-8000-000000000001', operation, $3, 1, id, 'digest',
           $4, 'us-east5', '00000000-0000-4000-8000-000000000002', 1,
           1, 1, id, 'STARTED', now(), now()
    FROM unnest($1::text[], $2::text[]) AS candidate(id,operation)
    ON CONFLICT (org_id,operation_id) DO NOTHING RETURNING operation_id";

#[tokio::test]
#[ignore = "requires CP_DATABASE_URL pointing to isolated PostgreSQL 16"]
async fn lost_commit_ack_pool_limits_and_targeted_conflicts() {
    let url = local_url();
    let config = Config {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(500),
        ..Config::default()
    };
    let db = Database::connect(url.as_str(), &config).await.unwrap();
    let schema = format!("cp_test_{}", std::process::id());
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        db.begin().await,
        Err(Error::Unavailable(sqlx::Error::PoolTimedOut))
    ));
    // Identifiers cannot be bound. The schema suffix is the numeric process ID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema};"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(concat!(
        include_str!("../../../../migrations/0001_control_plane.sql"),
        include_str!("../../../../migrations/0007_box_op_seq.sql"),
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    db.commit(tx).await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut broken = url.clone();
    broken
        .set_port(Some(listener.local_addr().unwrap().port()))
        .unwrap();
    broken.set_query(Some("sslmode=disable"));
    let primary = SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let fault = tokio::spawn(async move { drop_commit_ack(&listener, primary, b"COMMIT\0").await });
    let through_proxy = Database::connect(broken.as_str(), &config).await.unwrap();
    let mut tx = through_proxy.begin().await.unwrap();
    let search = "SELECT set_config('search_path', $1, true)";
    sqlx::query(search)
        .bind(&schema)
        .execute(&mut *tx)
        .await
        .unwrap();
    let originals = ["Ab12Cd34Ef56"];
    let first = sqlx::query(INSERT)
        .bind(originals.as_slice())
        .bind(["first"].as_slice())
        .bind("original")
        .bind(&b"original response"[..])
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(matches!(
        through_proxy.commit(tx).await,
        Err(Error::UnknownWrite(_))
    ));
    fault.await.unwrap().unwrap();
    through_proxy.close().await.unwrap();

    let mut tx = db.begin().await.unwrap();
    sqlx::query(search)
        .bind(&schema)
        .execute(&mut *tx)
        .await
        .unwrap();
    let read = "SELECT box_id,request_hash,creation_response FROM box_lifecycle
        WHERE org_id='00000000-0000-4000-8000-000000000001' AND operation_id=$1";
    let row = sqlx::query(read)
        .bind("first")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(row.get::<&str, _>("box_id"), originals[0]);
    assert_eq!(
        row.get::<&[u8], _>("creation_response"),
        b"original response"
    );

    let batch = sqlx::query_scalar::<_, String>(INSERT)
        .bind(["Ab12Cd34Ef57", "Ab12Cd34Ef58"].as_slice())
        .bind(["first", "second"].as_slice())
        .bind("changed")
        .bind(&b"other"[..])
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(batch, vec!["second"]);
    let conflict = sqlx::query(read)
        .bind("first")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(conflict.get::<&str, _>("request_hash"), "original");
    assert_eq!(conflict.get::<&str, _>("box_id"), originals[0]);
    db.commit(tx).await.unwrap();

    let mut tx = db.begin().await.unwrap();
    sqlx::query(search)
        .bind(&schema)
        .execute(&mut *tx)
        .await
        .unwrap();
    let bad = sqlx::query(INSERT)
        .bind(originals.as_slice())
        .bind(["third"].as_slice())
        .bind("changed")
        .bind(&b"other"[..])
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        bad.as_database_error().unwrap().constraint(),
        Some("box_lifecycle_pkey")
    );
    tx.rollback().await.unwrap();

    let old_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let other = Database::connect(url.as_str(), &config).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT pg_terminate_backend($1, 2000)")
            .bind(old_pid)
            .fetch_one(other.pool())
            .await
            .unwrap()
    );
    let new_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_ne!(old_pid, new_pid);
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(db.pool())
        .await
        .unwrap();
    other.close().await.unwrap();
    db.close().await.unwrap();
    assert!(matches!(
        db.begin().await,
        Err(Error::Unavailable(sqlx::Error::PoolClosed))
    ));
}
