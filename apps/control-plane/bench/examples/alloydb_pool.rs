//! Read-only SQLx pool checks on a disposable TLS tunnel.
#[path = "support/postgres.rs"]
mod postgres;
use cp_database::{Config, Database, Error};
use postgres::{Check, Tunnel};
use serde_json::json;
use sqlx::{Postgres, Transaction};
use std::{
    process::ExitCode,
    time::{Duration, Instant},
};
const WAIT: Duration = Duration::from_secs(10);
async fn session(db: &Database, database: &str) -> Check<(Transaction<'static, Postgres>, i32)> {
    let mut tx = db.begin().await.map_err(|_| "acquire")?;
    let (pid, right_database, tls): (i32, bool, bool) = sqlx::query_as(
        "SELECT pid, current_database()::text = $1,
                ssl AND version LIKE 'TLS%' AND cipher IS NOT NULL
         FROM pg_catalog.pg_stat_ssl WHERE pid = pg_backend_pid()",
    )
    .bind(database)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| "session check")?;
    if !right_database || !tls || pid <= 0 {
        return Err("wrong database or missing TLS");
    }
    Ok((tx, pid))
}

async fn exercise(db: &Database, database: &str) -> Check<Duration> {
    // Keep one slot occupied so the other must be reused across transactions.
    let (pinned, first) = session(db, database).await?;
    let (held, second) = session(db, database).await?;
    if first == second || db.pool().size() != 2 || db.pool().num_idle() != 0 {
        return Err("expected two distinct busy backends");
    }
    let start = Instant::now();
    let blocked = db.begin().await;
    let elapsed = start.elapsed();
    if !matches!(blocked, Err(Error::Unavailable(sqlx::Error::PoolTimedOut)))
        || elapsed + Duration::from_millis(25) < WAIT
        || db.pool().size() != 2
    {
        return Err("third checkout did not wait for pool timeout");
    }

    held.rollback().await.map_err(|_| "release second")?;
    for _ in 0..3 {
        let (reused, pid) = session(db, database).await?;
        if pid != second || db.pool().size() != 2 {
            return Err("backend changed after release");
        }
        db.commit(reused).await.map_err(|_| "finish checkout")?;
    }
    pinned.rollback().await.map_err(|_| "release first")?;
    Ok(elapsed)
}

async fn run() -> Check<Duration> {
    let config = Config {
        min_connections: 2,
        max_connections: 2,
        acquire_timeout: WAIT,
        statement_timeout: Duration::from_secs(15),
        close_timeout: Duration::from_secs(15),
    };
    let tunnel = Tunnel::from_env()?;
    let db = Database::connect(tunnel.url.as_str(), &config)
        .await
        .map_err(|_| "connect")?;
    let clone = db.clone();
    let result = exercise(&db, &tunnel.database).await;
    db.close().await.map_err(|_| "close")?;
    if !clone.pool().is_closed()
        || !matches!(
            clone.begin().await,
            Err(Error::Unavailable(sqlx::Error::PoolClosed))
        )
    {
        return Err("closed pool accepted a checkout");
    }
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(elapsed) => {
            println!(
                "{}",
                json!({
                    "target_met":true,"tls_verified":true,"busy_connections":2,
                    "timeout_ms":elapsed.as_millis(),"recovered":true,"sequential_pid_reuses":3,
                    "pool_closed":true,"clone_rejected":true
                })
            );
            ExitCode::SUCCESS
        }
        Err(step) => {
            println!("{}", json!({"target_met":false,"failed_stage":step}));
            ExitCode::FAILURE
        }
    }
}
