//! State, items and thread list over the scripted app-server.
use super::*;
use crate::agents::items::{MAX_ITEM_BYTES, MAX_PAGE_BYTES};

/// Answer each expected request in order. `Err` replies with a JSON-RPC error.
pub(super) async fn serve(
    mut socket: Socket,
    script: Vec<(&str, Result<Value, &str>)>,
) -> Vec<Value> {
    let mut params = Vec::new();
    answer(&mut socket, script, &mut params).await;
    params
}

pub(super) async fn answer(
    socket: &mut Socket,
    script: Vec<(&str, Result<Value, &str>)>,
    params: &mut Vec<Value>,
) {
    for (method, reply) in script {
        let request = receive(socket, method).await;
        params.push(request["params"].clone());
        let id = &request["id"];
        let reply = match reply {
            Ok(result) => json!({"id":id,"result":result}),
            Err(message) => json!({"id":id,"error":{"code":-32600,"message":message}}),
        };
        write(socket, reply).await;
    }
}

pub(super) fn thread(status: &str) -> Result<Value, &'static str> {
    Ok(json!({"thread":{"id":THREAD,"status":{"type":status,"activeFlags":[]}}}))
}

fn turns(id: &str, status: &str) -> Result<Value, &'static str> {
    Ok(json!({"data":[{"id":id,"status":status,"items":[]}],"nextCursor":null}))
}

fn entry(turn: &str, item: Value) -> Value {
    json!({"turnId":turn,"item":item,"startedAtMs":null,"completedAtMs":null})
}

fn page(entries: Vec<Value>, next: Option<&str>) -> Result<Value, &'static str> {
    Ok(json!({"data":entries,"nextCursor":next}))
}

fn command(id: &str, status: &str) -> Value {
    json!({"type":"commandExecution","id":id,"command":"cargo test","cwd":"/work","status":status,
           "commandActions":[{"type":"unknown","command":"cargo test"}],
           "aggregatedOutput":"ok","processId":"secret-pid"})
}

async fn state_of(script: Vec<(&str, Result<Value, &str>)>) -> (AgentState, Vec<Value>) {
    let (client, socket) = pair().await;
    let agent = session_for_lookup(client);
    let (state, params) = tokio::join!(agent.get_state(), serve(socket, script));
    (state.unwrap(), params)
}

/// Read items from a scripted server. After the script the thread is idle and
/// lists no turns, for tests that look at items only.
async fn items_of(
    script: Vec<(&str, Result<Value, &str>)>,
    options: AgentPageOptions,
) -> (BoxliteResult<AgentItemPage>, Vec<Value>) {
    let (client, mut socket) = pair().await;
    let agent = session_for_lookup(client);
    let mut params = Vec::new();
    let server = async {
        answer(&mut socket, script, &mut params).await;
        loop {
            let request = receive_any(&mut socket).await;
            write(&mut socket, idle_reply(&request)).await;
        }
    };
    let result = tokio::select! {
        result = agent.items(options) => result,
        () = server => unreachable!(),
    };
    (result, params)
}

/// What an idle thread without turns answers to the reads that settle turns.
fn idle_reply(request: &Value) -> Value {
    let result = match request["method"].as_str().unwrap() {
        "thread/read" => thread("idle"),
        "thread/turns/list" => page(vec![], None),
        method => panic!("unexpected {method}"),
    };
    json!({"id":request["id"],"result":result.unwrap()})
}

/// The turns of a page with their status and error.
fn turns_of(page: &AgentItemPage) -> Vec<(&str, AgentTurnStatus, Option<&str>)> {
    let turns = page.turns.iter();
    turns
        .map(|turn| (turn.id.as_str(), turn.status, turn.error.as_deref()))
        .collect()
}

