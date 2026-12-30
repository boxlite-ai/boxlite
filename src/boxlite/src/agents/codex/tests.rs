mod connection;
mod history;
mod limits;
mod models;
use super::*;
use futures::{SinkExt, StreamExt};
use tokio::io::DuplexStream;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const THREAD: &str = "01950123-4567-7890-aaaa-0123456789ab";
const AGENT: &str = "codex_01950123-4567-7890-aaaa-0123456789ab";

#[test]
fn only_canonical_ids_route_to_codex() {
    assert_eq!(protocol::thread_id(AGENT), Some(THREAD));
    for bad in [
        "codex_",
        "ses_demo",
        THREAD,
        &format!("codex_{AGENT}"),
        &format!("{AGENT}/other"),
        &AGENT.replace('-', ""),
        &AGENT.to_uppercase(),
    ] {
        assert!(!is_agent_id(bad), "{bad}");
    }
}

#[test]
fn provider_errors_are_actionable_without_disclosing_native_messages() {
    for (info, expected) in [
        (
            json!({"httpConnectionFailed":{"httpStatusCode":401}}),
            "log in",
        ),
        (
            json!({"responseStreamConnectionFailed":{"httpStatusCode":403}}),
            "denied",
        ),
        (json!("apiKeySpendLimitExceeded"), "quota"),
        (json!("rateLimitExceeded"), "rate limit"),
        (json!("other"), "turn failed"),
    ] {
        let error = json!({"codexErrorInfo":info,"message":"Bearer secret"});
        let message = protocol::failure(&error);
        assert!(message.contains(expected), "{message}");
        assert!(!message.contains("secret"));
    }
}

#[test]
fn history_is_scoped_to_the_requested_thread_turn_and_phase() {
    let history = json!({"id":THREAD,"turns":[
        {"id":"a","status":"completed","items":[
            {"type":"agentMessage","phase":"commentary","text":"working"},
            {"type":"agentMessage","phase":"final_answer","text":"answer"},
            {"type":"agentMessage","text":"fallback"}]},
        {"id":"b","status":"completed","items":[
            {"type":"agentMessage","text":"first"},
            {"type":"agentMessage","text":"last"},
            {"type":"agentMessage","phase":"partial_answer","text":"partial"}]},
        {"id":"c","status":"interrupted","items":[]},
        {"id":"d","status":"failed","error":{"codexErrorInfo":"usageLimitExceeded","message":"Bearer secret"}}
    ]});
    let result = |id| {
        protocol::lookup(AGENT, &history, id)
            .unwrap()
            .result
            .unwrap()
    };
    assert_eq!(result("a").text.as_deref(), Some("answer"));
    assert_eq!(result("b").text.as_deref(), Some("last"));
    assert_eq!(result("c").status, AgentTurnStatus::Cancelled);
    assert_eq!(
        result("d").error.as_deref(),
        Some("Codex provider quota exhausted")
    );
    assert!(matches!(
        protocol::lookup(AGENT, &history, "missing"),
        Err(BoxliteError::NotFound(_))
    ));
    assert!(protocol::lookup("codex_01950123-4567-7890-aaaa-0123456789ac", &history, "a").is_err());
}

#[test]
fn only_supported_create_options_reach_the_server() {
    let mut options = AgentCreateOptions {
        cwd: Some("/work".into()),
        ..Default::default()
    };
    options.config.model = Some("test-model".into());
    options.config.reasoning = Some("high".into());
    options.config.instructions = Some("Review only".into());
    let params = start_params(&options).unwrap();
    capture_params("thread/start", &params);
    assert_eq!(params["model"], "test-model");
    assert_eq!(params["cwd"], "/work");
    assert_eq!(params["developerInstructions"], "Review only");
    assert_eq!(params["config"]["model_reasoning_effort"], "high");
    assert_eq!(params["approvalPolicy"], "never");
    options.config.permissions = Some(json!({"mode":"interactive"}));
    assert!(matches!(
        start_params(&options),
        Err(BoxliteError::Unsupported(_))
    ));
}

type Socket = WebSocketStream<DuplexStream>;

