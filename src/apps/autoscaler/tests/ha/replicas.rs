//! Exercise the production renewal loop across an abrupt process exit.
//! The test runner starts the same executable twice and owns both children.
use cp_autoscaler::{Result, leader_election::Election, plan_store::Store, runtime};
use cp_database::Database;
use serde_json::Value;
use std::{env, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    sync::watch,
    time::{sleep, timeout},
};
use uuid::Uuid;

const ENV: &str = "local-process";
const CHILD: &str = "CP_HA_REPLICA";

pub async fn worker(db: &Database, pod: Uuid) -> Result<()> {
    let election = Election::local_proxy(ENV, pod, &env::var("CP_HA_PROXY")?)?;
    let store = Store::new(db.clone(), ENV, "us-east5", "example-next")?;
    let (tx, mut rx) = watch::channel(None);
    let _task = tokio::spawn(runtime::elect(election, store, tx));
    loop {
        rx.changed().await?;
        if let Some(grant) = rx.borrow_and_update().as_ref() {
            grant.check()?;
            println!("writable {}", grant.id());
        }
    }
}

struct Replica {
    pod: Uuid,
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Replica {
    fn start() -> Result<Self> {
        let pod = Uuid::new_v4();
        let mut child = Command::new(env::current_exe()?)
            .args([
                "--exact",
                "lease_and_lost_receipt",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, pod.to_string())
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .spawn()?;
        let lines = BufReader::new(child.stdout.take().ok_or("missing replica output")?).lines();
        Ok(Self { pod, child, lines })
    }

    async fn term(&mut self) -> Result<String> {
        while let Some(line) = self.lines.next_line().await? {
            if let Some(id) = line.strip_prefix("writable ") {
                return Ok(Uuid::parse_str(id)?.to_string());
            }
        }
        Err("replica terminated before takeover".into())
    }
}

async fn writer(db: &Database) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT writer_term FROM pool_control WHERE env=$1")
            .bind(ENV)
            .fetch_one(db.pool())
            .await?,
    )
}

async fn wait_for_lease(pod: Uuid) -> Result<()> {
    let url = format!(
        "{}/apis/coordination.k8s.io/v1/namespaces/cp-{ENV}/leases/autoscaler-next",
        env::var("CP_HA_PROXY")?
    );
    let client = reqwest::Client::builder().no_proxy().build()?;
    loop {
        let lease = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        if lease["spec"]["holderIdentity"]
            .as_str()
            .is_some_and(|id| id.starts_with(&format!("{pod}:")))
        {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
}

pub async fn failover(db: &Database) -> Result<()> {
    sqlx::query("SELECT cp_init_next_pool($1,'us-east5')")
        .bind(ENV)
        .execute(db.pool())
        .await?;
    let (mut a, mut b) = (Replica::start()?, Replica::start()?);
    let (mut leader, mut follower, first) = timeout(Duration::from_secs(25), async {
        tokio::select! {
            term = a.term() => (a, b, term),
            term = b.term() => (b, a, term),
        }
    })
    .await?;
    let first = first?;
    assert_eq!(writer(db).await?, first);
    timeout(Duration::from_secs(3), wait_for_lease(leader.pod)).await??;
    let mut lock = db.begin().await?;
    sqlx::query("SELECT 1 FROM pool_control WHERE env=$1 FOR UPDATE")
        .bind(ENV)
        .execute(&mut *lock)
        .await?;
    println!("N1 killing pod={} term={first}", leader.pod);
    leader.child.kill().await?;
    timeout(Duration::from_secs(35), wait_for_lease(follower.pod)).await??;
    // Hold the row beyond a full takeover timeout. A Lease by itself is insufficient.
    assert!(
        timeout(Duration::from_secs(6), follower.term())
            .await
            .is_err()
    );
    assert_eq!(writer(db).await?, first);
    lock.rollback().await?;
    let second = timeout(Duration::from_secs(15), follower.term()).await??;
    assert_ne!(first, second);
    assert_eq!(writer(db).await?, second);
    println!(
        "N1 recovered pod={} term={second} after PostgreSQL unblocked",
        follower.pod
    );
    follower.child.kill().await?;
    Ok(())
}
