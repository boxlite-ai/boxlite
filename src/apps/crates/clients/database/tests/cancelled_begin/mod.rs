//! Reproduce SQLx #4394 at the PostgreSQL protocol boundary without timing sleeps.
use super::support::local_url;
use cp_database::{Config, Database};
use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

// Block the first CommandComplete(BEGIN) after the server has opened the
// transaction. Keep both sockets alive across cancellation and pool reuse.
async fn hold_begin(
    listener: TcpListener,
    primary: SocketAddr,
    started: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
) -> io::Result<()> {
    let (mut client, _) = listener.accept().await?;
    let mut server = TcpStream::connect(primary).await?;
    let (mut requests, mut replies) = client.split();
    let (mut upstream, mut downstream) = server.split();
    let forward = async {
        loop {
            let kind = upstream.read_u8().await?;
            let len = upstream.read_u32().await?;
            assert!((4..=1_048_576).contains(&len));
            let mut body = vec![0; len as usize - 4];
            upstream.read_exact(&mut body).await?;
            let begin = kind == b'C' && body == b"BEGIN\0";
            if begin {
                started.send(()).unwrap();
                resume.await.unwrap();
                replies.write_u8(kind).await?;
                replies.write_u32(len).await?;
                replies.write_all(&body).await?;
                break;
            }
            replies.write_u8(kind).await?;
            replies.write_u32(len).await?;
            replies.write_all(&body).await?;
        }
        tokio::io::copy(&mut upstream, &mut replies).await
    };
    tokio::select! {
        result = tokio::io::copy(&mut requests, &mut downstream) => result?,
        result = forward => result?,
    };
    Ok(())
}

#[tokio::test]
#[ignore = "requires CP_DATABASE_URL pointing to isolated PostgreSQL 16"]
async fn cancelled_begin_cannot_capture_the_next_autocommit_write() {
    timeout(Duration::from_secs(15), exercise()).await.unwrap();
}

async fn exercise() {
    let mut url = local_url();
    let config = Config {
        max_connections: 1,
        ..Config::default()
    };
    let observer = Database::connect(url.as_str(), &config).await.unwrap();
    let primary = SocketAddr::from(([127, 0, 0, 1], url.port().unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    url.set_port(Some(listener.local_addr().unwrap().port()))
        .unwrap();
    url.set_query(Some("sslmode=disable"));
    let (started, blocked) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    let proxy = tokio::spawn(hold_begin(listener, primary, started, released));
    let db = Database::connect(url.as_str(), &config).await.unwrap();
    let pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    sqlx::query("CREATE TABLE cp_cancel_begin (writer integer PRIMARY KEY)")
        .execute(observer.pool())
        .await
        .unwrap();
    tokio::select! {
        _ = db.begin() => panic!("BEGIN returned before the proxy released its reply"),
        result = blocked => result.unwrap(),
    }
    resume.send(()).unwrap();
    let writer = sqlx::query_scalar::<_, i32>(
        "INSERT INTO cp_cancel_begin VALUES (pg_backend_pid()) RETURNING writer",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let observe = || {
        sqlx::query_scalar::<_, i32>("SELECT writer FROM cp_cancel_begin")
            .fetch_optional(observer.pool())
    };
    let before_close = observe().await.unwrap();
    db.close().await.unwrap();
    proxy.await.unwrap().unwrap();
    let after_close = observe().await.unwrap();
    sqlx::query("DROP TABLE cp_cancel_begin")
        .execute(observer.pool())
        .await
        .unwrap();
    observer.close().await.unwrap();
    assert_eq!(writer, pid, "the same server connection must be reused");
    assert_eq!(before_close, Some(pid), "write must be visible immediately");
    assert_eq!(after_close, Some(pid), "write must survive disconnection");
}
