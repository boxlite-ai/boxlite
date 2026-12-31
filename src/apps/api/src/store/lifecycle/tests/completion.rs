use super::*;
use crate::{
    completion::{Metrics, TIMES, matched, response},
    store::{capacity::CapacityStore, runner::tests::isolated_store},
};
use cp_common::telemetry::{Service, Telemetry};
use cp_contracts::redis::Key;
use http_body_util::{BodyExt, Full};
use hyper::{Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};

mod support {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/clients/database/tests/support/mod.rs"
    ));
}

async fn collect(work: impl AsyncFnOnce(Arc<Metrics>) -> Test) -> Test<Value> {
    let sink = TcpListener::bind("127.0.0.1:0").await?;
    let (signals, export) = Telemetry::init_with_interval(
        Service::Api,
        &format!("http://{}", sink.local_addr()?),
        0,
        16,
        Duration::from_secs(60),
    )?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let receiver = tokio::spawn(async move {
        let (socket, _) = sink.accept().await.unwrap();
        http1::Builder::new()
            .serve_connection(
                TokioIo::new(socket),
                service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let tx = tx.clone();
                    async move {
                        let data = req.into_body().collect().await?.to_bytes();
                        tx.send(serde_json::from_slice::<Value>(&data).unwrap())
                            .unwrap();
                        Ok::<_, hyper::Error>(Response::new(Full::new(bytes::Bytes::from_static(
                            b"{}",
                        ))))
                    }
                }),
            )
            .await
            .unwrap();
    });
    work(Arc::new(Metrics::new(signals.meter()))).await?;
    export.shutdown(Duration::from_secs(3)).await?;
    let batch = timeout(Duration::from_secs(3), rx.recv()).await?.unwrap();
    receiver.abort();
    let mut counts = json!({});
    for metric in batch["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .unwrap()
    {
        let value = if metric["sum"].is_object() {
            &metric["sum"]["dataPoints"][0]["asInt"]
        } else {
            assert_eq!(metric["unit"], "ms");
            &metric["histogram"]["dataPoints"][0]["count"]
        };
        counts[metric["name"].as_str().unwrap()] = json!(
            value
                .as_u64()
                .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
        );
    }
    Ok(counts)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn first_verified_occupancy_and_original_reply_only() -> Test {
    let (store, mut op, started) = fixture().await?;
    let capacity = CapacityStore {
        runners: isolated_store().await,
    };
    let cache = &capacity.runners.cache;
    let target = op.target()?;
    let reg = cache.key(Key::Registration(&target.runner))?;
    let hold = cache.key(Key::Hold(&target.runner, &target.hold, op.attempt))?;
    cache.eval::<i32>(
        "redis.call('hset',KEYS[1],'ledger_epoch',1,'stream_epoch',1,'runner_process_id','p')
         redis.call('hset',KEYS[2],'stream_epoch',1,'runner_process_id','p')
         redis.call('sadd',KEYS[3],'p')
         return redis.call('hset',KEYS[4],'process','p','token','token','kind','Create','state','bound')",
        &[cache.key(Key::Ledger(&target.runner))?,reg.clone(),format!("{reg}:processes"),hold.clone()], &[]
    ).await?;
    let counts = collect(async |metrics| {
        store.metrics.get_or_init(|| metrics.clone());
        TIMES
            .scope(Default::default(), async {
                matched(Some(Instant::now()));
                let check = || capacity.recorded(&op, "p", 7, &started, Some(&metrics));
                assert!(!check().await?);
                cache
                    .eval::<i32>(
                        "return redis.call('hset',KEYS[1],'occupy_seq',7)",
                        &[hold],
                        &[],
                    )
                    .await?;
                assert!(check().await?);
                assert!(check().await?);
                assert!(store.commit_creation(&op, &started).await?.is_none());
                response(201, Instant::now());
                Test::Ok(())
            })
            .await?;
        TIMES
            .scope(Default::default(), async {
                op.recovery = Some(store.creation(&op).await?.unwrap().recovery());
                op.phase = Phase::Done;
                assert_eq!(op.replay(&op.org, &op.hash)?, op.body);
                response(op.recovery.as_ref().unwrap().status, Instant::now());
                Test::Ok(())
            })
            .await
    })
    .await?;
    assert_eq!(
        counts,
        json!({
            "create.capacity.confirmed":1,"create.capacity.wait_duration":1,
            "create.persist.inserted":1,"create.persist.duration":1,
            "create.response.after_commit":1,"create.response.after_start_match":1
        })
    );
    store.close().await;
    cache.db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn lost_commit_ack_confirms_without_an_insert_or_invented_match() -> Test {
    let (primary_store, op, started) = fixture().await?;
    let mut url = support::local_url();
    let primary = SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    url.set_port(Some(listener.local_addr()?.port())).unwrap();
    url.set_query(Some("sslmode=disable"));
    let proxy = tokio::spawn(async move {
        support::drop_commit_ack(&listener, primary).await?;
        let (mut downstream, _) = listener.accept().await?;
        let mut upstream = TcpStream::connect(primary).await?;
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
    });
    let db = Database::connect(
        url.as_str(),
        &cp_database::Config {
            max_connections: 1,
            ..Default::default()
        },
    )
    .await?;
    let store = LifecycleStore::primary(db.clone(), "local".into(), 8)?;
    let counts = collect(async |metrics| {
        store.metrics.get_or_init(|| metrics);
        TIMES
            .scope(Default::default(), async {
                let saved = store
                    .commit_creation(&op, &started)
                    .await?
                    .expect("primary proof");
                assert_eq!(saved.result, started);
                response(saved.recovery().status, Instant::now());
                Test::Ok(())
            })
            .await
    })
    .await?;
    assert_eq!(
        counts,
        json!({"create.persist.duration":1,"create.response.after_commit":1})
    );
    assert_eq!(primary_store.creation(&op).await?.unwrap().result, started);
    primary_store.close().await;
    store.close().await;
    db.close().await?;
    timeout(Duration::from_secs(5), proxy).await???;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn superseded_creation_confirms_the_row_without_timing_a_201() -> Test {
    let (store, op, started) = fixture().await?;
    let stop = follow(&op, Action::Stop);
    store.intend(&stop).await?;
    let counts = collect(async |metrics| {
        store.metrics.get_or_init(|| metrics);
        TIMES
            .scope(Default::default(), async {
                matched(Some(Instant::now()));
                let saved = store.commit_creation(&op, &started).await?.unwrap();
                let status = saved.recovery().status;
                assert_eq!(status, 409);
                response(status, Instant::now());
                Test::Ok(())
            })
            .await
    })
    .await?;
    assert_eq!(
        counts,
        json!({"create.persist.inserted":1,"create.persist.duration":1})
    );
    store.close().await;
    Ok(())
}
