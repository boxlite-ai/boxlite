use super::*;
use crate::store::operation::{Phase, Target};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn cancelling_before_or_after_intent_insert_releases_only_that_version()
-> Result<(), Box<dyn std::error::Error>> {
    let url = url::Url::parse(&std::env::var("CP_DATABASE_URL")?)?;
    assert_eq!(url.scheme(), "postgres");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.query().is_none() && url.port().is_some());
    let db = Database::connect(url.as_str(), &Default::default()).await?;
    let store = LifecycleStore::primary(db.clone(), "local".into(), 8)?;
    let org = Uuid::new_v4().to_string();
    let id = Uuid::new_v4().simple().to_string()[..12].to_string();
    let mut op = Operation {
        org: org.clone(),
        id: "create".into(),
        hash: "create-hash".into(),
        pod: "api".into(),
        box_id: id.clone(),
        action: Action::Create,
        rev: 1,
        phase: Phase::Dispatched,
        deadline: crate::now() + 5000,
        queue_deadline: crate::now() + 4000,
        round_id: 1,
        attempt: 1,
        target: Some(Target {
            runner: Uuid::new_v4().to_string(),
            process: "p".into(),
            stream: 1,
            ledger: 1,
            acked_before: 0,
            revision: 1,
            heartbeat: 1,
            policy_version: 1,
            control_rev: 1,
            hold: "hold".into(),
            token: "token".into(),
        }),
        amount: Resources {
            cpu_milli: 1000,
            memory_mib: 1024,
            disk_bytes: 10 << 30,
        },
        required_caps: vec![],
        creation: String::new(),
        owner: 1,
        runner: String::new(),
        version: 1,
        instance: String::new(),
        epoch: 0,
        body: json!({"box_id":id}),
        status: 0,
        result_version: 0,
        keyed: true,
        quota_hold_id: None,
        denial: None,
        recovery: None,
        cleanup_alerted_at: None,
    };
    let started = ExecutionResult {
        org_id: org.clone(),
        operation_id: op.id.clone(),
        attempt_no: 1,
        box_id: id.clone(),
        runner_id: op.target()?.runner.clone(),
        runner_process_id: "p".into(),
        run_epoch: 1,
        instance_id: "instance".into(),
        result_id: "started".into(),
        wire_version: 1,
        result_version: 1,
        box_version: 1,
        outcome: ExecutionOutcome::Succeeded as i32,
        ..Default::default()
    };
    store.commit_creation(&op, &started).await?;
    let read = || store.read(&org, &id);
    crate::app::boxes::Core::pin(&mut op, read().await?.unwrap());
    op.action = Action::Stop;
    op.hash = "stop-hash".into();
    op.id = "delayed".into();
    // The worker's cancellation reaches PostgreSQL before the caller's INSERT.
    let delayed = store.intend(&op);
    store.cancel(&op).await?;
    let outcome = delayed.await;
    assert!(read().await?.unwrap().pending.is_none());
    assert_eq!(outcome.unwrap_err().status, 409);

    op.id = "timed-out".into();
    store.intend(&op).await?;
    assert!(store.has_intent(&op).await?);
    store.cancel(&op).await?;
    let expired = op.clone();
    op.id = "replacement".into();
    store.intend(&op).await?;
    store.cancel(&expired).await?;
    assert_eq!(read().await?.unwrap().pending, Some(op.id.clone()));
    store.cancel(&op).await?;
    assert!(read().await?.unwrap().pending.is_none());
    store.close().await;
    db.close().await?;
    Ok(())
}