// The optional schema target consumes the actual adapter requests captured
// at the mock server. Only these synthetic test cases write fixtures.
fn capture_params(method: &str, params: &Value) {
    let Some(directory) = std::env::var_os("BOXLITE_CODEX_TEST_CAPTURE") else {
        return;
    };
    let name = match method {
        "thread/start" => "ThreadStartParams",
        "thread/read" => "ThreadReadParams",
        "thread/resume" => "ThreadResumeParams",
        "thread/list" => "ThreadListParams",
        "thread/turns/list" => "ThreadTurnsListParams",
        "thread/items/list" => "ThreadItemsListParams",
        "turn/start" => "TurnStartParams",
        "turn/steer" => "TurnSteerParams",
        "turn/interrupt" => "TurnInterruptParams",
        _ => return,
    };
    let path =
        std::path::PathBuf::from(directory).join(format!("{name}-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(path, serde_json::to_vec(params).unwrap()).unwrap();
}

async fn receive<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    method: &str,
) -> Value {
    let request = receive_any(socket).await;
    assert_eq!(request["method"], method);
    request
}

async fn receive_any<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
) -> Value {
    let msg = socket.next().await.unwrap().unwrap();
    let request: Value = serde_json::from_slice(&msg.into_data()).unwrap();
    capture_params(request["method"].as_str().unwrap(), &request["params"]);
    request
}

async fn write<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    msg: Value,
) {
    socket.send(Message::Text(msg.to_string())).await.unwrap();
}

async fn pair() -> (Client, Socket) {
    let (client, server) = tokio::io::duplex(65536);
    let connect = Client::handshake(client, "test-capability", permit().unwrap());
    let accept = async {
        // Tungstenite requires an unboxed HTTP error response in this callback.
        #[allow(clippy::result_large_err)]
        let mut socket = tokio_tungstenite::accept_hdr_async(
            server,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                assert_eq!(req.headers()["authorization"], "Bearer test-capability");
                Ok(resp)
            },
        )
        .await
        .unwrap();
        let init = receive(&mut socket, "initialize").await;
        write(&mut socket, json!({"id":init["id"],"result":{}})).await;
        receive(&mut socket, "initialized").await;
        socket
    };
    let (client, socket) = tokio::join!(connect, accept);
    (client.unwrap(), socket)
}

fn session(client: Client) -> Agent {
    Agent::new(
        Session::new(
            client,
            json!({"thread":{"id":THREAD}}),
            None,
            AgentConfig::default(),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn early_delta_and_controls_keep_the_native_turn_identity() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let mut events = agent.events(Default::default()).await.unwrap();
    let server = tokio::spawn(async move {
        let start = receive(&mut socket, "turn/start").await;
        assert_eq!(start["params"]["threadId"], THREAD);
        assert_eq!(start["params"]["input"][0]["text"], "hello");
        write(
            &mut socket,
            json!({"method":"item/agentMessage/delta","params":{
            "threadId":THREAD,"turnId":"u","itemId":"i","delta":"text","secret":"private"}}),
        )
        .await;
        write(
            &mut socket,
            json!({"id":start["id"],"result":{"turn":{"id":"u","status":"inProgress"}}}),
        )
        .await;
        let steer = receive(&mut socket, "turn/steer").await;
        assert_eq!(steer["params"]["expectedTurnId"], "u");
        write(
            &mut socket,
            json!({"id":steer["id"],"result":{"turnId":"u"}}),
        )
        .await;
        let interrupt = receive(&mut socket, "turn/interrupt").await;
        assert_eq!(interrupt["params"]["turnId"], "u");
        write(&mut socket, json!({"id":interrupt["id"],"result":{}})).await;
        let read = receive(&mut socket, "thread/read").await;
        assert_eq!(read["params"]["includeTurns"], true);
        write(
            &mut socket,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD,"turns":[
            {"id":"u","status":"completed","items":[{"type":"agentMessage","text":"text"}]}]}}}),
        )
        .await;
    });
    let turn = agent.send("hello", Default::default()).await.unwrap();
    let event = events.next().await.unwrap().unwrap();
    assert_eq!(event.agent_id, AGENT);
    assert_eq!(event.turn_id.as_deref(), Some("u"));
    assert_eq!(event.data, json!({"itemId":"i","delta":"text"}));
    let receipt = turn.steer("more", Default::default()).await.unwrap();
    assert_eq!(receipt.turn_id, "u");
    turn.interrupt(Default::default()).await.unwrap();
    let result = turn.wait(Default::default()).await.unwrap();
    assert_eq!(result.text.as_deref(), Some("text"));
    assert_eq!(result.status, AgentTurnStatus::Completed);
    server.await.unwrap();
    assert!(events.next().await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn missing_admission_reply_retires_the_connection_without_replaying() {
    let (client, mut socket) = pair().await;
    client.bind(THREAD);
    let mut first = Box::pin(client.call("turn/start", json!({"threadId":THREAD,"input":[]})));
    tokio::select! {
        _ = &mut first => panic!("server has not replied"),
        _ = receive(&mut socket, "turn/start") => {}
    }
    drop(first);
    write(
        &mut socket,
        json!({"method":"turn/completed","params":{"threadId":THREAD,"turn":{"id":"u","status":"completed"}}}),
    )
    .await;
    let server = async {
        let read = receive(&mut socket, "thread/read").await;
        write(&mut socket, json!({"id":read["id"],"result":{}})).await;
    };
    let (_, read) = tokio::join!(
        server,
        client.call(
            "thread/read",
            json!({"threadId":THREAD,"includeTurns":true})
        )
    );
    read.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(31)).await;
    tokio::task::yield_now().await;
    assert!(
        client.closed(),
        "unanswered turn/start kept the session wedged"
    );
    assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
}

