use super::*;
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, SqlStr};
use std::path::Path;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn pool_schema_and_account_query_have_separate_prerequisites() -> Test {
    let url = env::var("CP_DATABASE_URL")?;
    let local = url::Url::parse(&url)?;
    assert_eq!(local.host_str(), Some("127.0.0.1"));
    assert_eq!(local.path(), "/cp");
    assert!(local.query().is_none());
    let historical = [
        "0001_control_plane.sql",
        "0002_scaler.sql",
        "0003_box_operations.sql",
        "0004_commerce.sql",
    ]
    .map(|name| Path::new(MIGRATIONS).join(name));
    let files = candidate_migrations()?;
    assert!(historical.iter().all(|path| files.contains(path)));

    // Never inherit the harness's fully populated public schema. Each
    // comparison starts with an empty namespace on a fresh connection.
    for (candidate, paths) in [(false, &historical[..]), (true, &files[..])] {
        let mut conn = PgConnection::connect(&url).await?;
        // Only a local UUID and SQL files from the checkout enter these statements.
        let schema = format!("accounts_{}", Uuid::new_v4().simple());
        conn.execute(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .await?;
        conn.execute(AssertSqlSafe(format!("SET search_path TO {schema}")))
            .await?;
        for path in paths {
            conn.execute(AssertSqlSafe(fs::read_to_string(path)?))
                .await?;
        }
        let certificate: bool =
            sqlx::query_scalar("SELECT to_regclass('runner_certificate') IS NOT NULL")
                .fetch_one(&mut conn)
                .await?;
        assert_eq!(certificate, candidate);
        let err = conn
            .prepare(SqlStr::from_static(AUTHENTICATION_QUERY))
            .await
            .unwrap_err();
        let cause = err.as_database_error().unwrap();
        assert_eq!(cause.code().as_deref(), Some("42P01"));
        assert!(cause.message().contains("api_key"));
        conn.execute(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .await?;
    }
    Ok(())
}
