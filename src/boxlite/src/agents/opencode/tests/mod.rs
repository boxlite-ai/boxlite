//! Adapter tests against a scripted OpenCode server on in-memory connections.
//! Response shapes follow what OpenCode 2.2.2 returned to the same requests.

mod history;
mod models;

use super::http::EventParser;
use super::*;
use crate::agents::{Agent, AgentItemStatus, AgentWaitOptions};
use crate::litebox::{BoxConnection, BoxTunnel, TunnelOptions};
use base64::Engine;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Answers each tunnel connection with the next scripted response and keeps
/// every request it received, so tests assert on what the adapter sent. An
/// empty response closes the connection without replying, as a lost response.
#[derive(Default)]
struct ScriptedServer {
    /// How long each response takes.
    delay: Duration,
    responses: Mutex<VecDeque<String>>,
    requests: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl BoxNetworkBackend for ScriptedServer {
    async fn tunnel(
        &self,
        _target: SocketAddr,
        _options: TunnelOptions,
    ) -> BoxliteResult<BoxTunnel> {
        let response = self.responses.lock().unwrap().pop_front();
        let response = Arc::new(Mutex::new(response));
        let requests = Arc::clone(&self.requests);
        let delay = self.delay;
        Ok(BoxTunnel::new(None, move || {
            let response = response.lock().unwrap().take();
            let requests = Arc::clone(&requests);
            async move {
                let response = response
                    .ok_or_else(|| BoxliteError::Network("no scripted response left".into()))?;
                let (client, mut server) = UnixStream::pair()?;
                tokio::spawn(async move {
                    let request = read_request(&mut server).await;
                    requests.lock().unwrap().push(request);
                    if !delay.is_zero() {
                        // The clock jumps over the delay only: paused, it would also
                        // jump while a request is still on its way.
                        tokio::time::pause();
                        tokio::time::sleep(delay).await;
                        tokio::time::resume();
                    }
                    let _ = server.write_all(response.as_bytes()).await;
                    let _ = server.shutdown().await;
                });
                Ok(BoxConnection::new(client))
            }
        }))
    }
}

/// Sends `head` on its one connection, notifies `head_sent`, and then neither
/// writes nor closes, as a server that stalls mid-response.
struct StalledServer {
    head: &'static str,
    head_sent: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl BoxNetworkBackend for StalledServer {
    async fn tunnel(
        &self,
        _target: SocketAddr,
        _options: TunnelOptions,
    ) -> BoxliteResult<BoxTunnel> {
        let head = self.head;
        let head_sent = Arc::clone(&self.head_sent);
        Ok(BoxTunnel::new(None, move || {
            let head_sent = Arc::clone(&head_sent);
            async move {
                let (client, mut server) = UnixStream::pair()?;
                tokio::spawn(async move {
                    read_request(&mut server).await;
                    let _ = server.write_all(head.as_bytes()).await;
                    head_sent.notify_one();
                    std::future::pending::<()>().await;
                    drop(server);
                });
                Ok(BoxConnection::new(client))
            }
        }))
    }
}

type Requests = Arc<Mutex<Vec<String>>>;

fn scripted_session(responses: Vec<String>) -> (Session, Requests) {
    scripted_session_with_password(responses, &uuid::Uuid::new_v4().to_string())
}

fn scripted_session_with_password(responses: Vec<String>, password: &str) -> (Session, Requests) {
    slow_session(responses, password, Duration::ZERO)
}

fn slow_session(responses: Vec<String>, password: &str, delay: Duration) -> (Session, Requests) {
    let backend = Arc::new(ScriptedServer {
        delay,
        responses: Mutex::new(responses.into()),
        requests: Arc::default(),
    });
    let requests = Arc::clone(&backend.requests);
    let server = Arc::new(Server::new(
        &crate::runtime::id::BoxIDMint::mint(),
        backend,
        password,
    ));
    let info = json!({ "id": "ses_test", "model": { "providerID": "fake", "id": "model" } });
    (Session::new(server, &info).unwrap(), requests)
}

/// Read one request head and its `content-length` body.
async fn read_request(stream: &mut UnixStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some(end) = text.find("\r\n\r\n") {
            let length =
                header(&text[..end], "content-length").map_or(0, |value| value.parse().unwrap());
            if bytes.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8(bytes).unwrap()
}

fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn request_lines(requests: &Requests) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.lines().next().unwrap_or_default().to_owned())
        .collect()
}

fn body_of(request: &str) -> Value {
    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

fn ok(body: Value) -> String {
    respond("200 OK", body)
}

fn respond(status: &str, body: Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(feature = "rest")]
pub(in crate::agents) async fn scripted_events(events: &[Value]) -> AgentEventStream {
    let (session, _) = scripted_session(vec![event_response(events)]);
    session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap()
}

/// An SSE response whose body ends when the scripted server closes the connection.
fn event_response(events: &[Value]) -> String {
    let mut body = String::from(": heartbeat\n\n");
    for event in events {
        body.push_str(&format!("data: {event}\n\n"));
    }
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}")
}

fn empty() -> String {
    ok(json!({ "data": [] }))
}

fn user(id: &str, created: f64) -> Value {
    json!({ "id": id, "type": "user", "text": "hi", "time": { "created": created } })
}

fn assistant(id: &str, text: &str, finish: Option<&str>) -> Value {
    let mut message = json!({
        "id": id, "type": "assistant", "agent": "build",
        "content": [{ "type": "text", "text": text }],
        "tokens": { "input": 3, "output": 2 }, "cost": 0,
    });
    if let Some(finish) = finish {
        message["finish"] = json!(finish);
    }
    message
}

fn idle(outcome: &str) -> Value {
    json!({ "id": "msg_idle", "type": "idle", "outcome": outcome })
}

/// The notice OpenCode adds before it continues a run, here after a restart.
fn synthetic() -> Value {
    json!({ "id": "msg_syn", "type": "synthetic", "description": "Continuing after restart",
            "text": "The server restarted while you were working." })
}

/// History as OpenCode pages it: newest first, ending at the turn's input.
fn history(newest_first: Vec<Value>) -> String {
    ok(json!({ "data": newest_first, "cursor": { "next": "eyJuZXh0IjoxfQ" } }))
}

#[tokio::test]
async fn opencode_controls_use_native_session_scope() {
    let running = vec![assistant("msg_2", "tick", None), user("msg_earlier", 10.0)];
    let (session, requests) = scripted_session(vec![
        ok(json!({ "data": {} })),
        empty(),
        history(running),
        ok(json!({ "interrupted": true })),
        respond("204 No Content", Value::Null),
    ]);
    let state = session.turn_state("msg_earlier", AgentTurnStatus::Running, None);
    let agent = Agent::new(session);
    let turn = agent.turn(state);
    let control = AgentControlOptions::default();

    let receipt = turn
        .steer("change direction", control.clone())
        .await
        .unwrap();
    turn.interrupt(control.clone()).await.unwrap();
    agent.close(control).await.unwrap();

    assert_eq!(receipt.turn_id, "msg_earlier");
    assert_eq!(receipt.status, AgentSteeringStatus::Accepted);
    assert!(is_message_id(&receipt.id));
    assert_eq!(
        request_lines(&requests),
        [
            "POST /api/session/ses_test/prompt HTTP/1.1",
            INBOX,
            NEWEST,
            INTERRUPT,
            "DELETE /api/session/ses_test HTTP/1.1",
        ]
    );
    let requests = requests.lock().unwrap();
    assert_eq!(
        body_of(&requests[0]),
        json!({ "id": receipt.id, "text": "change direction", "delivery": "steer" })
    );
    assert_eq!(body_of(&requests[3]), json!({}));
}

const INBOX: &str = "GET /api/session/ses_test/inbox HTTP/1.1";
const NEWEST: &str = "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1";
const CANCEL: &str = "DELETE /api/session/ses_test/inbox/msg_3 HTTP/1.1";
const INTERRUPT: &str = "POST /api/session/ses_test/interrupt HTTP/1.1";

/// Interrupt `turn_id` against these responses; returns what the adapter sent.
async fn interrupt(turn_id: &str, responses: Vec<String>) -> (BoxliteResult<()>, Vec<String>) {
    let (session, requests) = scripted_session(responses);
    let outcome = session.interrupt(turn_id, &Default::default()).await;
    (outcome, request_lines(&requests))
}

fn waiting(id: &str) -> String {
    ok(json!({ "data": [{ "id": id, "type": "user", "delivery": "queue" }] }))
}

fn cancelled() -> String {
    respond("204 No Content", Value::Null)
}

#[tokio::test]
async fn interrupting_a_queued_turn_leaves_the_running_one_alone() {
    let running = vec![assistant("msg_2", "tick", None), user("msg_1", 10.0)];

    let (outcome, sent) = interrupt(
        "msg_3",
        vec![waiting("msg_3"), cancelled(), history(running)],
    )
    .await;

    outcome.unwrap();
    assert_eq!(sent, [INBOX, CANCEL, NEWEST]);
}

#[tokio::test]
async fn interrupting_a_queued_turn_stops_it_when_it_started_meanwhile() {
    // OpenCode answers a cancel that came too late with 204 as well.
    let started = || vec![user("msg_3", 30.0), idle("succeeded")];

    let (outcome, sent) = interrupt(
        "msg_3",
        vec![
            waiting("msg_3"),
            cancelled(),
            history(started()),
            history(started()),
            ok(json!({ "interrupted": true })),
        ],
    )
    .await;

    outcome.unwrap();
    assert_eq!(sent, [INBOX, CANCEL, NEWEST, NEWEST, INTERRUPT]);
}

#[tokio::test]
async fn interrupting_an_ended_turn_leaves_newer_work_alone() {
    let completed = assistant("msg_2", "done", Some("stop"));
    let cut_off = assistant("msg_2", "tick", None);
    for step in [completed, cut_off] {
        let newer = vec![
            assistant("msg_4", "tick", None),
            user("msg_3", 30.0),
            step,
            user("msg_1", 10.0),
        ];

        let (outcome, sent) = interrupt("msg_1", vec![empty(), history(newer)]).await;

        outcome.unwrap();
        assert_eq!(sent, [INBOX, NEWEST]);
    }
}

#[tokio::test]
async fn a_turn_longer_than_one_history_read_can_still_be_interrupted() {
    // Every read of `newest` and the 19 pages behind it holds only steps.
    let read = |newest: Value| {
        let page = |page: usize| {
            let step = assistant(&format!("msg_step{page}"), "tick", Some("tool-calls"));
            let messages = if page == 0 {
                vec![newest.clone()]
            } else {
                vec![step]
            };
            ok(json!({ "data": messages, "cursor": { "next": format!("cGFnZQ{page}") } }))
        };
        (0..HISTORY_MAX_PAGES).map(page).collect::<Vec<_>>()
    };
    let step = assistant("msg_2", "tick", Some("tool-calls"));

    let mut busy = vec![empty()];
    busy.extend(read(step.clone()));
    busy.extend(read(step));
    busy.push(ok(json!({ "interrupted": true })));
    let (outcome, sent) = interrupt("msg_1", busy).await;
    outcome.unwrap();
    assert_eq!(sent.last().unwrap(), INTERRUPT);

    let mut at_rest = vec![empty()];
    at_rest.extend(read(idle("succeeded")));
    at_rest.push(history(vec![idle("succeeded")]));
    let (outcome, sent) = interrupt("msg_1", at_rest).await;
    assert!(
        matches!(outcome, Err(BoxliteError::NotFound(_))),
        "{outcome:?}"
    );
    assert!(!sent.contains(&INTERRUPT.to_owned()));
}

#[tokio::test]
async fn an_id_that_is_not_a_message_never_reaches_an_interrupt_path() {
    let (outcome, sent) = interrupt("msg_1/../..", vec![]).await;

    assert!(
        matches!(outcome, Err(BoxliteError::NotFound(_))),
        "{outcome:?}"
    );
    assert!(sent.is_empty());
}

#[tokio::test]
async fn opencode_replies_use_the_pending_request_owner_and_native_payload() {
    for (id, request, reply, expected) in [
        (
            "per_own",
            json!({ "source": {"messageID": "msg_step"} }),
            AgentResponse::Permission { approved: true },
            json!({ "decision": "once" }),
        ),
        (
            "per_own",
            json!({}),
            AgentResponse::Permission { approved: false },
            json!({ "decision": "reject" }),
        ),
        (
            "frm_own",
            json!({ "metadata": { "tool": { "messageID": "msg_step" } }, "fields": [{ "key": "q0", "type": "string" }] }),
            AgentResponse::Answer {
                text: "A".into(),
                data: None,
            },
            json!({ "answer": { "q0": "A" } }),
        ),
        (
            "frm_own",
            json!({ "metadata": { "tool": { "messageID": "msg_step" } } }),
            AgentResponse::Answer {
                text: String::new(),
                data: Some(
                    serde_json::value::RawValue::from_string(r#"{"q0":["A"],"q1":false}"#.into())
                        .unwrap(),
                ),
            },
            json!({ "answer": { "q0": ["A"], "q1": false } }),
        ),
    ] {
        let child = expected["decision"] == "reject";
        let owner = if child { "ses_child" } else { "ses_test" };
        let mut request = request;
        request["id"] = json!(id);
        request["sessionID"] = json!(owner);
        let mut responses = vec![
            ok(json!({ "data": [request] })),
            history(vec![assistant("msg_step", "", None), user("msg_1", 10.0)]),
        ];
        if child {
            responses.push(ok(
                json!({ "data": { "parentID": "ses_test", "time": { "created": 11.0 } } }),
            ));
        }
        responses.extend([
            respond("204 No Content", Value::Null),
            empty(),
            history(vec![idle("succeeded"), user("msg_1", 10.0)]),
        ]);
        let (session, requests) = scripted_session(responses);
        let session = Session::new(
            session.server,
            &json!({ "id": "ses_test", "location": { "directory": "/work/a &b+" } }),
        )
        .unwrap();
        let turn = Agent::new(session)
            .respond(id, reply, AgentControlOptions::default())
            .await
            .unwrap();
        let snapshot = turn.state().unwrap();
        assert_eq!(snapshot.id, "msg_1");
        assert_eq!(snapshot.status, AgentTurnStatus::Completed);
        let resource = if id.starts_with("per_") {
            "permission"
        } else {
            "form"
        };
        let expected_list = if resource == "permission" {
            "/api/permission/request"
        } else {
            "/api/form"
        };
        assert_eq!(
            request_lines(&requests)[0],
            format!("GET {expected_list}?location%5Bdirectory%5D=%2Fwork%2Fa%20%26b%2B HTTP/1.1")
        );
        let request = format!("POST /api/session/{owner}/{resource}/{id}/reply HTTP/1.1");
        let requests = requests.lock().unwrap();
        let posted = requests
            .iter()
            .find(|received| received.lines().next() == Some(&request))
            .unwrap();
        assert_eq!(body_of(posted), expected);
    }
}

#[tokio::test]
async fn opencode_rejects_replies_for_unrelated_sessions_and_mismatched_types() {
    for (owner, is_not_found) in [("ses_sibling", true), ("ses_test", false)] {
        let (session, requests) = scripted_session(vec![
            ok(
                json!({ "data": [{ "id": "per_own", "sessionID": owner, "source": { "messageID": "msg_step" } }] }),
            ),
            history(vec![
                assistant("msg_step", "", None),
                user("msg_1", 10.0),
                idle("succeeded"),
            ]),
            ok(json!({ "data": {} })),
        ]);
        let reply = AgentResponse::Answer {
            text: "yes".into(),
            data: None,
        };
        let error = Agent::new(session)
            .respond("per_own", reply, AgentControlOptions::default())
            .await
            .unwrap_err();
        if is_not_found {
            assert!(matches!(error, BoxliteError::NotFound(_)), "{error}");
        } else {
            assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
        }
        assert!(
            request_lines(&requests)
                .iter()
                .all(|request| request.starts_with("GET "))
        );
    }
}

#[tokio::test]
async fn send_queues_text_under_a_minted_id_with_the_password() {
    // The extra byte makes the Basic credentials require Base64 padding.
    let password = format!("{}x", uuid::Uuid::new_v4());
    let (session, requests) = scripted_session_with_password(
        vec![ok(
            json!({ "data": { "type": "user", "delivery": "queue" } }),
        )],
        &password,
    );

    let state = session
        .send("hello", &AgentSendOptions::default())
        .await
        .unwrap();

    assert!(is_message_id(&state.id), "{}", state.id);
    assert_eq!(
        (state.status, state.agent_id.as_str()),
        (AgentTurnStatus::Queued, "ses_test")
    );
    let request = requests.lock().unwrap()[0].clone();
    assert!(
        request.starts_with("POST /api/session/ses_test/prompt HTTP/1.1"),
        "{request}"
    );
    let credentials = header(&request, "authorization")
        .unwrap()
        .strip_prefix("Basic ")
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(credentials)
            .unwrap(),
        format!("opencode:{password}").as_bytes()
    );
    assert_eq!(
        body_of(&request),
        json!({ "id": state.id, "text": "hello", "delivery": "queue" })
    );
}

#[tokio::test]
async fn a_lost_send_response_is_retried_with_the_same_id() {
    let (session, requests) = scripted_session(vec![String::new(), ok(json!({ "data": {} }))]);

    let state = session
        .send("hello", &AgentSendOptions::default())
        .await
        .unwrap();

    let bodies: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| body_of(request))
        .collect();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1], "the retry repeats the minted ID");
    assert_eq!(bodies[1]["id"], json!(state.id));
}