#[tokio::test]
async fn state_names_the_running_turn_with_two_bounded_reads() {
    for native in ["inProgress", "interrupted"] {
        let (state, params) = state_of(vec![
            ("thread/read", thread("active")),
            ("thread/turns/list", turns("u", native)),
        ])
        .await;
        assert_eq!(state.id, AGENT);
        assert_eq!(state.status, AgentStatus::Busy);
        assert_eq!(state.active_turn_id.as_deref(), Some("u"), "{native}");
        assert_eq!(params[0]["includeTurns"], false);
        assert_eq!(params[1]["limit"], 1);
        assert_eq!(params[1]["itemsView"], "notLoaded");
    }
    // The previous turn is not the active one while the next is not listed yet.
    let (state, _) = state_of(vec![
        ("thread/read", thread("active")),
        ("thread/turns/list", turns("old", "completed")),
    ])
    .await;
    assert_eq!(state.active_turn_id, None);
}

#[tokio::test]
async fn an_idle_thread_needs_one_read() {
    for (native, expected) in [
        ("idle", AgentStatus::Ready),
        ("notLoaded", AgentStatus::Ready),
        ("systemError", AgentStatus::Unknown),
    ] {
        let (state, _) = state_of(vec![("thread/read", thread(native))]).await;
        assert_eq!(state.status, expected, "{native}");
        assert_eq!(state.active_turn_id, None);
    }
}

#[tokio::test]
async fn state_never_reads_the_whole_thread_when_turns_cannot_be_paged() {
    let (state, params) = state_of(vec![
        ("thread/read", thread("active")),
        ("thread/turns/list", Err("Bearer secret: legacy thread")),
    ])
    .await;
    assert_eq!(state.status, AgentStatus::Busy);
    assert_eq!(state.active_turn_id, None);
    assert_eq!(params.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_slow_state_read_leaves_the_connection_and_its_events_open() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let mut events = agent.events(Default::default()).await.unwrap();
    let error = tokio::select! {
        result = agent.get_state() => result.unwrap_err(),
        _ = async {
            receive(&mut socket, "thread/read").await;
            std::future::pending::<()>().await
        } => unreachable!(),
    };
    assert!(error.to_string().contains("timed out"), "{error}");
    write(
        &mut socket,
        json!({"method":"turn/started","params":{"threadId":THREAD,"turn":{"id":"u","status":"inProgress"}}}),
    )
    .await;
    assert_eq!(events.next().await.unwrap().unwrap().kind, "turn/started");
}

#[tokio::test]
async fn items_map_only_documented_fields_newest_first() {
    let entries = vec![
        entry(
            "t",
            json!({"type":"agentMessage","id":"m","text":"done","phase":"final_answer","memoryCitation":"private"}),
        ),
        entry("t", json!({"type":"sleep","id":"z","durationMs":5})),
        entry(
            "t",
            json!({"type":"mcpToolCall","id":"mcp","server":"gh","tool":"search","status":"failed",
            "arguments":{"q":"x"},"error":{"message":"Bearer secret"},"appContext":{"k":"private"}}),
        ),
        entry(
            "t",
            json!({"type":"fileChange","id":"f","status":"completed","changes":[
            {"path":"a.rs","kind":{"type":"update","move_path":"b.rs"},"diff":"@@ -1 +1 @@"},
            {"path":"c.rs","kind":{"type":"add"},"diff":"+x"}]}),
        ),
        entry("t", command("c", "completed")),
        entry(
            "t",
            json!({"type":"reasoning","id":"r","summary":["plan","act"],"content":["raw"]}),
        ),
        entry(
            "t",
            json!({"type":"userMessage","id":"u","clientId":"private","content":[{"type":"text","text":"go"}]}),
        ),
    ];
    let (result, params) = items_of(
        vec![("thread/items/list", page(entries, None))],
        Default::default(),
    )
    .await;
    let result = result.unwrap();
    assert_eq!(params[0]["sortDirection"], "desc");
    let ids: Vec<_> = result.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["m", "mcp", "f", "c", "r", "u"]);
    assert!(
        result
            .items
            .iter()
            .all(|item| item.turn_id.as_deref() == Some("t"))
    );

    let wire = records::items(&result);
    for private in ["private", "secret", "secret-pid", "raw", "sleep"] {
        assert!(!wire.to_string().contains(private), "{private} leaked");
    }
    let mcp = &wire["items"][1];
    assert_eq!(mcp["tool"]["name"], "gh.search");
    assert_eq!(mcp["status"], "failed");
    assert_eq!(mcp["error"]["message"], "Codex call failed");
    assert_eq!(
        wire["items"][2]["tool"]["changes"][0],
        json!({"kind":"move","path":"b.rs","old_path":"a.rs","patch":"@@ -1 +1 @@"})
    );
    let shell = &wire["items"][3];
    assert_eq!(shell["type"], "tool_call");
    assert_eq!(shell["tool"]["kind"], "execute");
    assert_eq!(shell["tool"]["output"], "ok");
    assert_eq!(wire["items"][4]["text"], "plan\n\nact");
    assert_eq!(wire["items"][5]["text"], "go");
}

