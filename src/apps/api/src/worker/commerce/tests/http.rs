use super::*;

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn complete_http_body_then_lost_reply_is_retried_with_the_original_key() -> Test {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, BufReader},
        net::TcpListener,
    };
    let f = Fixture::start().await?;
    f.boxes(1..=1, 86_500_000).await?;
    assert_eq!(f.usage.rollover().await?, 1);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let sender = f.worker(&format!("http://{}", listener.local_addr()?))?;
    let receive = async {
        let (stream, _) = listener.accept().await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        assert_eq!(line, "POST /internal/usage-events HTTP/1.1\r\n");
        let mut length = None;
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await?, 0);
            if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(len.trim().parse::<usize>()?);
            }
        }
        let mut body = vec![0; length.filter(|n| *n <= 1024 * 1024).unwrap()];
        reader.read_exact(&mut body).await?;
        drop(reader);
        Test::Ok(serde_json::from_slice::<Value>(&body)?)
    };
    let (send, seen) = tokio::join!(sender.deliver(), timeout(Duration::from_secs(3), receive));
    let first = seen??;
    assert!(send?);
    assert!(first["events"][0]["eventKey"].is_string());
    assert_eq!(f.usage.backlog().await?.0, 1);
    assert!(!sender.deliver().await?);
    sender.client.close().await?;
    sqlx::query("UPDATE usage_outbox SET available_at=now() WHERE delivered_at IS NULL")
        .execute(f.db.pool())
        .await?;
    let mut server = recorder::Server::start(|_| recorder::reply(200, "{}")).await;
    let peer = f.worker(&server.url)?;
    assert!(peer.deliver().await?);
    let (_, request) = server.next().await;
    assert_eq!(serde_json::from_slice::<Value>(request.body())?, first);
    assert_eq!(f.usage.backlog().await?.0, 0);
    assert!(!peer.deliver().await?);
    peer.client.close().await?;
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn only_a_verified_balance_clears_a_published_negative() -> Test {
    let f = Fixture::start().await?;
    let org = Uuid::new_v4().to_string();
    let state = |balance: &str| {
        serde_json::json!({
            "organizationId":org,"billingState":balance,"evaluatedAt":"2026-12-01T00:00:00Z"
        })
    };
    let mut error = state("ERROR");
    error["errorCode"] = "unavailable".into();
    for (index, (status, rows, denied)) in [
        (200, vec![state("NEGATIVE")], true),
        (503, vec![], true),
        (200, vec![error], true),
        (200, vec![], true),
        (200, vec![state("NEGATIVE"), state("ZERO")], true),
        (200, vec![state("POSITIVE")], false),
        (200, vec![state("NEGATIVE")], true),
        (200, vec![state("ZERO")], false),
    ]
    .into_iter()
    .enumerate()
    {
        let body = serde_json::to_vec(&rows)?;
        let mut server =
            recorder::Server::start(move |_| recorder::reply(status, body.clone())).await;
        let worker = f.worker(&server.url)?;
        sqlx::query("UPDATE commerce_task SET available_at=now() WHERE task='balances'")
            .execute(f.db.pool())
            .await?;
        worker.collect().await?;
        assert_eq!(
            server.next().await.1.uri().path(),
            "/internal/billing-states"
        );
        let (generation, ids) = f.usage.balances(index as i64).await?.unwrap();
        assert_eq!(generation, index as i64 + 1);
        assert_eq!(ids.contains(&org), denied);
        assert!(f.usage.acquire(Collector::Balances).await?.is_none());
        worker.client.close().await?;
    }
    f.finish().await
}

#[tokio::test]
#[ignore = "requires isolated CP_DATABASE_URL"]
async fn a_balance_request_timeout_retains_the_shared_decision() -> Test {
    let f = Fixture::start().await?;
    let org = Uuid::new_v4().to_string();
    let claim = f.usage.acquire(Collector::Balances).await?.unwrap();
    f.usage
        .finish_balances(&claim, std::slice::from_ref(&org), &[])
        .await?;
    sqlx::query("UPDATE commerce_task SET available_at=now() WHERE task='balances'")
        .execute(f.db.pool())
        .await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let worker = Worker {
        usage: f.usage.clone(),
        client: Commerce::new(
            &url,
            &url,
            Arc::new(|| Ok("loopback".into())),
            cp_http::Config {
                request: Duration::from_millis(150),
                ..Default::default()
            },
        )?,
    };
    // Keep the accepted socket open without writing a response.
    let (poll, connection) = tokio::join!(
        worker.collect(),
        timeout(Duration::from_secs(2), listener.accept())
    );
    poll?;
    drop(connection??);
    assert_eq!(f.usage.balances(1).await?, Some((2, vec![org])));
    worker.client.close().await?;
    f.finish().await
}
