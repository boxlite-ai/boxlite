use super::*;
use cp_valkey::Valkey;
use std::sync::Arc;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn pending(keys: Vec<String>, args: Vec<String>) -> (Row, oneshot::Receiver<Value>) {
    let (reply, rx) = oneshot::channel();
    (Row { keys, args, reply }, rx)
}

#[test]
fn bounded_batches_keep_runners_stages_and_buckets_separate() {
    let queues = Batches::default();
    let add = |group, bytes| queues.enqueue(&group, pending(vec![], vec![]).0, bytes);
    for group in [
        Group::Admission("00"),
        Group::Admission("01"),
        Group::Dispatch("00"),
        Group::Runner("a".into()),
        Group::Runner("b".into()),
    ] {
        assert!(add(group, 1).0);
    }
    let (first, full) = add(Group::Admission("01"), MAX_BYTES);
    assert!(!first);
    assert_eq!(full.unwrap().bytes, 1);
    for _ in 1..LIMIT {
        let (first, full) = add(Group::Runner("a".into()), 1);
        assert!(!first && full.is_none());
    }
    let (first, full) = add(Group::Runner("a".into()), 1);
    assert!(!first);
    assert_eq!(full.unwrap().rows.len(), LIMIT);
}

async fn cache() -> Test<Cache> {
    let url = std::env::var("CP_VALKEY_URL")?;
    assert_eq!(url::Url::parse(&url)?.host_str(), Some("127.0.0.1"));
    let db = Valkey::connect(&url, &Default::default()).await?;
    Ok(Cache::new(
        Arc::new(db),
        uuid::Uuid::new_v4().simple().to_string(),
        "local".into(),
        1,
    )?)
}

fn op(root: &str, id: &str, rev: &str, charge: &str) -> (Row, oneshot::Receiver<Value>) {
    let keys = [
        format!("op:{id}"),
        "checks".into(),
        format!("creating:{id}"),
        "queue".into(),
        "limit".into(),
        "holds".into(),
        "owners".into(),
        "pending".into(),
        "quota".into(),
    ];
    pending(
        keys.iter().map(|k| format!("{root}:{k}")).collect(),
        [
            rev,
            "pod",
            id,
            id,
            "100",
            "active",
            "1",
            "8000000000000",
            "replay",
            "live",
            id,
            "",
            charge,
            id,
            "",
            "",
        ]
        .map(String::from)
        .into(),
    )
}

async fn run(cache: &Cache, items: Vec<(Row, oneshot::Receiver<Value>)>) -> Vec<Option<String>> {
    let (rows, replies): (Vec<_>, Vec<_>) = items.into_iter().unzip();
    cache.flush(Script::Operation, rows).await;
    let mut out = vec![];
    for reply in replies {
        out.push(
            reply
                .await
                .ok()
                .map(|v| String::from_owned_redis_value(v).unwrap()),
        );
    }
    out
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn one_grant_replay_and_stale_revision_are_independent() -> Test {
    let cache = cache().await?;
    let root = format!("{}:{{o:05}}", cache.env);
    let quota = format!("{root}:quota");
    cache
        .eval::<i64>(
            "return redis.call('HSET',KEYS[1],'revision',1,'granted',1,'held',0,'used',0)",
            std::slice::from_ref(&quota),
            &[],
        )
        .await?;
    let admission = run(
        &cache,
        vec![
            op(&root, "a", "0", "hold"),
            op(&root, "b", "0", "hold"),
            op(&root, "a", "0", "hold"),
        ],
    )
    .await;
    assert_eq!(
        admission,
        ["saved", "quota_depleted", "a"].map(|x| Some(x.into()))
    );
    let dispatch = run(
        &cache,
        vec![op(&root, "a", "1", ""), op(&root, "a", "1", "")],
    )
    .await;
    assert_eq!(dispatch, ["saved", "conflict"].map(|x| Some(x.into())));
    assert_eq!(
        cache
            .eval::<i32>("return redis.call('HGET',KEYS[1],'held')", &[quota], &[])
            .await?,
        1
    );
    cache.db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn cancelled_first_waiter_does_not_write_or_strand_the_next() -> Test {
    let cache = cache().await?;
    let root = format!("{}:{{o:03}}", cache.env);
    let save = |id| {
        let (row, _) = op(&root, id, "0", "");
        let cache = &cache;
        async move {
            cache
                .submit::<String>(
                    Script::Operation,
                    Some(Group::Admission("03")),
                    row.keys,
                    &row.args.iter().map(String::as_str).collect::<Vec<_>>(),
                )
                .await
        }
    };
    // Poll on the current thread without letting the flush task run.
    let mut direct = Box::pin(save("a"));
    let mut cancelled = Box::pin(save("b"));
    let mut next = Box::pin(save("c"));
    assert!(futures::poll!(&mut direct).is_pending());
    assert!(futures::poll!(&mut cancelled).is_pending());
    assert!(futures::poll!(&mut next).is_pending());
    drop(cancelled);
    let (a, c) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(direct, next)
    })
    .await?;
    assert_eq!(a?, "saved");
    assert_eq!(c?, "saved");
    assert_eq!(
        cache
            .eval::<i32>(
                "return redis.call('EXISTS',KEYS[1])",
                &[format!("{root}:op:b")],
                &[]
            )
            .await?,
        0
    );
    cache.db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated Envoy"]
async fn partial_mutation_preserves_the_prefix_and_stops_the_suffix() -> Test {
    let cache = cache().await?;
    let root = format!("{}:{{o:02}}", cache.env);
    let mut bad = op(&root, "b", "0", "");
    // Fail ZADD only after the second row has written its operation hash.
    bad.0.keys[1] = format!("{root}:broken");
    cache
        .eval::<String>(
            "return redis.call('SET',KEYS[1],'wrong_type')",
            &[bad.0.keys[1].clone()],
            &[],
        )
        .await?;
    let result = run(
        &cache,
        vec![op(&root, "a", "0", ""), bad, op(&root, "c", "0", "")],
    )
    .await;
    assert_eq!(result, [Some("saved".into()), None, None]);
    for (id, n) in [("a", 1), ("b", 1), ("c", 0)] {
        assert_eq!(
            cache
                .eval::<i32>(
                    "return redis.call('EXISTS',KEYS[1])",
                    &[format!("{root}:op:{id}")],
                    &[]
                )
                .await?,
            n
        );
    }
    cache.db.close().await?;
    Ok(())
}