#[tokio::test]
async fn every_codex_tool_reads_as_its_kind_status_and_fields() {
    let shell = |id: &str, status: &str, actions: &[&str]| {
        let mut item = command(id, status);
        let actions = actions
            .iter()
            .map(|kind| json!({"type":kind,"command":"x"}));
        item["commandActions"] = actions.collect();
        item
    };
    let natives = vec![
        shell("read", "completed", &["read", "read"]),
        shell("search", "completed", &["search", "listFiles"]),
        shell("mixed", "declined", &["read", "search"]),
        json!({"type":"fileChange","id":"rm","status":"completed","changes":[
            {"path":"a.rs","kind":{"type":"delete"},"diff":"-x"}]}),
        json!({"type":"dynamicToolCall","id":"dynamic","tool":"lookup","status":"completed",
            "arguments":{"k":1},"contentItems":[
                {"type":"inputText","text":"found"},
                {"type":"inputImage","imageUrl":"data:private"}]}),
        json!({"type":"collabAgentToolCall","id":"collab","tool":"spawnAgent",
            "status":"interrupted","prompt":"review","senderThreadId":"private",
            "receiverThreadIds":["private"],"agentsStates":{}}),
        json!({"type":"webSearch","id":"web","query":"rust"}),
        json!({"type":"imageView","id":"image","path":"/work/a.png"}),
        json!({"type":"reasoning","id":"raw","summary":[],"content":["because"]}),
        json!({"type":"contextCompaction","id":"compact"}),
    ];
    let entries = natives.into_iter().map(|item| entry("t", item)).collect();
    let (result, _) = items_of(
        vec![("thread/items/list", page(entries, None))],
        Default::default(),
    )
    .await;
    let wire = records::items(&result.unwrap());
    assert!(!wire.to_string().contains("private"), "{wire}");

    let calls: Vec<_> = wire["items"].as_array().unwrap()[..8]
        .iter()
        .map(|item| {
            let field = |value: &Value| value.as_str().unwrap().to_owned();
            let tool = &item["tool"];
            [
                field(&item["id"]),
                field(&tool["name"]),
                field(&tool["kind"]),
                field(&item["status"]),
            ]
        })
        .collect();
    assert_eq!(
        calls,
        [
            ["read", "shell", "read", "completed"],
            ["search", "shell", "search", "completed"],
            ["mixed", "shell", "execute", "failed"],
            ["rm", "apply_patch", "delete", "completed"],
            ["dynamic", "lookup", "other", "completed"],
            ["collab", "spawnAgent", "think", "failed"],
            ["web", "web_search", "fetch", "completed"],
            ["image", "view_image", "read", "completed"],
        ]
    );
    let item = |index: usize| &wire["items"][index];
    assert_eq!(item(2)["error"]["message"], "Codex declined this call");
    assert_eq!(item(3)["tool"]["changes"][0]["kind"], "delete");
    assert_eq!(item(4)["tool"]["input"], json!({"k":1}));
    assert_eq!(item(4)["tool"]["output"], "found");
    assert_eq!(item(5)["error"]["message"], "Codex call interrupted");
    assert_eq!(item(5)["tool"]["input"], json!({"prompt":"review"}));
    assert_eq!(item(6)["tool"]["title"], "rust");
    assert_eq!(item(7)["tool"]["title"], "/work/a.png");
    assert_eq!(item(8)["text"], "because");
    assert_eq!(item(9)["type"], "compaction");
}

