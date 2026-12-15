//! Exercise the two independent bounds on queued and dispatched RPCs.
use super::*;

#[tokio::test]
async fn saturated_reads_release_capacity_when_callers_cancel() {
    let (client, mut socket) = pair().await;
    let read = || {
        client.call(
            "thread/read",
            json!({"threadId":THREAD,"includeTurns":false}),
        )
    };
    let mut waiting = Vec::new();
    // Poll without yielding so the driver cannot drain the outbound queue.
    for _ in 0..64 {
        let mut request = Box::pin(read());
        assert!(futures::poll!(&mut request).is_pending());
        waiting.push(request);
    }
    assert!(matches!(
        read().await,
        Err(BoxliteError::ResourceExhausted(_))
    ));
    for _ in 0..64 {
        receive(&mut socket, "thread/read").await;
    }
    // The queue is empty but all response slots are still occupied.
    assert!(matches!(
        read().await,
        Err(BoxliteError::ResourceExhausted(_))
    ));
    drop(waiting);
    let server = async {
        let request = receive(&mut socket, "thread/read").await;
        write(
            &mut socket,
            json!({"id":request["id"],"result":{"thread":{"id":THREAD}}}),
        )
        .await;
    };
    let (answer, ()) = tokio::join!(read(), server);
    assert_eq!(answer.unwrap()["thread"]["id"], THREAD);
}

#[tokio::test]
async fn malformed_frame_closes_pending_and_future_reads() {
    let (client, mut socket) = pair().await;
    let read = || client.call("thread/read", json!({"threadId":THREAD}));
    let server = async {
        receive(&mut socket, "thread/read").await;
        socket.send(Message::Pong(vec![])).await.unwrap();
        socket.send(Message::Text("{".into())).await.unwrap();
    };
    let (answer, ()) = tokio::join!(read(), server);
    assert!(answer.unwrap_err().to_string().contains("connection lost"));
    assert!(client.closed());
    assert!(
        read()
            .await
            .unwrap_err()
            .to_string()
            .contains("connection lost")
    );
    assert!(client.subscribe().is_err());
}

#[tokio::test]
async fn resume_rejects_another_thread_without_exposing_its_history() {
    let (client, mut socket) = pair().await;
    let other = "01950123-4567-7890-aaaa-0123456789ac";
    let agent = session_for_lookup(client);
    let server = async {
        let request = receive(&mut socket, "thread/resume").await;
        write(
            &mut socket,
            json!({"id":request["id"],"result":{"thread":{"id":other,"turns":[]}}}),
        )
        .await;
    };
    let (result, ()) = tokio::join!(agent.events(Default::default()), server);
    assert!(
        matches!(result, Err(BoxliteError::InvalidState(message)) if message.contains("different thread") && !message.contains(other))
    );
}

#[tokio::test]
async fn only_matching_thread_ids_are_accepted_on_lookup() {
    let (client, _socket) = pair().await;
    let other = "codex_01950123-4567-7890-aaaa-0123456789ac";
    let session = Session::new(
        client,
        json!({"thread":{"id":THREAD}}),
        Some(other),
        Default::default(),
    );
    assert!(matches!(session, Err(BoxliteError::InvalidState(_))));
}

#[tokio::test]
async fn rejected_requests_do_not_leak_provider_details_or_poison_the_socket() {
    let (client, mut socket) = pair().await;
    for (reason, expected) in [
        ("usage limit reached", "quota exhausted"),
        ("unexpected", "request rejected"),
    ] {
        let server = async {
            let req = receive(&mut socket, "thread/read").await;
            write(
                &mut socket,
                json!({"id":req["id"],"error":{"message":format!("{reason} private")}}),
            )
            .await;
        };
        let (answer, ()) = tokio::join!(
            client.call("thread/read", json!({"threadId":THREAD})),
            server
        );
        let message = answer.unwrap_err().to_string();
        assert!(message.contains(expected) && !message.contains("private"));
    }
}

#[test]
fn incomplete_history_and_unknown_notifications_are_not_answers() {
    for turn in [
        json!({"id":"u","status":"pending"}),
        json!({"status":"completed"}),
        json!({"id":"","status":"completed"}),
    ] {
        assert!(protocol::turn_state(AGENT, &turn).is_err());
    }
    let turn = json!({"id":"u","status":"completed","items":[
        {"type":"agentMessage","text":"answer"},{"type":"commandExecution","text":"private"}
    ]});
    let state = protocol::turn_state(AGENT, &turn).unwrap();
    assert_eq!(state.result.unwrap().text.as_deref(), Some("answer"));
    assert!(protocol::event(&json!({"method":"unknown","params":{"threadId":THREAD}})).is_none());
}
