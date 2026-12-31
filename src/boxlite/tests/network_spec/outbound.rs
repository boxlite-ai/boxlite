//! Exercise the live proxy, saved details and SQLite independently.
use super::{BoxliteOptions, BoxliteRuntime, common};
use boxlite::{LiteBox, runtime::options::OutboundNetworkConfig as Policy};
use boxlite_test_utils::{home::PerTestBoxHome, outbound::GuestDestination};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

fn saved(db: &Path, bx: &LiteBox) -> Policy {
    let json: String = rusqlite::Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT json_extract(json, '$.outbound_policy') FROM box_state WHERE id=?1",
            [bx.id().as_str()],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&json).unwrap()
}

// Each Runtime request opens its own socket. Close the upstream connection
// after one response so we can drop that response after the real apply.
async fn exchange(listener: &UnixListener, real: &Path, method: &str) -> (UnixStream, Vec<u8>) {
    let mut client = BufReader::new(listener.accept().await.unwrap().0);
    let mut head = String::new();
    let mut len = 0;
    loop {
        let start = head.len();
        assert!(client.read_line(&mut head).await.unwrap() > 0);
        let line = &head[start..];
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            len = value.trim().parse::<usize>().unwrap();
        }
    }
    assert!(head.starts_with(&format!("{method} /network/outbound HTTP/")));
    let mut body = vec![0; len];
    client.read_exact(&mut body).await.unwrap();
    let mut upstream = UnixStream::connect(real).await.unwrap();
    head.pop();
    head.pop();
    head.push_str("Connection: close\r\n\r\n");
    upstream.write_all(head.as_bytes()).await.unwrap();
    upstream.write_all(&body).await.unwrap();
    let mut reply = vec![];
    upstream.read_to_end(&mut reply).await.unwrap();
    assert!(
        reply.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&reply)
    );
    (client.into_inner(), reply)
}

async fn interrupt(bx: &LiteBox, home: &Path, next: Policy, fault: &str) {
    let path = home
        .join("boxes")
        .join(bx.id().as_str())
        .join("sockets/gvproxy-ctl.sock");
    let real = path.with_file_name("real.sock");
    std::fs::rename(&path, &real).unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    let net = bx.network();
    let update = tokio::spawn(async move { net.update_outbound(next).await });
    let (mut read, prior) = exchange(&listener, &real, "GET").await;
    read.write_all(&prior).await.unwrap();
    drop(read);
    let (mut put, applied) = exchange(&listener, &real, "PUT").await;
    if fault == "cancel" {
        update.abort();
        assert!(update.await.unwrap_err().is_cancelled());
        // A cancelled caller may already have closed its control connection.
        let _ = put.write_all(&applied).await;
    } else {
        drop(put);
        let (mut get, installed) = exchange(&listener, &real, "GET").await;
        if fault == "lost" {
            get.write_all(&installed).await.unwrap();
            drop(get);
            update.await.unwrap().unwrap();
        } else {
            let err = update.await.unwrap().unwrap_err();
            assert!(err.to_string().contains("gvproxy"), "{err}");
            drop(get);
        }
    }
    drop(listener);
    std::fs::rename(real, path).unwrap();
}

async fn exercise(fault: &str) {
    let home = PerTestBoxHome::new();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .unwrap();
    let db = home.path.join("db/boxlite.db");
    let bx = runtime.create(common::alpine_opts(), None).await.unwrap();
    bx.start().await.unwrap();
    let target = GuestDestination::bind();
    let neighbor = GuestDestination::bind();
    let next = Policy {
        deny_net: Some(vec![target.rule()]),
        ..Default::default()
    };
    let check = async |bx: &LiteBox, policy: &Policy, allowed: bool| {
        assert_eq!(&saved(&db, bx), policy);
        let info = bx.info().await.unwrap().network.unwrap().outbound;
        assert_eq!(
            serde_json::to_value(info).unwrap(),
            serde_json::to_value(policy).unwrap()
        );
        target.check(bx, allowed).await;
        neighbor.check(bx, true).await;
    };
    let prior = Policy::default();
    bx.network().update_outbound(prior.clone()).await.unwrap();
    check(&bx, &prior, true).await;
    match fault {
        "invalid" => {
            let mut rules = vec!["203.0.113.7".to_string(); 128];
            rules.push(target.rule());
            let long = Policy {
                deny_net: Some(rules.clone()),
                ..Default::default()
            };
            bx.network().update_outbound(long.clone()).await.unwrap();
            check(&bx, &long, false).await;
            rules.push("example.org:65536".into());
            for rules in [vec![neighbor.rule(); 10_000], rules] {
                let bad = Policy {
                    deny_net: Some(rules),
                    ..Default::default()
                };
                assert!(matches!(
                    bx.network().update_outbound(bad).await,
                    Err(boxlite::BoxliteError::InvalidArgument(_))
                ));
                check(&bx, &long, false).await;
            }
        }
        "busy" => {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let error = bx
                .network()
                .update_outbound(next.clone())
                .await
                .unwrap_err();
            conn.execute_batch("ROLLBACK").unwrap();
            assert!(
                error.to_string().contains("locked") || error.to_string().contains("busy"),
                "{error}"
            );
            check(&bx, &prior, true).await;
        }
        _ => {
            timeout(
                Duration::from_secs(25),
                interrupt(&bx, &home.path, next.clone(), fault),
            )
            .await
            .unwrap();
            if fault == "timeout" {
                check(&bx, &prior, false).await;
            } else {
                timeout(Duration::from_secs(5), async {
                    while saved(&db, &bx) != next {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .expect("confirmed denial never reached SQLite");
                check(&bx, &next, false).await;
            }
        }
    }
    bx.network().update_outbound(next.clone()).await.unwrap();
    check(&bx, &next, false).await;
    bx.stop().await.unwrap();
    let bx = runtime.get(bx.id().as_str()).await.unwrap().unwrap();
    bx.start().await.unwrap();
    check(&bx, &next, false).await;
    bx.stop().await.unwrap();
}

#[tokio::test]
async fn outbound_guest_invalid_update() {
    exercise("invalid").await;
}
#[tokio::test]
async fn outbound_guest_busy() {
    exercise("busy").await;
}
#[tokio::test]
async fn outbound_guest_cancel() {
    exercise("cancel").await;
}
#[tokio::test]
async fn outbound_guest_lost_reply() {
    exercise("lost").await;
}
#[tokio::test]
async fn outbound_guest_timeout() {
    exercise("timeout").await;
}