#[tokio::test]
async fn cancelled_admission_cannot_replay_or_steer_an_existing_turn() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let options = AgentSendOptions {
        mode: AgentSendMode::Reject,
        ..Default::default()
    };
    let mut first = Box::pin(agent.send("first", Default::default()));
    let start = tokio::select! {
        _ = &mut first => panic!("server has not replied"),
        request = receive(&mut socket, "turn/start") => request,
    };
    drop(first);
    let err = agent.send("second", options.clone()).await.unwrap_err();
    assert!(err.to_string().contains("admission unknown"));
    write(
        &mut socket,
        json!({"id":start["id"], "result":{"turn":{"status":"inProgress","id":"original"}}}),
    )
    .await;
    let server = async {
        let read = receive(&mut socket, "thread/read").await;
        write(
            &mut socket,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD,"turns":[
            {"id":"original","status":"inProgress","items":[]}]}}}),
        )
        .await;
    };
    // Synchronize with the reader without issuing another turn/start.
    let (_, observed) = tokio::join!(server, agent.get_turn("original"));
    assert_eq!(
        observed.unwrap().state().unwrap().status,
        AgentTurnStatus::Running
    );
    let server = async {
        let read = receive(&mut socket, "thread/read").await;
        write(
            &mut socket,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD,"turns":[
            {"id":"original","status":"inProgress","items":[]}]}}}),
        )
        .await;
    };
    let (_, busy) = tokio::join!(server, agent.send("third", options));
    assert!(busy.unwrap_err().to_string().contains("busy"));
}

