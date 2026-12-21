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
