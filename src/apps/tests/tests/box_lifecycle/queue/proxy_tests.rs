use super::super::{during, guarded, stop_owner};
use super::*;
use std::{future::pending, time::Duration};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(2);

fn rejects<T>(result: Test<T>, reason: &str) {
    match result {
        Ok(_) => panic!("accepted {reason}"),
        Err(err) => assert_eq!(err.to_string(), reason),
    }
}

#[tokio::test]
async fn early_proxy_exit_wins_over_a_ready_request() {
    rejects(
        during(async { Ok(()) }, async { Ok(503) }).await,
        "queue proxy exited early",
    );
    rejects(
        during(async { Err("forwarding stopped".into()) }, async {
            Ok(503)
        })
        .await,
        "forwarding stopped",
    );
    rejects(
        during(
            guarded(async { panic!("injected proxy panic") }),
            pending::<Test>(),
        )
        .await,
        "queue test task panicked",
    );
    let first = super::super::combine(Err("initial failure".into()), Err("close failure".into()));
    rejects(first, "initial failure (cleanup: close failure)");
    for result in [Ok(()), Err("late forwarding failure")] {
        let (exit, after_response) = oneshot::channel();
        let mut proxy = Box::pin(async {
            after_response.await??;
            Ok(())
        });
        assert_eq!(during(&mut proxy, async { Ok(503) }).await.unwrap(), 503);
        exit.send(result).unwrap();
        let mut stopped = false;
        let shutdown = async {
            stopped = true;
            Ok(())
        };
        rejects(
            stop_owner(proxy, shutdown).await,
            result.err().unwrap_or("proxy exited before shutdown"),
        );
        assert!(stopped);
    }
}