fn session_for_lookup(client: Client) -> Agent {
    Agent::new(
        Session::new(
            client,
            json!({"thread":{"id":THREAD}}),
            Some(AGENT),
            AgentConfig::default(),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn failed_resume_preserves_history_and_does_not_create_a_thread() {
    let (client, mut socket) = pair().await;
    let agent = session_for_lookup(client);
    let server = async {
        let request = receive(&mut socket, "thread/resume").await;
        assert_eq!(request["params"]["threadId"], THREAD);
        write(
            &mut socket,
            json!({"id":request["id"],"error":{"message":"thread_active_writer"}}),
        )
        .await;
        let read = receive(&mut socket, "thread/read").await;
        write(
            &mut socket,
            json!({"id":read["id"],"result":{"thread":{"id":THREAD,"turns":[
            {"id":"old","status":"interrupted","items":[]}]}}}),
        )
        .await;
    };
    let consumer = async {
        let err = agent.send("hello", Default::default()).await.unwrap_err();
        assert!(err.to_string().contains("active writer"));
        let history = agent.get_turn("old").await.unwrap().state().unwrap();
        assert_eq!(history.status, AgentTurnStatus::Cancelled);
    };
    tokio::join!(server, consumer);
}

#[tokio::test]
async fn out_of_order_replies_and_provider_errors_are_isolated() {
    let (client, mut socket) = pair().await;
    let server = async {
        let first = receive(&mut socket, "thread/read").await;
        let second = receive(&mut socket, "turn/start").await;
        write(
            &mut socket,
            json!({"id":second["id"],"error":{"message":"unauthorized Bearer secret"}}),
        )
        .await;
        write(
            &mut socket,
            json!({"id":first["id"],"result":{"thread":{"id":THREAD}}}),
        )
        .await;
    };
    let (_, read, send) = tokio::join!(
        server,
        client.call("thread/read", json!({"threadId":THREAD})),
        client.call(
            "turn/start",
            json!({"threadId":THREAD,"input":input("hello")})
        )
    );
    assert_eq!(read.unwrap()["thread"]["id"], THREAD);
    let message = send.unwrap_err().to_string();
    assert!(message.contains("authentication"));
    assert!(!message.contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn idle_session_is_retained_until_the_last_subscriber_leaves() {
    let (client, _socket) = pair().await;
    let receiver = client.subscribe().unwrap();
    let session = Session::new(
        client,
        json!({"thread":{"id":THREAD}}),
        None,
        Default::default(),
    )
    .unwrap();
    *session.last_access.lock() = Instant::now() - RETENTION;
    let key = Key {
        box_id: crate::BoxIDMint::mint(),
        started: None,
        agent: AGENT.into(),
    };
    let slot = Slot::default();
    slot.set(Arc::new(session)).unwrap();
    SESSIONS.lock().insert(key.clone(), slot.clone());
    retain_until_idle(key.clone(), slot);
    tokio::task::yield_now().await;
    tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(SESSIONS.lock().contains_key(&key));
    drop(receiver);
    tokio::time::advance(RETENTION + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(!SESSIONS.lock().contains_key(&key));
}

#[tokio::test]
async fn slow_subscriber_gets_an_error_and_interactive_requests_are_denied() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let mut events = agent.events(Default::default()).await.unwrap();
    for thread in ["01950123-4567-7890-aaaa-0123456789ac", THREAD] {
        write(&mut socket, json!({"method":"turn/started","params":{"threadId":thread,"turn":{"id":"u","status":"inProgress"}}})).await;
    }
    assert_eq!(events.next().await.unwrap().unwrap().agent_id, AGENT);
    let delta = json!({"method":"item/agentMessage/delta","params":{"threadId":THREAD,"turnId":"u","itemId":"i","delta":"x"}});
    for _ in 0..257 {
        write(&mut socket, delta.clone()).await;
    }
    // The reply also confirms the driver processed all preceding frames.
    write(
        &mut socket,
        json!({"id":42,"method":"item/commandExecution/requestApproval","params":{}}),
    )
    .await;
    let frame = socket.next().await.unwrap().unwrap();
    let reply: Value = serde_json::from_slice(&frame.into_data()).unwrap();
    assert_eq!(reply["id"], 42);
    assert_eq!(reply["error"]["code"], -32601);
    assert!(matches!(
        events.next().await,
        Some(Err(BoxliteError::ResourceExhausted(_)))
    ));
}

#[tokio::test]
async fn unsupported_retry_and_replay_options_do_not_reach_codex() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let control = AgentControlOptions {
        idempotency_key: Some("key".into()),
    };
    assert!(agent.backend.interrupt("u", &control).await.is_err());
    assert!(agent.backend.steer("u", "next", &control).await.is_err());
    assert!(
        agent
            .events(AgentEventsOptions {
                after: Some("cursor".into())
            })
            .await
            .is_err()
    );
    assert!(
        agent
            .send(
                "test",
                AgentSendOptions {
                    idempotency_key: Some("key".into()),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    drop(agent);
    assert!(!matches!(socket.next().await, Some(Ok(Message::Text(_)))));
}

#[tokio::test]
async fn large_history_fits_in_one_websocket_frame() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let server = async {
        let request = receive(&mut socket, "thread/read").await;
        let reply = json!({"id":request["id"],"result":{"thread":{"id":THREAD,"turns":[
            {"id":"old","status":"completed","items":[{"type":"agentMessage","text":"x".repeat(17 << 20)}]},
            {"id":"latest","status":"completed","items":[{"type":"agentMessage","text":"done"}]}
        ]}}});
        let _ = socket.send(Message::Text(reply.to_string())).await;
    };
    let (turn, ()) = tokio::join!(agent.get_turn("latest"), server);
    assert_eq!(
        turn.unwrap()
            .state()
            .unwrap()
            .result
            .unwrap()
            .text
            .as_deref(),
        Some("done")
    );
}