#[tokio::test]
async fn a_running_call_stays_open_and_a_cut_off_one_fails() {
    let running = || page(vec![entry("live", command("c", "inProgress"))], None);
    let (result, _) = items_of(
        vec![
            ("thread/items/list", running()),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns("live", "inProgress")),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns("live", "inProgress")),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap().items[0].status, AgentItemStatus::InProgress);

    // Items shorten a long turn ID; it still names the running turn.
    let long = "t".repeat(2000);
    let entries = vec![entry(&long, command("c", "inProgress"))];
    let (result, _) = items_of(
        vec![
            ("thread/items/list", page(entries, None)),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns(&long, "inProgress")),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns(&long, "inProgress")),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap().items[0].status, AgentItemStatus::InProgress);

    // Idle: the page is read again before anything is called cut off.
    let (result, _) = items_of(
        vec![
            ("thread/items/list", running()),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns("live", "inProgress")),
            ("thread/read", thread("idle")),
            ("thread/items/list", running()),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap().items[0].status, AgentItemStatus::Failed);

    // It finished between the two reads.
    let (result, _) = items_of(
        vec![
            ("thread/items/list", running()),
            ("thread/read", thread("active")),
            ("thread/turns/list", turns("live", "inProgress")),
            ("thread/read", thread("idle")),
            (
                "thread/items/list",
                page(vec![entry("live", command("c", "completed"))], None),
            ),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap().items[0].status, AgentItemStatus::Completed);

    // A busy thread whose turn is unknown proves nothing about this one.
    let (result, _) = items_of(
        vec![
            ("thread/items/list", running()),
            ("thread/read", thread("active")),
            ("thread/turns/list", Err("legacy")),
            ("thread/read", thread("active")),
            ("thread/turns/list", Err("legacy")),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(result.unwrap().items[0].status, AgentItemStatus::InProgress);
}

fn said(turn: &str) -> Value {
    entry(
        turn,
        json!({"type":"agentMessage","id":format!("m-{turn}"),"text":"x"}),
    )
}

fn turn_page(turns: &[(&str, &str)], next: Option<&str>) -> Result<Value, &'static str> {
    let turn = |(id, status): &(&str, &str)| {
        json!({"id":id,"status":status,"items":[],"error":{
            "message":"Bearer secret","codexErrorInfo":"usageLimitExceeded"}})
    };
    page(turns.iter().map(turn).collect(), next)
}

#[tokio::test]
async fn a_page_tells_how_each_of_its_turns_ended() {
    use AgentTurnStatus::{Cancelled, Completed, Failed, Running, Unknown};
    // The newest turn can look interrupted before the first model response.
    for (status, native, expected) in [
        ("active", "interrupted", Running),
        ("active", "inProgress", Running),
        ("active", "completed", Completed),
        ("idle", "interrupted", Cancelled),
        ("idle", "inProgress", Unknown),
    ] {
        let entries = ["t5", "t4", "t3", "t2"].map(said).to_vec();
        let (result, params) = items_of(
            vec![
                ("thread/items/list", page(entries, None)),
                ("thread/read", thread(status)),
                (
                    "thread/turns/list",
                    turn_page(&[("t5", native), ("t4", "interrupted")], Some("next")),
                ),
                (
                    "thread/turns/list",
                    turn_page(&[("t3", "failed"), ("t2", "completed")], Some("more")),
                ),
            ],
            Default::default(),
        )
        .await;
        assert_eq!(
            turns_of(&result.unwrap()),
            [
                ("t5", expected, None),
                ("t4", Cancelled, None),
                ("t3", Failed, Some("Codex provider quota exhausted")),
                ("t2", Completed, None),
            ],
            "{status} {native}"
        );
        assert_eq!(params[2]["itemsView"], "notLoaded");
        assert_eq!(params[3]["cursor"], "next");
    }
}

#[tokio::test]
async fn a_later_page_leaves_out_the_turn_listed_before() {
    let record = |turn: &str, id: &str| entry(turn, json!({"type":"plan","id":id,"text":"x"}));
    let entries = [record("t2", "d"), record("t2", "c"), record("t1", "b")];
    let all = || turn_page(&[("t2", "completed"), ("t1", "completed")], None);
    let mut listed = Vec::new();
    let mut page_token = None;
    loop {
        let options = AgentPageOptions {
            page_size: Some(1),
            page_token,
        };
        // Each read finds the record its token names, then the next one.
        let native = |index: usize| {
            let next = (index + 1 < entries.len()).then(|| (index + 1).to_string());
            page(vec![entries[index].clone()], next.as_deref())
        };
        let at = options.position().unwrap();
        let start = at
            .as_ref()
            .and_then(|at| at.cursor.as_deref()?.parse().ok());
        let start: usize = start.unwrap_or(0);
        let end = (start + 1 + usize::from(at.is_some())).min(entries.len());
        let mut script: Vec<_> = (start..end)
            .map(|index| ("thread/items/list", native(index)))
            .collect();
        script.push(("thread/read", thread("idle")));
        script.push(("thread/turns/list", all()));
        let page = items_of(script, options).await.0.unwrap();
        listed.push(
            page.turns
                .into_iter()
                .map(|turn| turn.id)
                .collect::<Vec<_>>(),
        );
        page_token = page.next_page_token;
        if page_token.is_none() {
            break;
        }
    }
    assert_eq!(listed, [vec!["t2"], vec![], vec!["t1"]]);
}

#[tokio::test]
async fn a_turn_that_is_not_found_stays_unknown() {
    // Codex cannot page this thread's turns.
    let (result, _) = items_of(
        vec![
            ("thread/items/list", page(vec![said("t")], None)),
            ("thread/read", thread("idle")),
            ("thread/turns/list", Err("Bearer secret: legacy thread")),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(
        turns_of(&result.unwrap()),
        [("t", AgentTurnStatus::Unknown, None)]
    );

    // The turn lies behind the 1,000 newest ones.
    let newer: Vec<_> = (0..50).map(|n| format!("n{n}")).collect();
    let newer: Vec<_> = newer.iter().map(|id| (id.as_str(), "completed")).collect();
    let mut script = vec![
        ("thread/items/list", page(vec![said("t")], None)),
        ("thread/read", thread("idle")),
    ];
    script.extend((0..20).map(|_| ("thread/turns/list", turn_page(&newer, Some("next")))));
    let (result, params) = items_of(script, Default::default()).await;
    assert_eq!(
        turns_of(&result.unwrap()),
        [("t", AgentTurnStatus::Unknown, None)]
    );
    assert_eq!(params.len(), 22);
}

#[tokio::test]
async fn a_thread_read_whole_tells_how_its_turns_ended() {
    use AgentTurnStatus::{Cancelled, Failed, Running};
    let turn = |id: &str, status: &str| {
        json!({"id":id,"status":status,"error":{"message":"Bearer secret"},
               "items":[{"type":"agentMessage","id":id,"text":"x"}]})
    };
    let turns = [
        turn("t1", "failed"),
        turn("t2", "interrupted"),
        turn("t3", "interrupted"),
    ];
    let whole = json!({"thread":{"id":THREAD,"status":{"type":"active"},"turns":turns}});
    let (result, _) = items_of(
        vec![
            ("thread/items/list", Err("legacy thread")),
            ("thread/read", Ok(whole)),
        ],
        Default::default(),
    )
    .await;
    assert_eq!(
        turns_of(&result.unwrap()),
        [
            ("t3", Running, None),
            ("t2", Cancelled, None),
            ("t1", Failed, Some("Codex turn failed")),
        ]
    );
}

#[tokio::test]
async fn native_pages_continue_from_the_page_token() {
    let message = |id: &str| entry("t", json!({"type":"agentMessage","id":id,"text":"x"}));
    let options = |page_token| AgentPageOptions {
        page_size: Some(2),
        page_token,
    };
    let newest = vec![message("d"), message("c")];
    let (first, _) = items_of(
        vec![("thread/items/list", page(newest.clone(), Some("next")))],
        options(None),
    )
    .await;
    let first = first.unwrap();
    assert!(first.next_page_token.is_some());

    let (second, params) = items_of(
        vec![
            ("thread/items/list", page(newest, Some("next"))),
            (
                "thread/items/list",
                page(vec![message("b"), message("a")], None),
            ),
        ],
        options(first.next_page_token),
    )
    .await;
    let second = second.unwrap();
    let ids: Vec<_> = second.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["b", "a"]);
    assert_eq!(second.next_page_token, None);
    assert_eq!(params[1]["cursor"], "next");
}

#[tokio::test]
async fn a_thread_codex_cannot_page_is_read_whole() {
    let whole = json!({"thread":{"id":THREAD,"status":{"type":"idle"},"turns":[
        {"id":"t1","status":"completed","items":[
            {"type":"userMessage","id":"item-1","content":[{"type":"text","text":"a"}]},
            {"type":"agentMessage","id":"item-2","text":"b"}]},
        {"id":"t2","status":"completed","items":[{"type":"agentMessage","id":"item-3","text":"c"}]}]}});
    let script = || {
        vec![
            ("thread/items/list", Err("legacy thread")),
            ("thread/read", Ok(whole.clone())),
        ]
    };
    let mut ids = Vec::new();
    let mut page_token = None;
    loop {
        let options = AgentPageOptions {
            page_size: Some(2),
            page_token,
        };
        let page = items_of(script(), options).await.0.unwrap();
        ids.extend(page.items.into_iter().map(|item| item.id));
        page_token = page.next_page_token;
        if page_token.is_none() {
            break;
        }
    }
    assert_eq!(ids, ["item-3", "item-2", "item-1"]);

    // A thread before its first message has no turns.
    let empty = json!({"thread":{"id":THREAD,"status":{"type":"idle"},"turns":[]}});
    let (page, _) = items_of(
        vec![
            ("thread/items/list", Err("not materialized")),
            ("thread/read", Ok(empty)),
        ],
        Default::default(),
    )
    .await;
    assert!(page.unwrap().items.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_slow_whole_thread_read_leaves_the_connection_and_its_events_open() {
    let (client, mut socket) = pair().await;
    let agent = session(client);
    let mut events = agent.events(Default::default()).await.unwrap();
    let error = tokio::select! {
        result = agent.items(Default::default()) => result.unwrap_err(),
        _ = async {
            let request = receive(&mut socket, "thread/items/list").await;
            let refusal = json!({"code":-32600,"message":"legacy"});
            write(&mut socket, json!({"id":request["id"],"error":refusal})).await;
            receive(&mut socket, "thread/read").await;
            std::future::pending::<()>().await
        } => unreachable!(),
    };
    assert!(error.to_string().contains("timed out"), "{error}");
    let turn = json!({"id":"u","status":"inProgress"});
    let started = json!({"method":"turn/started","params":{"threadId":THREAD,"turn":turn}});
    write(&mut socket, started).await;
    assert_eq!(events.next().await.unwrap().unwrap().kind, "turn/started");
}

#[tokio::test]
async fn a_page_token_continues_with_a_smaller_page_size() {
    // Codex answers with as many entries as each request asks for.
    let read = |options: AgentPageOptions| async move {
        let (client, mut socket) = pair().await;
        let agent = session_for_lookup(client);
        let server = async {
            loop {
                let request = receive_any(&mut socket).await;
                if request["method"] != "thread/items/list" {
                    write(&mut socket, idle_reply(&request)).await;
                    continue;
                }
                let params = &request["params"];
                let start: usize = params["cursor"].as_str().map_or(0, |c| c.parse().unwrap());
                let end = 40.min(start + params["limit"].as_u64().unwrap() as usize);
                let entries = (start..end)
                    .map(|n| entry("t", json!({"type":"plan","id":format!("i{n}"),"text":"x"})))
                    .collect();
                let next = (end < 40).then(|| end.to_string());
                let result = page(entries, next.as_deref()).unwrap();
                write(&mut socket, json!({"id":request["id"],"result":result})).await;
            }
        };
        tokio::select! {
            result = agent.items(options) => result,
            () = server => unreachable!(),
        }
    };
    let first = read(AgentPageOptions {
        page_size: Some(30),
        page_token: None,
    });
    let first = first.await.unwrap();
    let second = read(AgentPageOptions {
        page_size: Some(1),
        page_token: first.next_page_token,
    });
    assert_eq!(second.await.unwrap().items[0].id, "i30");
}

/// A smaller page keeps the reply under the frame limit, which ends the
/// connection that every reader of the Box shares.
#[tokio::test]
async fn a_small_page_asks_codex_for_few_records() {
    for (page_size, limit) in [(Some(1), 1), (Some(30), 30), (None, 50), (Some(100), 50)] {
        let options = AgentPageOptions {
            page_size,
            page_token: None,
        };
        let script = vec![("thread/items/list", page(vec![], None))];
        let (_, params) = items_of(script, options).await;
        assert_eq!(params[0]["limit"], limit, "{page_size:?}");
    }
}

#[tokio::test]
async fn a_read_without_items_stops_at_its_record_budget() {
    // Codex answers in full with records that carry no item, and never ends.
    let (client, mut socket) = pair().await;
    let agent = session_for_lookup(client);
    let mut limits = Vec::new();
    let server = async {
        loop {
            let request = receive(&mut socket, "thread/items/list").await;
            let limit = request["params"]["limit"].as_u64().unwrap();
            limits.push(limit);
            let entries = (0..limit)
                .map(|_| entry("t", json!({"type":"sleep","id":"z"})))
                .collect();
            let reply = json!({"id":request["id"],"result":page(entries, Some("next")).unwrap()});
            write(&mut socket, reply).await;
        }
    };
    let options = AgentPageOptions {
        page_size: Some(30),
        page_token: None,
    };
    let read = tokio::select! {
        result = agent.items(options) => result.unwrap(),
        () = server => unreachable!(),
    };
    assert!(read.items.is_empty() && read.next_page_token.is_some());
    assert_eq!(limits.iter().sum::<u64>(), 1000, "{limits:?}");
    assert_eq!(limits.last(), Some(&10));
}

#[tokio::test]
async fn state_and_items_shorten_a_long_turn_id_alike() {
    let long = "t".repeat(2000);
    let (client, socket) = pair().await;
    let agent = session_for_lookup(client);
    let script = vec![
        ("thread/read", thread("active")),
        ("thread/turns/list", turns(&long, "inProgress")),
    ];
    let (state, _) = tokio::join!(agent.get_state(), serve(socket, script));
    let entries = vec![entry(&long, command("c", "completed"))];
    let (items, _) = items_of(
        vec![("thread/items/list", page(entries, None))],
        Default::default(),
    )
    .await;
    let active = state.unwrap().active_turn_id;
    assert!(active.is_some());
    assert_eq!(active, items.unwrap().items[0].turn_id);
}

#[tokio::test]
async fn a_long_turn_id_is_not_processed_again_for_every_item() {
    let items: Vec<Value> = (0..2000)
        .map(|n| json!({"type":"sleep","id":n.to_string()}))
        .collect();
    let turn = json!({"id":"t".repeat(8 << 20),"items":items});
    let started = std::time::Instant::now();
    let (result, _) = items_of(
        vec![
            ("thread/items/list", Err("legacy")),
            (
                "thread/read",
                Ok(json!({"thread":{"status":{"type":"idle"},"turns":[turn]}})),
            ),
        ],
        Default::default(),
    )
    .await;
    assert!(result.unwrap().items.is_empty());
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 10, "{elapsed:?}");
}

#[tokio::test]
async fn a_native_page_longer_than_requested_is_refused() {
    for (page_size, count) in [(None, 51), (Some(1), 2)] {
        let entries = (0..count)
            .map(|n| entry("t", json!({"type":"plan","id":n.to_string(),"text":"x"})))
            .collect();
        let options = AgentPageOptions {
            page_size,
            page_token: None,
        };
        let script = vec![("thread/items/list", page(entries, None))];
        let (result, _) = items_of(script, options).await;
        assert!(result.is_err(), "{page_size:?}");
    }
}

#[tokio::test]
async fn huge_native_items_stay_within_the_page_bounds() {
    let changes: Vec<Value> = (0..200)
        .map(|n| json!({"path":format!("{n}.rs"),"kind":{"type":"update","move_path":null},"diff":"+".repeat(20_000)}))
        .collect();
    let entries = (0..6)
        .map(|n| entry("t", json!({"type":"fileChange","id":format!("f{n}"),"status":"completed","changes":changes})))
        .collect();
    let (result, _) = items_of(
        vec![("thread/items/list", page(entries, None))],
        Default::default(),
    )
    .await;
    let page = result.unwrap();
    assert!(page.next_page_token.is_some());
    assert!(page.items.iter().all(|item| item.truncated));
    let wire = records::items(&page);
    assert!(wire["items"][0].to_string().len() <= MAX_ITEM_BYTES);
    assert!(wire["items"].to_string().len() <= MAX_PAGE_BYTES);
}

#[tokio::test]
async fn the_list_holds_root_threads_of_every_source() {
    let (client, socket) = pair().await;
    let child = "01950123-4567-7890-aaaa-0123456789ac";
    let reply = json!({"nextCursor":"more","data":[
        {"id":THREAD,"parentThreadId":null,"name":null,"preview":"Fix the build","path":"/private"},
        {"id":child,"parentThreadId":THREAD,"name":"sub","preview":""},
        {"id":"not-a-uuid","parentThreadId":null,"name":"x","preview":""}]});
    let (page, params) = tokio::join!(
        crate::agents::codex::history::list_threads(&client, 10, Some("cursor")),
        serve(socket, vec![("thread/list", Ok(reply))])
    );
    let page = page.unwrap();
    assert_eq!(
        records::agents(&page),
        json!({"agents":[{"id":AGENT,"agent":"codex","title":"Fix the build"}],"next_page_token":"more"})
    );
    assert_eq!(params[0]["cursor"], "cursor");
    let sources = params[0]["sourceKinds"].as_array().unwrap();
    assert!(sources.contains(&json!("appServer")) && sources.contains(&json!("vscode")));
    assert!(
        !sources
            .iter()
            .any(|source| source.as_str().unwrap().starts_with("subAgent"))
    );
}

#[tokio::test(start_paused = true)]
async fn an_endless_item_read_ends_at_its_deadline() {
    // Each page takes 9 s, inside the bound of one request, and holds no item.
    let (client, mut socket) = pair().await;
    let agent = session_for_lookup(client);
    let server = async {
        loop {
            let request = receive(&mut socket, "thread/items/list").await;
            tokio::time::sleep(Duration::from_secs(9)).await;
            let entries = vec![entry("t", json!({"type":"sleep","id":"z"}))];
            let reply = json!({"id":request["id"],"result":page(entries, Some("next")).unwrap()});
            write(&mut socket, reply).await;
        }
    };
    let started = tokio::time::Instant::now();
    let error = tokio::select! {
        result = agent.items(Default::default()) => result.unwrap_err(),
        () = server => unreachable!(),
    };
    assert!(matches!(&error, BoxliteError::Network(_)), "{error}");
    assert_eq!(started.elapsed().as_secs(), 60);
}

#[tokio::test]
async fn a_list_token_codex_refuses_is_an_invalid_argument() {
    let (client, socket) = pair().await;
    let (page, _) = tokio::join!(
        crate::agents::codex::history::list_threads(&client, 10, Some("stale")),
        serve(
            socket,
            vec![("thread/list", Err("invalid cursor: Bearer secret"))]
        )
    );
    let error = page.unwrap_err();
    assert!(
        matches!(&error, BoxliteError::InvalidArgument(_)),
        "{error}"
    );
    assert!(!error.to_string().contains("secret"));

    // Any other refusal keeps its own meaning.
    let (client, socket) = pair().await;
    let (page, _) = tokio::join!(
        crate::agents::codex::history::list_threads(&client, 10, Some("next")),
        serve(socket, vec![("thread/list", Err("unauthorized"))])
    );
    let error = page.unwrap_err().to_string();
    assert!(error.contains("authentication failed"), "{error}");
}
