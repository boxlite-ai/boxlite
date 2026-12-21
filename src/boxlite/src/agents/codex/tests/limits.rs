//! Exercise the two independent bounds on queued and dispatched RPCs.
use super::*;

#[tokio::test]
async fn live_turn_ignores_interrupted_history_until_completion() {
    let (client, mut socket) = pair().await;
    let session = Session::new(
        client,
        json!({"thread":{"id":THREAD}}),
        None,
        Default::default(),
    )
    .unwrap();
    let mut events = session.client.subscribe().unwrap();
    session.client.started("live");
    for expected in [AgentTurnStatus::Running, AgentTurnStatus::Cancelled] {
        let history = async {
            let read = receive(&mut socket, "thread/read").await;
            write(
                &mut socket,
                json!({"id":read["id"],"result":{"thread":{"id":THREAD,
                "turns":[{"id":"live","status":"interrupted","items":[]}]}}}),
            )
            .await;
        };
        let (state, ()) = tokio::join!(session.turn("live"), history);
        let state = state.unwrap();
        assert_eq!(state.status, expected);
        assert_eq!(state.result.is_none(), expected == AgentTurnStatus::Running);
        if expected == AgentTurnStatus::Running {
            assert_eq!(session.client.active().as_deref(), Some("live"));
            write(
                &mut socket,
                json!({"method":"turn/completed","params":{
                "threadId":THREAD,"turn":{"id":"live","status":"interrupted"}}}),
            )
            .await;
            assert_eq!(events.recv().await.unwrap().kind, "turn/completed");
        }
    }
}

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

#[tokio::test]
async fn historical_lookup_cannot_reactivate_a_completed_turn() {
    let (client, mut socket) = pair().await;
    let session = Session::new(
        client,
        json!({"thread":{"id":THREAD}}),
        None,
        Default::default(),
    )
    .unwrap();
    let mut events = session.client.subscribe().unwrap();
    session.client.started("recent");
    write(
        &mut socket,
        json!({"method":"turn/completed","params":{
        "threadId":THREAD,"turn":{"id":"recent","status":"completed"}}}),
    )
    .await;
    assert_eq!(events.recv().await.unwrap().kind, "turn/completed");
    assert_eq!(session.client.active(), None);

    let history = async {
        let read = receive(&mut socket, "thread/read").await;
        write(
            &mut socket,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD,
            "turns":[{"id":"older","status":"completed","items":[]}]}}}),
        )
        .await;
    };
    let (old, ()) = tokio::join!(session.turn("older"), history);
    assert_eq!(old.unwrap().status, AgentTurnStatus::Completed);

    // Apply the stale in-progress snapshot after the completion and history read.
    session.client.started("recent");
    assert_eq!(session.client.active(), None);
    session.client.started("next");
    session.client.started("recent");
    assert_eq!(session.client.active().as_deref(), Some("next"));
}

#[tokio::test]
async fn late_starts_ignore_multiple_completions_and_duplicate_notifications() {
    let (client, mut socket) = pair().await;
    client.bind(THREAD);
    let mut events = client.subscribe().unwrap();
    for id in ["first", "second", "second"] {
        write(
            &mut socket,
            json!({"method":"turn/completed","params":{
            "threadId":THREAD,"turn":{"id":id,"status":"completed"}}}),
        )
        .await;
        assert_eq!(events.recv().await.unwrap().turn_id.as_deref(), Some(id));
    }
    client.started("first");
    assert_eq!(client.active(), None);
    client.started("third");
    client.started("second");
    assert_eq!(client.active().as_deref(), Some("third"));
}