#[tokio::test]
async fn both_notices_must_match_the_first_ticket() -> Test {
    let ticket = Ticket {
        connection: Uuid::new_v4(),
        sequence: 7,
    };
    let next = Ticket {
        sequence: 8,
        ..ticket
    };
    let stale = Ticket {
        connection: Uuid::new_v4(),
        ..ticket
    };
    for (sent, result, error) in [
        (ticket, ticket, None),
        (next, ticket, Some("wrong forwarded ticket")),
        (ticket, stale, Some("wrong script ticket")),
        (ticket, next, Some("wrong script ticket")),
    ] {
        for reply_first in [false, true] {
            let (mark, proof) = receipt();
            let send = || mark.forwarded.send(sent).map_err(|_| "lost sender");
            let reply = || {
                mark.replied
                    .send((result, redis::Value::BulkString(b"expired".to_vec())))
                    .map_err(|_| "lost observer")
            };
            if reply_first {
                reply()?;
                send()?;
            } else {
                send()?;
                reply()?;
            }
            let checked = proof.verify(ticket, b"expired").await;
            if let Some(reason) = error {
                rejects(checked, reason);
            } else {
                checked?;
            }
        }
    }
    let (mark, proof) = receipt();
    mark.forwarded
        .send(ticket)
        .map_err(|_| "missing receiver")?;
    let no_reply =
        async { tokio::try_join!(proof.verify(ticket, b"expired"), async { Test::Ok(503) }) };
    assert!(timeout(Duration::from_millis(50), no_reply).await.is_err());
    drop(mark.replied);
    let (mark, proof) = receipt();
    drop(mark.replied);
    rejects(
        proof.verify(ticket, b"expired").await,
        "missing script reply",
    );
    let (mark, proof) = receipt();
    drop(mark.forwarded);
    rejects(
        proof.verify(ticket, b"expired").await,
        "missing forwarding notice",
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    Wrong,
    Missing,
    Half,
    Skipped,
    ScriptError,
    Push,
    Duplicate,
    ExtraBytes,
    RequestTail,
    DroppedObserver,
    NoWrite,
    Closed,
    Stalled,
}

async fn exchange(fault: Fault) -> Test {
    let mut batch = redis::pipe();
    batch
        .cmd("CLIENT")
        .arg("SETINFO")
        .arg("LIB-NAME")
        .arg("test")
        .cmd("PING")
        .cmd("MGET")
        .arg("a")
        .arg("b")
        .cmd("EVAL")
        .arg("return ARGV[1]")
        .arg(0)
        .arg("expired")
        .cmd("EVAL")
        .arg("return ARGV[1]")
        .arg(0)
        .arg("expired");
    let packed = batch.get_packed_pipeline();
    let (mut client, api) = duplex(4096);
    let (envoy, mut server) = duplex(4096);
    let (finish, drain) = oneshot::channel();
    let (mark, proof) = receipt();
    let (send_ticket, mut ticket) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let mut resume = Some(resume);
    let mut target = Some((send_ticket, mark));
    let inspect = async |ticket: Ticket, args: &[Vec<u8>]| {
        if args[0] != b"EVAL" || target.is_none() {
            return Ok(None);
        }
        let (notify, mark) = target.take().ok_or("duplicate target")?;
        notify.send(ticket).map_err(|_| "lost ticket")?;
        if matches!(fault, Fault::NoWrite) {
            require(
                resume.take().ok_or("repeated pause")?.await? == ticket,
                "wrong resume",
            )?;
            return Err("injected pre-write error".into());
        }
        Ok(Some(mark))
    };
    let mut proxy = Box::pin(bridge(api, envoy, inspect, drain));
    let mut proof = Some(proof);
    if matches!(fault, Fault::DroppedObserver) {
        drop(proof.take());
    }
    let io = async {
        client.write_all(&packed).await?;
        if matches!(fault, Fault::NoWrite) {
            let paused = (&mut ticket).await?;
            let observed = proof.as_mut().ok_or("lost proof")?;
            require(
                observed.forwarded.try_recv() == Err(oneshot::error::TryRecvError::Empty),
                "premature forwarding receipt",
            )?;
            release.send(paused).map_err(|_| "lost resume")?;
            return pending::<Test>().await;
        }
        let mut commands = vec![0; packed.len()];
        server.read_exact(&mut commands).await?;
        require(commands == packed, "changed request bytes")?;
        if matches!(fault, Fault::Closed) {
            server.shutdown().await?;
            return pending::<Test>().await;
        }
        if matches!(fault, Fault::Stalled) {
            return Ok(());
        }
        let mut parts: Vec<&[u8]> = vec![
            b"-ERR unsupported\r\n+PONG\r\n*2\r\n$-1\r\n*2\r\n:1\r\n$3\r\n",
            b"two\r\n$7\r\nex",
            b"pired\r\n$7\r\nexpired\r\n",
        ];
        match fault {
            Fault::Wrong => parts[2] = b"ample\r\n$7\r\nexpired\r\n",
            Fault::Missing => {
                parts.truncate(1);
                parts.push(b"two\r\n");
            }
            Fault::Half => parts.truncate(2),
            Fault::Skipped => {
                // A later, identical result cannot fill a missing slot at drain.
                parts[2] = b"pired\r\n";
            }
            Fault::ScriptError => {
                parts.truncate(1);
                parts.push(b"two\r\n-ERR failed\r\n$7\r\nexpired\r\n");
            }
            Fault::Push => parts.push(b">1\r\n+message\r\n"),
            Fault::Duplicate => parts.push(b"$7\r\nexpired\r\n"),
            Fault::ExtraBytes => parts.push(b"$2\r\nx"),
            Fault::RequestTail => client.write_all(b"*1\r\n$4\r\nP").await?,
            _ => (),
        }
        for part in parts {
            server.write_all(part).await?;
            let mut bytes = vec![0; part.len()];
            client.read_exact(&mut bytes).await?;
            require(bytes == part, "changed reply bytes")?;
        }
        if matches!(fault, Fault::Missing | Fault::Half) {
            server.shutdown().await?;
            return pending::<Test>().await;
        }
        Ok(())
    };
    during(&mut proxy, io).await?;
    let selected = ticket.await?;
    require(selected.sequence == 4, "handshake or pipeline lost a slot")?;
    finish.send(()).map_err(|_| "lost drain")?;
    if matches!(fault, Fault::Stalled | Fault::Skipped) {
        return timeout(Duration::from_millis(100), proxy)
            .await
            .map_err(|_| "incomplete reply drain")?;
    }
    proxy.await?;
    proof
        .ok_or("observer went missing")?
        .verify(selected, b"expired")
        .await
}

#[tokio::test]
async fn pipeline_counts_frames_and_preserves_original_bytes() -> Test {
    timeout(LIMIT, exchange(Fault::None)).await??;
    for (fault, reason) in [
        (Fault::Wrong, "unexpected first script result"),
        (Fault::ScriptError, "unexpected first script result"),
        (Fault::Push, "unexpected response protocol"),
        (Fault::Half, "early upstream EOF"),
        (Fault::Missing, "early upstream EOF"),
        (Fault::Duplicate, "unsolicited reply"),
        (Fault::ExtraBytes, "undrained reply or ticket"),
        (Fault::RequestTail, "partial command at drain"),
        (Fault::DroppedObserver, "lost forwarding observer"),
        (Fault::NoWrite, "injected pre-write error"),
        (Fault::Closed, "early upstream EOF"),
        (Fault::Stalled, "incomplete reply drain"),
        (Fault::Skipped, "incomplete reply drain"),
    ] {
        rejects(timeout(LIMIT, exchange(fault)).await?, reason);
    }
    Ok(())
}

#[tokio::test]
async fn full_reply_fifo_cannot_lose_a_command() -> Test {
    let command = redis::cmd("PING").get_packed_command();
    let packed = command.repeat(PIPELINE + 1);
    let (mut client, api) = duplex(packed.len());
    let (envoy, _server) = duplex(packed.len());
    let (_finish, drain) = oneshot::channel();
    client.write_all(&packed).await?;
    let result = timeout(LIMIT, bridge(api, envoy, async |_, _| Ok(None), drain)).await?;
    rejects(result, "reply FIFO full or closed");
    Ok(())
}