#[tokio::test]
async fn a_send_lost_twice_names_the_turn_to_reconcile() {
    let (session, requests) = scripted_session(vec![String::new(), String::new()]);

    let error = session
        .send("hello", &AgentSendOptions::default())
        .await
        .err()
        .unwrap();

    let turn_id = body_of(&requests.lock().unwrap()[0])["id"]
        .as_str()
        .unwrap()
        .to_owned();
    match error {
        BoxliteError::Network(message) => {
            assert!(message.contains("is uncertain"), "{message}");
            assert!(
                message.contains(&format!("agent.get_turn({turn_id:?})")),
                "{message}"
            );
        }
        other => panic!("expected Network, got {other}"),
    }
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "one retry, then no further submission"
    );
}

#[tokio::test]
async fn a_turn_in_the_inbox_is_queued() {
    let inbox = ok(json!({ "data": [{ "id": "msg_1", "type": "user", "delivery": "queue" }] }));
    let (session, requests) = scripted_session(vec![inbox]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::Queued);
    assert_eq!(
        request_lines(&requests),
        ["GET /api/session/ses_test/inbox HTTP/1.1"]
    );
}

#[tokio::test]
async fn a_turn_in_history_reports_its_execution_outcome() {
    let page = history(vec![
        idle("succeeded"),
        assistant("msg_2", "pong: hi", Some("stop")),
        user("msg_1", 10.0),
    ]);
    let (session, requests) = scripted_session(vec![empty(), page]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::Completed);
    let result = state.result.unwrap();
    assert_eq!(
        (result.text.as_deref(), result.outcome),
        (Some("pong: hi"), Some(AgentOutcome::Answer))
    );
    assert_eq!(result.usage.unwrap()[0]["message_id"], "msg_2");
    assert_eq!(
        request_lines(&requests),
        [
            "GET /api/session/ses_test/inbox HTTP/1.1",
            "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn a_turn_without_an_outcome_stays_running() {
    // A Box stop cut the step off; the managed service resumes it at boot.
    let page = history(vec![assistant("msg_2", "tick", None), user("msg_1", 10.0)]);
    let (session, requests) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::Running);
    assert!(state.result.is_none());
    assert_eq!(
        request_lines(&requests),
        [
            "GET /api/session/ses_test/inbox HTTP/1.1",
            "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1",
            "GET /api/permission/request HTTP/1.1",
            "GET /api/form HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn a_turn_missing_from_history_is_not_found() {
    let first =
        ok(json!({ "data": [user("msg_9", 10.0)], "cursor": { "next": "eyJwYWdlIjoyfQ" } }));
    let last = ok(json!({ "data": [], "cursor": { "next": null } }));
    let (session, requests) = scripted_session(vec![empty(), first, last]);

    let error = session.turn("msg_1").await.err().unwrap();

    assert!(matches!(error, BoxliteError::NotFound(_)), "{error}");
    // OpenCode 2.2.2 answers InvalidCursorError when a cursor comes with `order`.
    assert_eq!(
        request_lines(&requests)[2],
        "GET /api/session/ses_test/message?limit=50&cursor=eyJwYWdlIjoyfQ HTTP/1.1"
    );
}

#[tokio::test]
async fn an_assistant_message_id_is_not_a_turn() {
    let page = history(vec![
        assistant("msg_2", "done", Some("stop")),
        user("msg_1", 10.0),
    ]);
    let last = ok(json!({ "data": [], "cursor": { "next": null } }));
    let (session, _) = scripted_session(vec![empty(), page, last]);

    let result = session.turn("msg_2").await;

    assert!(
        matches!(&result, Err(BoxliteError::NotFound(_))),
        "{:?}",
        result.map(|state| state.status)
    );
}

#[tokio::test]
async fn a_history_cursor_outside_base64url_never_reaches_a_request() {
    let page = ok(json!({ "data": [user("msg_9", 10.0)], "cursor": { "next": "a&order=asc" } }));
    let (session, requests) = scripted_session(vec![empty(), page]);

    let error = session.turn("msg_1").await.err().unwrap();

    assert!(matches!(error, BoxliteError::NotFound(_)), "{error}");
    assert_eq!(
        request_lines(&requests),
        [
            "GET /api/session/ses_test/inbox HTTP/1.1",
            "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn history_is_searched_for_at_most_1000_messages() {
    let pages = (0..HISTORY_MAX_PAGES).map(|page| {
        ok(json!({ "data": [user(&format!("msg_old{page}"), 10.0)],
                   "cursor": { "next": format!("cGFnZQ{page}") } }))
    });
    let (session, requests) = scripted_session(std::iter::once(empty()).chain(pages).collect());

    let error = session.turn("msg_1").await.err().unwrap();

    assert!(
        matches!(&error, BoxliteError::NotFound(message) if message.contains("last 1000 messages")),
        "{error}"
    );
    assert_eq!(request_lines(&requests).len(), 1 + HISTORY_MAX_PAGES);
}

#[tokio::test]
async fn native_errors_keep_their_tag_and_class() {
    let missing = json!({ "_tag": "SessionNotFoundError", "sessionID": "ses_test", "message": "Session not found" });
    let (session, _) = scripted_session(vec![respond("404 Not Found", missing)]);

    let error = session
        .send("hello", &AgentSendOptions::default())
        .await
        .err()
        .unwrap();

    match error {
        BoxliteError::NotFound(message) => assert!(
            message.contains("SessionNotFoundError Session not found"),
            "{message}"
        ),
        other => panic!("expected NotFound, got {other}"),
    }
}

#[tokio::test]
async fn a_running_turn_waits_on_its_own_and_its_subagent_requests() {
    // Shapes recorded on 2.2.2: a `.env` read, the question tool, and a subagent read.
    let page = history(vec![assistant("msg_2", "", None), user("msg_1", 10.0)]);
    let permissions = ok(json!({ "data": [
        { "id": "per_own", "sessionID": "ses_test", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_2", "id": "call_read" } },
        { "id": "per_child", "sessionID": "ses_child", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c1", "id": "call_read" } },
        { "id": "per_other", "sessionID": "ses_test", "action": "bash", "resources": ["ls"],
          "source": { "type": "tool", "messageID": "msg_elsewhere", "id": "call_bash" } },
    ] }));
    let forms = ok(json!({ "data": [
        { "id": "frm_own", "sessionID": "ses_test", "title": "Questions",
          "metadata": { "kind": "question", "tool": { "messageID": "msg_2", "id": "call_question" } },
          "fields": [{ "key": "q0", "title": "Choice", "description": "Pick one", "type": "string", "custom": true }] },
    ] }));
    let child = ok(
        json!({ "data": { "id": "ses_child", "parentID": "ses_test", "time": { "created": 12.0 } } }),
    );
    let (session, _) = scripted_session(vec![empty(), page, permissions, forms, child]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::WaitingInput);
    let ids: Vec<&str> = state
        .requests
        .iter()
        .map(|request| request.id.as_str())
        .collect();
    assert_eq!(ids, ["per_own", "per_child", "frm_own"]);
    assert!(
        state
            .requests
            .iter()
            .all(|request| request.turn_id == "msg_1")
    );
    match &state.requests[0].kind {
        AgentRequestKind::Permission { tool, arguments } => {
            assert_eq!(
                (tool.as_str(), &arguments["resources"]),
                ("read", &json!([".env"]))
            );
        }
        other => panic!("expected a permission, got {other:?}"),
    }
    match &state.requests[2].kind {
        AgentRequestKind::Question { text, schema } => {
            assert_eq!(text, "Pick one");
            assert_eq!(schema.as_ref().unwrap()[0]["key"], "q0");
        }
        other => panic!("expected a question, got {other:?}"),
    }
}

#[tokio::test]
async fn a_subagent_from_an_earlier_turn_does_not_block_this_one() {
    let page = history(vec![assistant("msg_2", "", None), user("msg_1", 10.0)]);
    let permissions = ok(json!({ "data": [
        { "id": "per_child", "sessionID": "ses_child", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c1", "id": "call_read" } },
    ] }));
    let earlier_child = ok(
        json!({ "data": { "id": "ses_child", "parentID": "ses_test", "time": { "created": 5.0 } } }),
    );
    let (session, _) = scripted_session(vec![empty(), page, permissions, empty(), earlier_child]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::Running);
    assert!(state.requests.is_empty());
}

#[tokio::test]
async fn a_later_turn_that_continues_a_subagent_waits_on_its_requests() {
    // The child was created during an earlier turn; this turn sends it a
    // follow-up through `subagent` with its `sessionID`, and the child asks.
    let mut continuing = assistant("msg_4", "", None);
    continuing["content"] = json!([{
        "type": "tool", "id": "call_sub", "name": "subagent",
        "state": { "status": "running", "metadata": {},
                   "input": { "prompt": "go on", "sessionID": "ses_child" } },
        "time": { "created": 21.0 },
    }]);
    let page = history(vec![continuing, user("msg_3", 20.0)]);
    let permissions = ok(json!({ "data": [
        { "id": "per_child", "sessionID": "ses_child", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c1", "id": "call_read" } },
    ] }));
    let earlier_child = ok(
        json!({ "data": { "id": "ses_child", "parentID": "ses_test", "time": { "created": 5.0 } } }),
    );
    let (session, _) = scripted_session(vec![empty(), page, permissions, empty(), earlier_child]);

    let state = session.turn("msg_3").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::WaitingInput);
    assert_eq!(state.requests.len(), 1, "{:?}", state.requests);
}

#[tokio::test]
async fn a_request_nested_nine_subagents_deep_blocks_the_turn_that_created_them() {
    // OpenCode's `experimental.subagent_depth` has no maximum.
    let page = history(vec![assistant("msg_2", "", None), user("msg_1", 10.0)]);
    let permissions = ok(json!({ "data": [
        { "id": "per_deep", "sessionID": "ses_c9", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c9", "id": "call_read" } },
    ] }));
    let chain = (1..=9).rev().map(|level| {
        let parent = if level == 1 {
            "ses_test".to_owned()
        } else {
            format!("ses_c{}", level - 1)
        };
        ok(
            json!({ "data": { "id": format!("ses_c{level}"), "parentID": parent,
                             "time": { "created": 12.0 } } }),
        )
    });
    let responses = [empty(), page, permissions, empty()]
        .into_iter()
        .chain(chain)
        .collect();
    let (session, _) = scripted_session(responses);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::WaitingInput);
    assert_eq!(state.requests.len(), 1, "{:?}", state.requests);
}

#[tokio::test]
async fn malformed_native_session_ids_never_reach_a_request_path() {
    let page = history(vec![assistant("msg_2", "", None), user("msg_1", 10.0)]);
    let permissions = ok(json!({ "data": [
        { "id": "per_bad", "sessionID": "ses_x/../../api/config", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c1", "id": "call_read" } },
        { "id": "per_child", "sessionID": "ses_child", "action": "read", "resources": [".env"],
          "source": { "type": "tool", "messageID": "msg_c2", "id": "call_read" } },
    ] }));
    let child = ok(
        json!({ "data": { "id": "ses_child", "parentID": "ses_test/../../api/config",
                                     "time": { "created": 12.0 } } }),
    );
    let (session, requests) = scripted_session(vec![empty(), page, permissions, empty(), child]);

    let state = session.turn("msg_1").await.unwrap();

    assert_eq!(state.status, AgentTurnStatus::Running);
    assert!(state.requests.is_empty());
    let lines = request_lines(&requests);
    assert_eq!(lines.last().unwrap(), "GET /api/session/ses_child HTTP/1.1");
    assert!(!lines.iter().any(|line| line.contains("..")), "{lines:?}");
}

#[tokio::test]
async fn events_follow_the_session_and_its_new_subagents_then_report_the_end() {
    let events = [
        json!({ "id": "evt_0", "type": "server.connected", "data": {} }),
        json!({ "id": "evt_1", "type": "session.inbox.enqueued", "data": { "sessionID": "ses_other", "inboxID": "msg_9" } }),
        json!({ "id": "evt_2", "type": "session.inbox.enqueued", "data": { "sessionID": "ses_test", "inboxID": "msg_1" } }),
        json!({ "id": "evt_3", "type": "session.created", "data": { "sessionID": "ses_child", "parentID": "ses_test" } }),
        json!({ "id": "evt_4", "type": "permission.asked", "data": { "id": "per_1", "sessionID": "ses_child" } }),
        json!({ "id": "evt_5", "type": "form.created", "data": { "form": { "id": "frm_1", "sessionID": "ses_test" } } }),
        json!({ "id": "evt_6", "type": "session.inbox.enqueued", "data": { "sessionID": "ses_child", "inboxID": "msg_c1" } }),
    ];
    let (session, requests) = scripted_session(vec![event_response(&events)]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    let kinds: Vec<&str> = items
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .map(|event| event.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "session.inbox.enqueued",
            "session.created",
            "permission.asked",
            "form.created",
            "session.inbox.enqueued"
        ]
    );
    let enqueued = items[0].as_ref().unwrap();
    assert_eq!(
        (enqueued.turn_id.as_deref(), enqueued.cursor.as_deref()),
        (Some("msg_1"), None)
    );
    assert_eq!(enqueued.data["id"], "evt_2");
    // A subagent's own input is not a turn of this agent.
    let child = items[4].as_ref().unwrap();
    assert_eq!(
        (child.agent_id.as_str(), child.turn_id.as_deref()),
        ("ses_test", None)
    );
    assert!(
        matches!(items.last(), Some(Err(BoxliteError::Network(message))) if message.contains("ended"))
    );
    assert_eq!(request_lines(&requests), ["GET /api/event HTTP/1.1"]);
}

#[tokio::test]
async fn events_end_at_a_subagent_with_a_malformed_session_id() {
    // An ID of any length would otherwise be held for as long as the stream is read.
    let child = format!("ses_{}", "a".repeat(64 * 1024));
    let events = [
        json!({ "type": "session.created", "data": { "sessionID": child, "parentID": "ses_test" } }),
        json!({ "type": "permission.asked", "data": { "id": "per_1", "sessionID": child } }),
    ];
    let (session, _) = scripted_session(vec![event_response(&events)]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    assert!(
        matches!(items.as_slice(), [Err(BoxliteError::Internal(_))]),
        "{:?}",
        items.iter().map(Result::is_ok).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn events_end_once_more_subagents_are_created_than_one_stream_follows() {
    let events: Vec<Value> = (0..=MAX_FOLLOWED_SUBAGENTS)
        .map(|n| json!({ "type": "session.created", "data": { "sessionID": format!("ses_child{n}"), "parentID": "ses_test" } }))
        .collect();
    let (session, _) = scripted_session(vec![event_response(&events)]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    let followed = items.iter().take_while(|item| item.is_ok()).count();
    assert_eq!(followed, MAX_FOLLOWED_SUBAGENTS);
    assert!(
        matches!(
            &items[followed..],
            [Err(BoxliteError::ResourceExhausted(_))]
        ),
        "{:?}",
        &items[followed..]
    );
}

#[tokio::test]
async fn events_end_with_an_internal_error_at_an_event_that_is_not_json() {
    let enqueued = json!({ "type": "session.inbox.enqueued", "data": { "sessionID": "ses_test", "inboxID": "msg_1" } });
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {{oops\n\ndata: {enqueued}\n\n"
    );
    let (session, _) = scripted_session(vec![response]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    assert!(
        matches!(items.as_slice(), [Err(BoxliteError::Internal(_))]),
        "{items:?}"
    );
}

#[tokio::test]
async fn events_before_an_invalid_event_in_the_same_chunk_are_delivered() {
    let enqueued = json!({ "type": "session.inbox.enqueued", "data": { "sessionID": "ses_test", "inboxID": "msg_1" } });
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {enqueued}\n\ndata: {{oops\n\n"
    );
    let (session, _) = scripted_session(vec![response]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    assert!(
        matches!(
            items.as_slice(),
            [Ok(event), Err(BoxliteError::Internal(_))] if event.turn_id.as_deref() == Some("msg_1")
        ),
        "{items:?}"
    );
}

#[tokio::test]
async fn opening_events_times_out_when_an_error_body_stalls() {
    let head = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 64\r\n\r\n{\"_tag\":";
    let head_sent = Arc::new(tokio::sync::Notify::new());
    let backend = StalledServer {
        head,
        head_sent: Arc::clone(&head_sent),
    };
    let password = uuid::Uuid::new_v4().to_string();
    let server = Arc::new(Server::new(
        &crate::runtime::id::BoxIDMint::mint(),
        Arc::new(backend),
        &password,
    ));
    let info = json!({ "id": "ses_test", "model": { "providerID": "fake", "id": "model" } });
    let session = Session::new(server, &info).unwrap();
    let options = AgentEventsOptions::default();
    let opening = tokio::time::timeout(Duration::from_secs(120), session.events(&options));
    tokio::pin!(opening);

    // Real time until the client has read the head; a paused clock would
    // jump past the connect deadline while that I/O is still in flight.
    tokio::select! {
        _ = &mut opening => panic!("opening events returned before the head was sent"),
        _ = head_sent.notified() => {}
    }
    tokio::select! {
        _ = &mut opening => panic!("opening events returned on a partial error body"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    // Paused time jumps to the next deadline once every task waits.
    tokio::time::pause();
    let opened = opening
        .await
        .expect("opening events hung on a stalled error body");

    assert!(
        matches!(&opened, Err(BoxliteError::Network(message)) if message.contains("timed out")),
        "{:?}",
        opened.map(|_| "a stream")
    );
}

#[tokio::test]
async fn events_end_with_a_network_error_when_the_body_fails() {
    // The second chunk announces 0x100 bytes, but the server closes after three.
    let enqueued = json!({ "type": "session.inbox.enqueued", "data": { "sessionID": "ses_test", "inboxID": "msg_1" } });
    let chunk = format!("data: {enqueued}\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n100\r\ncut",
        chunk.len()
    );
    let (session, _) = scripted_session(vec![response]);

    let stream = session
        .events(&AgentEventsOptions::default())
        .await
        .unwrap();
    let items: Vec<_> = stream.collect().await;

    assert!(
        matches!(
            items.as_slice(),
            [Ok(event), Err(BoxliteError::Network(message))]
                if event.turn_id.as_deref() == Some("msg_1") && message.contains("failed")
        ),
        "{items:?}"
    );
}

#[tokio::test]
async fn wait_deadline_returns_without_interrupting() {
    let page = history(vec![assistant("msg_2", "tick", None), user("msg_1", 10.0)]);
    let (session, requests) = scripted_session(vec![empty(), page, empty(), empty()]);
    let state = session.turn_state("msg_1", AgentTurnStatus::Running, None);
    let turn = Agent::new(session).turn(state);

    let error = turn
        .wait(AgentWaitOptions {
            timeout: Some(Duration::from_millis(200)),
        })
        .await
        .err()
        .unwrap();

    assert!(
        matches!(&error, BoxliteError::InvalidState(message) if message.contains("keeps running")),
        "{error}"
    );
    assert_eq!(
        request_lines(&requests),
        [
            "GET /api/session/ses_test/inbox HTTP/1.1",
            "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1",
            "GET /api/permission/request HTTP/1.1",
            "GET /api/form HTTP/1.1",
        ],
        "one poll, and no interrupt"
    );
}

#[tokio::test]
async fn wait_reports_a_turn_that_ended_without_an_outcome() {
    // The step never finished, and a later run took the next input.
    let page = history(vec![
        idle("succeeded"),
        assistant("msg_4", "x", Some("stop")),
        user("msg_3", 20.0),
        assistant("msg_2", "half", None),
        user("msg_1", 10.0),
    ]);
    let (session, _) = scripted_session(vec![empty(), page]);
    let state = session.turn_state("msg_1", AgentTurnStatus::Running, None);
    let turn = Agent::new(session).turn(state);

    let error = turn.wait(AgentWaitOptions::default()).await.err().unwrap();

    assert!(
        matches!(&error, BoxliteError::InvalidState(message) if message.contains("without a recorded outcome")),
        "{error}"
    );
}

#[test]
fn history_maps_each_execution_outcome() {
    let cancelled = observe(
        "msg_1",
        &[
            assistant("msg_2", "tick", Some("stop")),
            idle("interrupted"),
        ],
    );
    assert_eq!(cancelled.status, AgentTurnStatus::Cancelled);
    assert_eq!(cancelled.result.unwrap().text.as_deref(), Some("tick"));

    // Recorded on 2.2.2: a provider error ends the step with `finish: error`.
    let mut failing = assistant("msg_2", "", Some("error"));
    failing["error"] = json!({ "type": "provider.internal", "message": "fake provider failure" });
    let failed = observe("msg_1", &[failing, idle("failed")]);
    assert_eq!(failed.status, AgentTurnStatus::Failed);
    assert_eq!(
        failed.result.unwrap().error.as_deref(),
        Some("fake provider failure")
    );

    let running = observe("msg_1", &[assistant("msg_2", "tick", None)]);
    assert_eq!(
        (running.status, running.steps.as_slice()),
        (AgentTurnStatus::Running, ["msg_2".to_string()].as_slice())
    );
    assert!(running.result.is_none());
    assert_eq!(
        observe("msg_1", &[idle("paused")]).status,
        AgentTurnStatus::Unknown
    );
}

#[test]
fn queued_turns_in_one_busy_period_end_at_the_next_input() {
    // Recorded on 2.2.2: queued inputs drained in one busy period, one idle at the end.
    let later = [
        assistant("msg_2", "tick tick", Some("stop")),
        user("msg_3", 20.0),
        assistant("msg_4", "pong: queued A", Some("stop")),
        idle("succeeded"),
    ];
    let first = observe("msg_1", &later);
    assert_eq!(first.status, AgentTurnStatus::Completed);
    assert_eq!(first.result.unwrap().text.as_deref(), Some("tick tick"));
    assert_eq!(first.next_input, Some(20.0));
    assert_eq!(
        observe("msg_3", &later[2..])
            .result
            .unwrap()
            .text
            .as_deref(),
        Some("pong: queued A")
    );
}

#[test]
fn a_steered_input_shares_the_turn_and_a_cut_off_step_is_unknown() {
    let steered = [
        assistant("msg_2", "mine", Some("tool-calls")),
        user("msg_3", 20.0),
        assistant("msg_4", "theirs", Some("stop")),
        idle("succeeded"),
    ];
    let shared = observe("msg_1", &steered);
    assert_eq!(
        shared.status,
        AgentTurnStatus::Completed,
        "ends with the shared execution"
    );
    assert_eq!(
        (
            shared.result.unwrap().text.as_deref(),
            shared.steps.as_slice()
        ),
        (Some("mine"), ["msg_2".to_string()].as_slice())
    );

    // The step never finished; the next input came after a restart.
    let cut_off = [
        assistant("msg_2", "half", None),
        user("msg_3", 20.0),
        assistant("msg_4", "x", Some("stop")),
        idle("succeeded"),
    ];
    let unknown = observe("msg_1", &cut_off);
    assert_eq!(unknown.status, AgentTurnStatus::Unknown);
    assert!(unknown.result.is_none());
}

#[test]
fn a_resumed_run_completes_the_turn_and_the_input_it_delivered() {
    // At boot the service continues a cut-off turn after a `synthetic` notice
    // and delivers the queued input into the same run.
    let resumed = [
        assistant("msg_2", "half", None),
        synthetic(),
        user("msg_3", 20.0),
        assistant("msg_4", "pong: both", Some("stop")),
        idle("succeeded"),
    ];
    let first = observe("msg_1", &resumed);
    assert_eq!(first.status, AgentTurnStatus::Completed);
    let result = first.result.unwrap();
    assert_eq!((result.text.as_deref(), result.error), (Some("half"), None));
    let second = observe("msg_3", &resumed[3..]);
    assert_eq!(second.result.unwrap().text.as_deref(), Some("pong: both"));
}

#[test]
fn a_step_error_that_a_continuation_recovered_is_not_the_turn_error() {
    let mut cut_off = assistant("msg_2", "pon", None);
    cut_off["error"] = json!({ "type": "stream", "message": "stream ended early" });
    let later = [
        cut_off,
        synthetic(),
        assistant("msg_3", "g", Some("stop")),
        idle("succeeded"),
    ];

    let observed = observe("msg_1", &later);

    let result = observed.result.unwrap();
    assert_eq!(
        (observed.status, result.text.as_deref(), result.error),
        (AgentTurnStatus::Completed, Some("pong"), None)
    );
}

#[test]
fn a_failed_run_reports_the_reason_on_its_idle_marker() {
    // An exhausted resume fails the run with the reason on the idle marker.
    let mut failed = idle("failed");
    failed["error"] = json!({ "type": "aborted",
        "message": "Execution was interrupted repeatedly and will not be resumed automatically." });

    let observed = observe("msg_1", &[assistant("msg_2", "half", None), failed]);

    assert_eq!(observed.status, AgentTurnStatus::Failed);
    assert_eq!(
        observed.result.unwrap().error.as_deref(),
        Some("Execution was interrupted repeatedly and will not be resumed automatically.")
    );
}

#[test]
fn a_background_report_never_reopens_a_finished_turn() {
    // A background subagent reported after the turn's run went idle.
    let later = [
        assistant("msg_2", "started it", Some("stop")),
        idle("succeeded"),
        synthetic(),
        assistant("msg_3", "the report says", Some("stop")),
        idle("succeeded"),
    ];

    let observed = observe("msg_1", &later);

    assert_eq!(observed.status, AgentTurnStatus::Completed);
    assert_eq!(observed.result.unwrap().text.as_deref(), Some("started it"));
}

/// The step OpenCode 2.2.2 records when the user declines its tool call. It
/// takes the interrupt for a shutdown, so no idle marker follows.
fn declined_step(id: &str) -> Value {
    let mut step = assistant(id, "let me try", Some("error"));
    step["error"] = json!({ "type": "aborted", "message": "Step interrupted" });
    step["time"] = json!({ "created": 11.0, "completed": 12.0 });
    let tool = json!({
        "type": "tool", "id": "call_1", "name": "shell", "executed": false,
        "state": { "status": "error", "input": { "command": "touch /tmp/x" },
                   "error": { "type": "aborted", "message": "The user declined this tool call" } },
    });
    step["content"].as_array_mut().unwrap().push(tool);
    step
}

/// `msg_1` as the adapter reads it with these messages after it, oldest first.
async fn read_turn(later: &[Value]) -> AgentTurnState {
    let mut messages = vec![earlier_idle(), user("msg_1", 10.0)];
    messages.extend_from_slice(later);
    messages.reverse();
    let (session, _) = scripted_session(vec![empty(), history(messages), empty(), empty()]);
    session.turn("msg_1").await.unwrap()
}

#[tokio::test]
async fn a_declined_tool_call_cancels_the_turn_without_an_idle_marker() {
    let next_prompt = [
        declined_step("msg_2"),
        user("msg_3", 20.0),
        assistant("msg_4", "ok", Some("stop")),
        idle("succeeded"),
    ];
    // The second input was steered into the run that the decline ended.
    let steered = [
        assistant("msg_2", "let me try", Some("tool-calls")),
        user("msg_3", 20.0),
        declined_step("msg_4"),
        user("msg_5", 30.0),
        assistant("msg_6", "ok", Some("stop")),
        idle("succeeded"),
    ];
    for later in [
        &next_prompt[..1],
        &next_prompt[..2],
        &next_prompt[..],
        &steered[..3],
        &steered[..],
    ] {
        let turn = read_turn(later).await;

        assert_eq!(turn.status, AgentTurnStatus::Cancelled, "{later:?}");
        let result = turn.result.unwrap();
        assert_eq!(
            (result.status, result.text.as_deref(), result.error),
            (AgentTurnStatus::Cancelled, Some("let me try"), None)
        );
    }
}

#[tokio::test]
async fn only_a_settled_decline_that_nothing_follows_cancels_the_turn() {
    let changed = |change: fn(&mut Value)| {
        let mut step = declined_step("msg_2");
        change(&mut step);
        vec![step]
    };
    let followed_by = |later: &[Value]| [&[declined_step("msg_2")], later].concat();
    let running = AgentTurnStatus::Running;
    for (case, later, status) in [
        (
            "the step has not completed",
            changed(|step| step["time"]["completed"] = Value::Null),
            running,
        ),
        (
            "the step failed for another reason",
            changed(|step| step["error"]["type"] = json!("provider.internal")),
            running,
        ),
        (
            "the service shut down",
            changed(|step| {
                step["content"][1]["state"]["error"]["message"] =
                    json!("Interaction cancelled because the location shut down");
            }),
            running,
        ),
        (
            "another tool call has not settled",
            changed(|step| {
                let sibling =
                    json!({ "type": "tool", "id": "call_2", "state": { "status": "running" } });
                step["content"].as_array_mut().unwrap().push(sibling);
            }),
            running,
        ),
        ("a restart resumes it", followed_by(&[synthetic()]), running),
        (
            "a later step runs",
            followed_by(&[assistant("msg_3", "on it", None)]),
            running,
        ),
        (
            "the resumed run finished",
            followed_by(&[
                synthetic(),
                assistant("msg_3", "done", Some("stop")),
                idle("succeeded"),
            ]),
            AgentTurnStatus::Completed,
        ),
        (
            "an idle marker records another outcome",
            followed_by(&[idle("failed")]),
            AgentTurnStatus::Failed,
        ),
    ] {
        assert_eq!(read_turn(&later).await.status, status, "{case}");
    }
}

#[tokio::test]
async fn a_session_whose_only_turn_was_declined_is_ready() {
    let page = history(vec![
        declined_step("msg_2"),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let (session, _) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(
        (state.status, state.active_turn_id),
        (AgentStatus::Ready, None)
    );
}

#[tokio::test]
async fn a_declined_step_reads_as_its_own_items_only() {
    let page = || history(vec![declined_step("msg_2"), user("msg_1", 10.0)]);
    // The walk to the start of history reads a last, empty page.
    let (session, _) = scripted_session(vec![empty(), page(), empty()]);

    let items = session
        .items(&AgentPageOptions::default())
        .await
        .unwrap()
        .items;

    let listed: Vec<_> = items
        .iter()
        .map(|item| (item.id.as_str(), item.status))
        .collect();
    assert_eq!(
        listed,
        [
            ("msg_2:error", AgentItemStatus::Failed),
            ("msg_2:call_1", AgentItemStatus::Failed),
            ("msg_2:text:0", AgentItemStatus::Completed),
            ("msg_1", AgentItemStatus::Completed),
        ]
    );
}

#[tokio::test]
async fn a_reply_is_matched_to_its_turn_in_linear_time() {
    // The server in the Box chooses the page; it holds 20,000 running inputs.
    let inputs: Vec<Value> = (0..20_000)
        .map(|index| user(&format!("msg_u{index}"), 20_000.0 - f64::from(index)))
        .collect();
    let request =
        json!({ "id": "per_own", "sessionID": "ses_test", "source": { "messageID": "msg_x" } });
    let (session, requests) = scripted_session(vec![
        ok(json!({ "data": [request] })),
        ok(json!({ "data": inputs })),
    ]);
    let approve = AgentResponse::Permission { approved: true };

    let started = std::time::Instant::now();
    let error = Agent::new(session)
        .respond("per_own", approve, AgentControlOptions::default())
        .await
        .unwrap_err();

    assert!(matches!(error, BoxliteError::NotFound(_)), "{error}");
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 5, "{elapsed:?}");
    assert_eq!(request_lines(&requests).len(), 2, "no reply is sent");
}

#[test]
fn session_request_mints_an_id_and_maps_model_and_directory() {
    let mut options = AgentCreateOptions {
        cwd: Some("/work".into()),
        ..Default::default()
    };
    options.config.model = Some("fake/model".into());
    let request = SessionRequest::new(&options).unwrap();
    assert!(is_session_id(&request.id), "{}", request.id);
    assert_eq!(
        (
            &request.body["id"],
            &request.body["model"],
            &request.body["location"]
        ),
        (
            &json!(request.id),
            &json!({ "providerID": "fake", "id": "model" }),
            &json!({ "directory": "/work" })
        )
    );
    assert_eq!(
        request.body["permissions"],
        json!([
            { "action": "read", "resource": "*.env", "effect": "deny" },
            { "action": "read", "resource": "*.env.*", "effect": "deny" },
            { "action": "read", "resource": "*.env.example", "effect": "allow" },
        ]),
        "secret files stay blocked even with question and permission replies enabled"
    );

    options.config.model = Some("model-without-provider".into());
    assert!(matches!(
        SessionRequest::new(&options),
        Err(BoxliteError::InvalidArgument(_))
    ));
    options.config.model = None;
    options.config.permissions = Some(Value::Null);
    assert!(
        SessionRequest::new(&options).is_ok(),
        "JSON null means no permissions"
    );
}

#[test]
fn only_verified_versions_are_accepted() {
    assert!(check_version("2.2.2").is_ok());
    for version in ["2.0.15", "2.2.3", "2.2.2-beta.1"] {
        assert!(
            matches!(check_version(version), Err(BoxliteError::Unsupported(message)) if message.contains(version)),
            "{version}"
        );
    }
}

#[test]
fn setup_replies_map_to_a_service_state_or_a_refusal() {
    assert_eq!(
        parse_setup("stopped\nsecret\n").unwrap(),
        (ServiceState::Stopped, "secret".to_string())
    );
    assert_eq!(
        parse_setup("live\nsecret").unwrap(),
        (ServiceState::Live, "secret".to_string())
    );

    let refusal = |reply: &str| match parse_setup(reply) {
        Err(BoxliteError::InvalidState(message)) => message,
        other => panic!("expected InvalidState for {reply:?}, got {other:?}"),
    };
    assert!(refusal("remote\n").contains("opencode service unset remote"));
    let foreign = refusal("foreign http://127.0.0.1:4096\n");
    assert!(
        foreign.contains("runs at http://127.0.0.1:4096"),
        "{foreign}"
    );
    let long = format!("foreign http://{}\n", "a".repeat(500));
    assert!(refusal(&long).len() < 400, "a reported URL is truncated");

    for reply in ["live\n", "", "garbage\nsecret"] {
        match parse_setup(reply) {
            Err(BoxliteError::Internal(message)) => {
                assert!(!message.contains("secret"), "{message}")
            }
            other => panic!("expected Internal for {reply:?}, got {other:?}"),
        }
    }
}

#[test]
fn native_ids_are_checked_before_use_in_paths() {
    assert!(is_session_id("ses_e73cc8962ffej6cXCLaMIrn4mr"));
    assert!(is_session_id(&mint_id("ses_")));
    assert!(!is_session_id("ses_../../api"));
    assert!(!is_session_id("ses_"));
    assert!(!is_session_id(&format!("ses_{}", "a".repeat(61))));
    assert!(is_message_id("msg_18c3376e3001FnH4vAmSQF6xi5"));
    assert!(!is_message_id("ses_e73cc8962ffej6cXCLaMIrn4mr"));
}

#[test]
fn event_parser_joins_split_chunks_and_bounds_events() {
    let mut parser = EventParser::default();
    assert!(
        parse(&mut parser, b"data: {\"type\":\"a\"")
            .unwrap()
            .is_empty()
    );
    assert!(parse(&mut parser, b"}\n: heartbeat\n").unwrap().is_empty());
    assert_eq!(
        parse(&mut parser, b"\n").unwrap(),
        vec![json!({ "type": "a" })]
    );
    assert_eq!(
        parse(&mut parser, b"data: [1,\ndata: 2]\r\n\r\n").unwrap(),
        vec![json!([1, 2])]
    );

    let oversized = format!("data: \"{}", "x".repeat(1024 * 1024));
    assert!(matches!(
        parse(&mut parser, oversized.as_bytes()),
        Err(BoxliteError::ResourceExhausted(_))
    ));
}

#[test]
fn an_oversized_event_fails_even_when_it_completes_in_one_chunk() {
    let complete = format!("data: \"{}\"\n\n", "x".repeat(1024 * 1024));

    let result = parse(&mut EventParser::default(), complete.as_bytes());

    assert!(
        matches!(result, Err(BoxliteError::ResourceExhausted(_))),
        "{:?}",
        result.map(|events| events.len())
    );
}

#[test]
fn event_parsing_stays_linear_in_the_number_of_lines() {
    // A hostile server can send a whole read buffer of blank lines; the parser
    // must not rescan or shift the buffer once per line.
    let blank_lines = vec![b'\n'; 1024 * 1024];
    let started = std::time::Instant::now();

    let events = parse(&mut EventParser::default(), &blank_lines).unwrap();

    assert!(events.is_empty());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn event_parsing_stays_linear_when_a_line_arrives_byte_by_byte() {
    // A line split across many reads must not be searched again from its
    // start on every read.
    let line = format!("data: \"{}\"\n\n", "x".repeat(128 * 1024));
    let mut parser = EventParser::default();
    let mut events = Vec::new();
    let started = std::time::Instant::now();

    for byte in line.as_bytes() {
        events.extend(parse(&mut parser, std::slice::from_ref(byte)).unwrap());
    }

    assert_eq!(events.len(), 1);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn event_parser_fails_on_an_event_that_is_not_utf8_json() {
    for body in [&b"data: {oops\n\n"[..], b"data: \xff\n\n"] {
        let result = parse(&mut EventParser::default(), body);

        assert!(
            matches!(result, Err(BoxliteError::Internal(_))),
            "{result:?}"
        );
    }
}

/// The events one chunk completes, or the error that ends the stream.
fn parse(parser: &mut EventParser, chunk: &[u8]) -> BoxliteResult<Vec<Value>> {
    let mut events = Vec::new();
    parser.push(chunk, &mut events).map(|()| events)
}

/// The marker that closes the busy period before the one a test scripts.
fn earlier_idle() -> Value {
    json!({ "id": "msg_idle0", "type": "idle", "outcome": "succeeded" })
}

#[tokio::test]
async fn state_of_a_session_whose_last_run_ended_is_ready() {
    let page = history(vec![
        idle("succeeded"),
        assistant("msg_2", "pong", Some("stop")),
        user("msg_1", 10.0),
    ]);
    let (session, requests) = scripted_session(vec![empty(), page]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.id, "ses_test");
    assert_eq!(state.status, AgentStatus::Ready);
    assert_eq!(state.active_turn_id, None);
    assert!(state.queued_turn_ids.is_empty() && state.requests.is_empty());
    assert_eq!(state.cursor, None);
    // The newest message is the idle marker, so nothing older is read.
    assert_eq!(
        request_lines(&requests),
        [
            "GET /api/session/ses_test/inbox HTTP/1.1",
            "GET /api/session/ses_test/message?order=desc&limit=50 HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn state_names_the_running_input_and_reads_what_blocks_it() {
    let page = history(vec![
        assistant("msg_2", "tick", None),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let permission = json!({
        "id": "per_1", "sessionID": "ses_test", "action": "edit",
        "resources": ["a.txt"], "source": { "messageID": "msg_2" },
    });
    let (session, requests) = scripted_session(vec![
        empty(),
        page,
        ok(json!({ "data": [permission] })),
        empty(),
    ]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.status, AgentStatus::Busy);
    assert_eq!(state.active_turn_id.as_deref(), Some("msg_1"));
    assert_eq!(state.requests.len(), 1);
    assert_eq!(
        (
            state.requests[0].id.as_str(),
            state.requests[0].turn_id.as_str()
        ),
        ("per_1", "msg_1")
    );
    assert_eq!(
        request_lines(&requests)[2..],
        [
            "GET /api/permission/request HTTP/1.1",
            "GET /api/form HTTP/1.1"
        ]
    );
}

#[tokio::test]
async fn queued_inputs_drained_in_one_busy_period_leave_the_newest_one_active() {
    let page = history(vec![
        assistant("msg_4", "second", None),
        user("msg_3", 30.0),
        assistant("msg_2", "first", Some("stop")),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let (session, _) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.active_turn_id.as_deref(), Some("msg_3"));
}

#[tokio::test]
async fn a_steered_input_leaves_the_turn_it_joined_active() {
    let page = history(vec![
        assistant("msg_4", "adjusted", None),
        user("msg_3", 30.0),
        assistant("msg_2", "working", Some("tool-calls")),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let (session, _) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.active_turn_id.as_deref(), Some("msg_1"));
}

#[tokio::test]
async fn a_request_raised_after_a_steered_input_is_listed() {
    let page = history(vec![
        assistant("msg_4", "adjusted", None),
        user("msg_3", 30.0),
        assistant("msg_2", "working", Some("tool-calls")),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let permissions = ok(json!({ "data": [{
        "id": "per_2", "sessionID": "ses_test", "action": "edit",
        "resources": ["a.txt"], "source": { "messageID": "msg_4" },
    }] }));
    let (session, requests) = scripted_session(vec![empty(), page, permissions, empty()]);

    let state = session.get_state().await.unwrap();

    // The step after the steer belongs to the steered input, as in get_turn.
    assert_eq!(state.active_turn_id.as_deref(), Some("msg_1"));
    let listed: Vec<_> = state
        .requests
        .iter()
        .map(|request| (request.id.as_str(), request.turn_id.as_str()))
        .collect();
    assert_eq!(listed, [("per_2", "msg_3")]);
    // Both inputs are still running; the request lists are read once for both.
    assert_eq!(request_lines(&requests).len(), 4);
}

#[tokio::test]
async fn an_oversized_page_cannot_multiply_the_reads() {
    // A server in the Box controls this response; only the page size asked for counts.
    let inputs = (0..120)
        .map(|index| user(&format!("msg_u{index}"), 1000.0 - f64::from(index)))
        .collect();
    let page = ok(json!({ "data": Value::Array(inputs) }));
    let (session, requests) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.active_turn_id.as_deref(), Some("msg_u49"));
    assert_eq!(request_lines(&requests).len(), 4);
}

#[tokio::test]
async fn many_requests_and_running_inputs_are_matched_in_linear_time() {
    // 1,000 running inputs, newest first, one created each millisecond.
    let pages = (0..HISTORY_MAX_PAGES).map(|page| {
        let inputs: Vec<Value> = (page * HISTORY_PAGE..(page + 1) * HISTORY_PAGE)
            .map(|index| user(&format!("msg_u{index}"), 2000.0 - index as f64))
            .collect();
        ok(json!({ "data": inputs, "cursor": { "next": format!("cGFnZQ{page}") } }))
    });
    // Requests that block no input, then one from a child of `msg_u500`.
    let mut permissions: Vec<Value> = (0..100_000)
        .map(|index| json!({ "id": format!("per_{index}"), "sessionID": "ses_test", "source": { "messageID": "msg_x" } }))
        .collect();
    permissions.push(json!({ "id": "per_child", "sessionID": "ses_child" }));
    let child = json!({ "id": "ses_child", "parentID": "ses_test", "time": { "created": 1500.5 } });
    let mut responses = vec![empty()];
    responses.extend(pages);
    responses.extend([
        ok(json!({ "data": permissions })),
        empty(),
        ok(json!({ "data": child })),
    ]);
    let (session, _) = scripted_session(responses);

    let started = std::time::Instant::now();
    let state = session.get_state().await.unwrap();

    let requests = state.requests.iter();
    let listed: Vec<_> = requests
        .map(|r| (r.id.as_str(), r.turn_id.as_str()))
        .collect();
    assert_eq!(listed, [("per_child", "msg_u500")]);
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 10, "{elapsed:?}");
}

#[tokio::test]
async fn a_long_input_id_is_not_copied_into_every_request() {
    let page = history(vec![
        assistant("msg_2", "tick", None),
        user(&format!("msg_{}", "x".repeat(1 << 20)), 10.0),
        earlier_idle(),
    ]);
    let permissions: Vec<Value> = (0..500)
        .map(|index| json!({ "id": format!("per_{index}"), "sessionID": "ses_test", "source": { "messageID": "msg_2" } }))
        .collect();
    let permissions = ok(json!({ "data": permissions }));
    let (session, _) = scripted_session(vec![empty(), page, permissions, empty()]);

    let state = session.get_state().await.unwrap();

    let copied: usize = state.requests.iter().map(|r| r.turn_id.len()).sum();
    assert!(copied <= 500 * MAX_NATIVE_ID_BYTES, "{copied} bytes");
    assert_eq!(state.active_turn_id, None);
}

#[tokio::test]
async fn pending_requests_cannot_name_unbounded_subagent_sessions() {
    // The server in the Box names these sessions; each distinct one costs a lookup.
    let page = history(vec![
        assistant("msg_2", "tick", None),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let named = MAX_FOLLOWED_SUBAGENTS + 1;
    let permissions: Vec<Value> = (0..named)
        .map(|index| {
            json!({ "id": format!("per_{index}"), "sessionID": format!("ses_c{index}"),
                    "action": "read", "resources": [], "source": { "messageID": "msg_x" } })
        })
        .collect();
    let orphan = |index| ok(json!({ "data": { "id": format!("ses_c{index}") } }));
    let mut responses = vec![empty(), page, ok(json!({ "data": permissions })), empty()];
    responses.extend((0..MAX_FOLLOWED_SUBAGENTS).map(orphan));
    let (session, requests) = scripted_session(responses);

    let error = session.get_state().await.err().unwrap();

    assert!(
        matches!(&error, BoxliteError::ResourceExhausted(message) if message.contains("subagent sessions")),
        "{error}"
    );
    assert_eq!(request_lines(&requests).len(), 4 + MAX_FOLLOWED_SUBAGENTS);
}

#[tokio::test]
async fn a_subagent_parent_cycle_is_looked_up_once_and_blocks_no_input() {
    // The server in the Box writes these parents; `ses_b` also carries one no ID can be.
    let page = history(vec![
        assistant("msg_2", "tick", None),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let from = |id: &str, session: &str| {
        json!({ "id": id, "sessionID": session, "action": "read", "resources": [],
                "source": { "messageID": "msg_x" } })
    };
    let permissions =
        json!({ "data": [from("per_1", "ses_a"), from("per_2", "ses_b"), from("per_3", "ses_c")] });
    let (session, requests) = scripted_session(vec![
        empty(),
        page,
        ok(permissions),
        empty(),
        ok(json!({ "data": { "id": "ses_a", "parentID": "ses_b" } })),
        ok(json!({ "data": { "id": "ses_b", "parentID": "ses_a" } })),
        ok(json!({ "data": { "id": "ses_c", "parentID": "x".repeat(MAX_NATIVE_ID_BYTES + 1) } })),
    ]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.status, AgentStatus::Busy);
    assert!(state.requests.is_empty(), "{:?}", state.requests);
    assert_eq!(request_lines(&requests).len(), 7);
}

#[tokio::test]
async fn an_input_delivered_between_the_two_reads_is_not_also_queued() {
    let inbox = ok(json!({ "data": [{ "id": "msg_1", "type": "user", "delivery": "queue" }] }));
    let page = history(vec![
        assistant("msg_2", "tick", None),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let (session, _) = scripted_session(vec![inbox, page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.active_turn_id.as_deref(), Some("msg_1"));
    assert!(state.queued_turn_ids.is_empty());
}

#[tokio::test]
async fn an_input_that_finished_between_the_two_reads_is_not_queued() {
    let inbox = ok(json!({ "data": [{ "id": "msg_1", "type": "user", "delivery": "queue" }] }));
    let finished = || {
        history(vec![
            idle("succeeded"),
            assistant("msg_2", "done", Some("stop")),
            user("msg_1", 10.0),
        ])
    };
    let (session, _) = scripted_session(vec![inbox, finished(), empty(), finished()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.status, AgentStatus::Ready);
    assert!(state.queued_turn_ids.is_empty());
}

#[tokio::test]
async fn a_huge_inbox_is_compared_in_linear_time() {
    let inputs: Vec<Value> = (0..100_000)
        .map(|n| json!({ "id": format!("msg_{n}"), "type": "user" }))
        .collect();
    let inbox = ok(json!({ "data": inputs }));
    let page = history(vec![idle("succeeded")]);
    let (session, _) = scripted_session(vec![inbox.clone(), page, inbox]);

    let started = std::time::Instant::now();
    let state = session.get_state().await.unwrap();

    assert_eq!(state.queued_turn_ids.len(), 100_000);
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 10, "{elapsed:?}");
}

#[tokio::test]
async fn a_cut_off_input_is_not_the_active_turn() {
    let page = history(vec![
        assistant("msg_4", "again", None),
        user("msg_3", 30.0),
        assistant("msg_2", "cut", None),
        user("msg_1", 10.0),
        earlier_idle(),
    ]);
    let (session, _) = scripted_session(vec![empty(), page, empty(), empty()]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.active_turn_id.as_deref(), Some("msg_3"));
}

#[tokio::test]
async fn inputs_still_in_the_inbox_are_queued_turns() {
    let inbox = ok(json!({ "data": [
        { "id": "msg_8", "type": "user", "delivery": "queue" },
        { "id": "msg_syn", "type": "synthetic" },
        { "id": "../msg_7", "type": "user", "delivery": "queue" },
        { "id": "msg_9", "type": "user", "delivery": "queue" },
    ] }));
    let page = history(vec![idle("succeeded"), user("msg_1", 10.0)]);
    let (session, _) = scripted_session(vec![inbox.clone(), page, inbox]);

    let state = session.get_state().await.unwrap();

    assert_eq!(state.status, AgentStatus::Busy);
    assert_eq!(state.queued_turn_ids, ["msg_8", "msg_9"]);
    assert_eq!(state.active_turn_id, None);
}

#[tokio::test]
async fn state_reads_at_most_1000_messages_without_an_idle_marker() {
    let pages = (0..HISTORY_MAX_PAGES).map(|page| {
        ok(
            json!({ "data": [assistant(&format!("msg_old{page}"), "x", Some("stop"))],
                   "cursor": { "next": format!("cGFnZQ{page}") } }),
        )
    });
    let (session, requests) = scripted_session(std::iter::once(empty()).chain(pages).collect());

    let state = session.get_state().await.unwrap();

    assert_eq!(state.status, AgentStatus::Ready);
    assert_eq!(request_lines(&requests).len(), 1 + HISTORY_MAX_PAGES);
}

#[tokio::test]
async fn a_failed_state_read_reports_the_native_error() {
    let (session, _) = scripted_session(vec![respond(
        "500 Internal Server Error",
        json!({ "_tag": "UnknownError", "message": "boom" }),
    )]);

    let error = session.get_state().await.err().unwrap();

    assert!(error.to_string().contains("boom"), "{error}");
}

#[test]
fn get_state_is_advertised_and_the_cached_getter_is_not() {
    let operations = capabilities().operations;
    assert!(operations.iter().any(|name| name == "agent.get_state"));
    assert!(operations.iter().any(|name| name == "agent.models"));
    assert!(!operations.iter().any(|name| name == "agent.state"));
}
