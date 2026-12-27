use super::*;
use cp_contracts::{dispatch::OperationProgress, redis::Key};
use redis::AsyncCommands;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Envoy"]
async fn a_registered_intermediate_process_can_finish_a_create_on_the_same_journal() -> Test {
    let mut rig = Rig::start(
        Resources {
            cpu_milli: 2000,
            mem_mib: 4096,
            disk_bytes: 8 << 30,
        },
        Duration::from_secs(4),
    )
    .await?;
    let key = Uuid::new_v4().to_string();
    let create = |rig: &Rig| {
        rig.post("")
            .header("Idempotency-Key", &key)
            .json(&json!({"image":"alpine"}))
    };
    let first = rig.runner.process_id().to_owned();
    let stream = rig.runner.progress().stream_epoch;
    rig.runtime.blocked.send_replace(true);
    let request = tokio::spawn(response(create(&rig), 422));
    rig.wait_until(|| rig.runtime.starts.load(Ordering::Relaxed) == 1)
        .await?;
    let server = rig.server.take().unwrap();
    let addr = server.addr();
    server.shutdown().await?;
    assert!(!rig.runner.shutdown().await);
    request.await??;
    assert_eq!(rig.runner.progress().inflight, 1);
    assert_eq!(rig.ledger().await?["holds"], "1");

    // B completes A's admission. Keep the listener down until C registers.
    rig.runtime.blocked.send_replace(false);
    rig.restart().await?;
    let producer = rig.runner.process_id().to_owned();
    assert_ne!(first, producer);
    let (bytes, hold): (Vec<u8>, String) = rig.sqlite()?.query_row(
        "SELECT result_bytes,hold_id FROM operation WHERE kind = 'CREATE'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let result = OperationProgress {
        result: Some(bytes),
        ..Default::default()
    }
    .decode_result()?
    .unwrap();
    assert_eq!(result.runner_process_id, producer);
    assert!(rig.runner.shutdown().await);
    rig.restart().await?;
    assert_ne!(producer, rig.runner.process_id());
    assert_eq!(rig.runner.progress().stream_epoch, stream);

    // Even a result from the correct journal needs a registered producer.
    let reg = Key::Registration(&rig.inventory.runner.runner_id).name(&rig.cfg.environment)?;
    let known = format!("{reg}:processes");
    let mut db = rig.redis.clone();
    assert_eq!(db.srem::<_, _, u32>(&known, &producer).await?, 1);
    let runner = rig.runner.clone();
    let (seen, mut reads) = tokio::sync::watch::channel(0);
    rig.server = Some(
        cp_rpc::Server::dispatch(addr, rig.cfg.rpc.clone(), move || {
            let session = runner.session();
            let seen = seen.clone();
            move |r| {
                let session = session.clone();
                let seen = seen.clone();
                async move {
                    let reply = session.call(r).await;
                    if matches!(
                        &reply.msg,
                        Some(
                            cp_contracts::dispatch::runner_response::Msg::QueryOperationProgress(_)
                        )
                    ) {
                        seen.send_modify(|v| *v += 1);
                    }
                    Ok(reply)
                }
            }
        })
        .await?,
    );
    tokio::time::timeout(Duration::from_secs(7), reads.wait_for(|n| *n >= 2))
        .await
        .map_err(|_| "C did not receive both progress queries")??;
    let binding =
        Key::Hold(&result.runner_id, &hold, result.attempt_no).name(&rig.cfg.environment)?;
    assert!(!db.hexists::<_, _, bool>(&binding, "terminal").await?);
    assert_eq!(rig.ledger().await?["applied_through"], "0");
    response(create(&rig), 422).await?;
    db.sadd::<_, _, ()>(&known, &producer).await?;

    // Runner backs off capacity reports for up to 10s without an ACK.
    // The API checks the journal and confirms the result on a separate cycle.
    tokio::time::timeout(Duration::from_secs(6), async {
        while !db.hexists::<_, _, bool>(&binding, "terminal").await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Test::Ok(())
    })
    .await
    .map_err(|_| "C could not replay B's recorded result")??;
    tokio::time::timeout(Duration::from_secs(11), async {
        while rig.runner.progress().acked_seq != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "Runner did not receive the capacity ACK")?;
    assert_eq!(
        rig.ledger().await?["applied_through"],
        "1",
        "C must be able to replay B's recorded result"
    );
    rig.wait_until(|| rig.runner.progress().pending_results == 0)
        .await
        .map_err(|_| "Runner did not receive ConfirmResult")?;
    assert_eq!(rig.runner.progress().acked_seq, 1);
    assert_eq!(response(create(&rig), 201).await?["box_id"], result.box_id);
    let ledger = rig.ledger().await?;
    assert_eq!(ledger["holds"], "0");
    assert_eq!(ledger["allocated_cpu_milli"], "1000");
    assert_eq!(rig.runner.progress().event_seq, 1);
    rig.shutdown().await
}
