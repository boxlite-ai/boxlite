//! Exercise the actual redis-rs driver while controlling the proxy's response time.
use cp_valkey::{Config, Effect, Error, Valkey};
use redis::{Value, cmd};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn setup() -> (Arc<Valkey>, TcpListener, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let config = Config {
        pipelines_per_connection: 1,
        acquire_timeout: Duration::from_millis(50),
        ..Config::default()
    };
    let cache = Valkey::connect(&url, &config).await.unwrap();
    let (peer, _) = listener.accept().await.unwrap();
    (Arc::new(cache), listener, peer)
}

async fn read_command(stream: &mut TcpStream, cmd: redis::Cmd) {
    let expected = cmd.get_packed_command();
    let mut wire = vec![0; expected.len()];
    timeout(Duration::from_secs(2), stream.read_exact(&mut wire))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wire, expected);
}

#[tokio::test]
async fn cancelled_waiter_keeps_permit_until_reply_and_drain() {
    let (cache, _listener, mut peer) = setup().await;
    let caller = cache.clone();
    let waiting =
        tokio::spawn(async move { caller.pipeline(vec![cmd("PING")], Effect::Read).await });
    read_command(&mut peer, cmd("PING")).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert!(matches!(
        cache.pipeline(vec![cmd("PING")], Effect::Read).await,
        Err(Error::Busy)
    ));
    let close = cache.close();
    tokio::pin!(close);
    assert!(
        timeout(Duration::from_millis(50), &mut close)
            .await
            .is_err()
    );
    peer.write_all(b"+PONG\r\n").await.unwrap();
    timeout(Duration::from_secs(1), close)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        cache.pipeline(vec![cmd("PING")], Effect::Read).await,
        Err(Error::Closed)
    ));
}

#[tokio::test]
async fn lost_write_reply_reconnects_without_resubmitting_mutation() {
    let (cache, listener, mut peer) = setup().await;
    let caller = cache.clone();
    let write = tokio::spawn(async move {
        caller
            .pipeline(vec![cmd("INCR").arg("counter").clone()], Effect::Write)
            .await
    });
    read_command(&mut peer, cmd("INCR").arg("counter").clone()).await;
    drop(peer);
    assert!(matches!(write.await.unwrap(), Err(Error::UnknownWrite(_))));
    let caller = cache.clone();
    let check = tokio::spawn(async move {
        caller
            .pipeline(vec![cmd("GET").arg("counter").clone()], Effect::Read)
            .await
    });
    let (mut fresh, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    read_command(&mut fresh, cmd("GET").arg("counter").clone()).await;
    fresh.write_all(b"$1\r\n1\r\n").await.unwrap();
    assert_eq!(
        check.await.unwrap().unwrap(),
        vec![Value::BulkString(vec![b'1'])]
    );
    cache.close().await.unwrap();
}

const SCRIPT: &str = "return redis.call('incrby',KEYS[1],ARGV[1])";

fn request(sha: bool) -> redis::Cmd {
    use sha1::{Digest, Sha1};
    let mut c = cmd(if sha { "EVALSHA" } else { "EVAL" });
    let digest = format!("{:x}", Sha1::digest(SCRIPT));
    c.arg(if sha { digest.as_str() } else { SCRIPT })
        .arg(1)
        .arg("{a}:count")
        .arg("2");
    c
}

async fn evaluate(cache: &Valkey) -> Result<Value, Error> {
    cache.eval(SCRIPT, &["{a}:count"], &["2"]).await
}

#[tokio::test]
async fn cold_hot_and_evicted_script_keep_the_same_key_and_arguments() {
    let (cache, _listener, mut peer) = setup().await;
    for (i, miss) in [true, false, true].into_iter().enumerate() {
        let server = async {
            read_command(&mut peer, request(true)).await;
            if miss {
                peer.write_all(b"-NOSCRIPT No matching script.\r\n")
                    .await
                    .unwrap();
                read_command(&mut peer, request(false)).await;
            }
            peer.write_all(format!(":{}\r\n", 2 * i + 2).as_bytes())
                .await
                .unwrap();
        };
        let (res, _) = tokio::join!(evaluate(&cache), server);
        assert_eq!(res.unwrap(), Value::Int(2 * i as i64 + 2));
    }
}

#[tokio::test]
async fn only_an_explicit_cache_miss_allows_a_single_fallback() {
    let (cache, _listener, mut peer) = setup().await;
    for err in [
        "ERR script partially executed",
        "NOSCRIPT unexpected",
        "ERR NOSCRIPT No matching script.",
        "NOSCRIPT No matching script. Please use EVAL.",
    ] {
        let server = async {
            read_command(&mut peer, request(true)).await;
            peer.write_all(format!("-{err}\r\n").as_bytes())
                .await
                .unwrap();
            if err.ends_with("Please use EVAL.") {
                read_command(&mut peer, request(false)).await;
                peer.write_all(b"-NOSCRIPT No matching script.\r\n")
                    .await
                    .unwrap();
            }
        };
        let (res, _) = tokio::join!(evaluate(&cache), server);
        assert!(matches!(res, Err(Error::UnknownWrite(_))));
    }
    let server = async {
        read_command(&mut peer, request(true)).await;
        drop(peer);
    };
    let (res, _) = tokio::join!(evaluate(&cache), server);
    assert!(matches!(res, Err(Error::UnknownWrite(_))));
}
