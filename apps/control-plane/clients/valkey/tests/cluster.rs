use cp_valkey::{Config, Effect, Error, Valkey};
use redis::{Value, cmd};
use url::Url;

#[tokio::test]
#[ignore = "requires CP_VALKEY_URL pointing to isolated Envoy"]
async fn cluster_pipeline_preserves_partial_errors_and_same_slot_lua() {
    let url = Url::parse(&std::env::var("CP_VALKEY_URL").expect("set CP_VALKEY_URL")).unwrap();
    assert_eq!(url.scheme(), "redis");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.query().is_none() && url.port().is_some());
    let cache = Valkey::connect(
        url.as_str(),
        &Config {
            connections: 2,
            ..Config::default()
        },
    )
    .await
    .unwrap();
    let first = format!("bl:v1:dev:runner:{{cp-{}}}:a", std::process::id());
    let second = format!("bl:v1:dev:runner:{{cp-{}}}:b", std::process::id());
    let other = format!("bl:v1:dev:runner:{{other-{}}}:c", std::process::id());
    let values = cache
        .pipeline(
            vec![
                cmd("SET").arg(&first).arg("7").arg("EX").arg(60).clone(),
                cmd("HGET").arg(&first).arg("wrongtype").clone(),
                cmd("SET").arg(&other).arg("5").arg("EX").arg(60).clone(),
            ],
            Effect::Write,
        )
        .await
        .unwrap();
    assert!(matches!(
        values.as_slice(),
        [Value::Okay, Value::ServerError(_), Value::Okay]
    ));
    assert!(matches!(
        cache.eval("return 1", &[&first, &other], &[]).await,
        Err(Error::CrossSlot)
    ));
    let result = cache
        .eval(
            "redis.call('SET',KEYS[2],ARGV[1],'EX',60);return redis.call('INCR',KEYS[1])",
            &[&first, &second],
            &["8"],
        )
        .await
        .unwrap();
    assert_eq!(result, Value::Int(8));
    if let Some(dir) = std::env::var_os("CP_RESTART_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::write(dir.join("sent"), b"").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(45), async {
            while !dir.join("ready").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            // Reconcile against the same key without repeating the increment.
            loop {
                match cache
                    .pipeline(vec![cmd("GET").arg(&first).clone()], Effect::Read)
                    .await
                {
                    Ok(values) if values == [Value::BulkString(b"8".to_vec())] => break,
                    Err(Error::RetryRead(_)) => {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await
                    }
                    other => panic!("unexpected read after restart: {other:?}"),
                }
            }
        })
        .await
        .unwrap();
    }
    cache.rotate().await.unwrap();
    let rows = cache
        .pipeline(
            [&first, &second, &other]
                .map(|k| cmd("GET").arg(k).clone())
                .into(),
            Effect::Read,
        )
        .await
        .unwrap();
    assert_eq!(
        redis::from_redis_value::<Vec<i32>>(&Value::Array(rows)).unwrap(),
        vec![8, 8, 5]
    );
    cache
        .pipeline(
            [&first, &second, &other]
                .map(|k| cmd("DEL").arg(k).clone())
                .into(),
            Effect::Write,
        )
        .await
        .unwrap();
    cache.close().await.unwrap();
    assert!(matches!(
        cache.pipeline(vec![cmd("PING")], Effect::Read).await,
        Err(Error::Closed)
    ));
}
