//! Items and the session list over the scripted OpenCode server.
use super::*;
use crate::agents::{
    AgentFileChangeKind, AgentItemKind, AgentItemStatus, AgentPlanStatus, AgentToolKind,
};

/// One history page, newest first, that is the oldest one.
fn last_page(newest_first: Vec<Value>) -> String {
    ok(json!({ "data": newest_first, "cursor": {} }))
}

/// A session whose newest page finds nothing waiting for delivery.
fn items_session(history: Vec<String>) -> (Session, Requests) {
    scripted_session([vec![inbox(vec![])], history].concat())
}

fn inbox(entries: Vec<Value>) -> String {
    ok(json!({ "data": entries }))
}

fn waiting(id: &str, text: &str) -> Value {
    json!({ "id": id, "type": "user", "delivery": "queue", "payload": { "text": text } })
}

/// The turns of a page with their status and error.
fn turns(page: &AgentItemPage) -> Vec<(&str, AgentTurnStatus, Option<&str>)> {
    let turns = page.turns.iter();
    turns
        .map(|turn| (turn.id.as_str(), turn.status, turn.error.as_deref()))
        .collect()
}

fn tool(id: &str, name: &str, state: Value) -> Value {
    json!({ "type": "tool", "id": id, "name": name, "state": state, "time": { "created": 1 } })
}

fn step(id: &str, finish: Option<&str>, content: Vec<Value>) -> Value {
    let mut message = assistant(id, "", finish);
    message["content"] = json!(content);
    message
}

fn running_call() -> Value {
    let state = json!({ "status": "running", "input": { "command": "make" }, "metadata": {} });
    step("msg_2", None, vec![tool("call", "shell", state)])
}

fn ids(page: &AgentItemPage) -> Vec<(&str, Option<&str>)> {
    let items = page.items.iter();
    items
        .map(|item| (item.id.as_str(), item.turn_id.as_deref()))
        .collect()
}

#[tokio::test]
async fn a_turn_reads_as_its_message_calls_and_answer() {
    let edit = json!({
        "status": "completed", "input": { "path": "a.rs" },
        "content": [{ "type": "text", "text": "Edited" }],
        "metadata": { "files": [{ "file": "a.rs", "patch": "@@", "status": "modified", "additions": 1, "deletions": 0 }] },
    });
    let todos = json!({
        "status": "completed", "content": [{ "type": "text", "text": "ok" }],
        "input": { "todos": [
            { "content": "one", "status": "in_progress" },
            { "content": "dropped", "status": "cancelled" },
        ] },
    });
    let failed = json!({
        "status": "error", "input": { "url": "http://x" },
        "error": { "type": "x", "message": "refused", "response": { "body": "provider secret" } },
    });
    let mut thinking = step(
        "msg_2",
        Some("tool-calls"),
        vec![
            json!({ "type": "reasoning", "text": "think" }),
            tool("c1", "edit", edit),
            tool("c2", "todowrite", todos),
            tool("c3", "webfetch", failed),
        ],
    );
    thinking["native"] = json!({ "key": "provider secret" });
    let (session, requests) = items_session(vec![last_page(vec![
        idle("succeeded"),
        assistant("msg_3", "done", Some("stop")),
        thinking,
        user("msg_1", 1.0),
    ])]);
    let page = session.read_items(&Default::default()).await.unwrap();

    let turn = Some("msg_1");
    assert_eq!(
        ids(&page),
        [
            ("msg_3:text:0", turn),
            ("msg_2:c3", turn),
            ("msg_2:c2", turn),
            ("msg_2:c1", turn),
            ("msg_2:reasoning:0", turn),
            ("msg_1", turn),
        ]
    );
    assert_eq!(page.next_page_token, None);
    assert_eq!(request_lines(&requests).len(), 2);
    let failed = &page.items[1];
    assert_eq!(failed.status, AgentItemStatus::Failed);
    assert_eq!(failed.error.as_ref().unwrap().message, "refused");
    assert_eq!(failed.tool.as_ref().unwrap().kind, AgentToolKind::Fetch);
    let plan = page.items[2].plan.as_ref().unwrap();
    assert_eq!(page.items[2].kind, AgentItemKind::Plan);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].status, AgentPlanStatus::InProgress);
    let edit = page.items[3].tool.as_ref().unwrap();
    assert_eq!(edit.changes[0].kind, AgentFileChangeKind::Modify);
    assert_eq!(edit.changes[0].patch.as_deref(), Some("@@"));
    assert_eq!(edit.output.as_deref(), Some("Edited"));
    let wire = crate::agents::records::items(&page).to_string();
    assert!(!wire.contains("provider secret"), "{wire}");
}

#[tokio::test]
async fn queued_and_steered_inputs_own_the_items_after_them() {
    let (session, _) = items_session(vec![last_page(vec![
        assistant("msg_4", "steered", Some("stop")),
        user("msg_3", 3.0),
        assistant("msg_2", "first", Some("tool-calls")),
        user("msg_1", 1.0),
    ])]);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(
        ids(&page),
        [
            ("msg_4:text:0", Some("msg_3")),
            ("msg_3", Some("msg_3")),
            ("msg_2:text:0", Some("msg_1")),
            ("msg_1", Some("msg_1")),
        ]
    );
}

#[tokio::test]
async fn a_running_call_stays_open_and_a_cut_off_one_fails() {
    let live = || last_page(vec![running_call(), user("msg_1", 1.0)]);
    let (session, _) = items_session(vec![live(), live()]);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(page.items[0].status, AgentItemStatus::InProgress);

    // A later input proves the step was cut off and never resumed.
    let cut = || last_page(vec![user("msg_3", 3.0), running_call(), user("msg_1", 1.0)]);
    let (session, requests) = items_session(vec![cut(), cut(), cut()]);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(page.items[1].id, "msg_2:call");
    assert_eq!(page.items[1].status, AgentItemStatus::Failed);
    assert_eq!(request_lines(&requests).len(), 4);
}

#[tokio::test]
async fn an_input_beyond_the_read_bound_is_not_called_ended() {
    // By the second read, more messages than it may cover follow the input.
    let live = last_page(vec![running_call(), user("msg_1", 1.0)]);
    let unending = (0..HISTORY_MAX_PAGES).map(|_| history(vec![synthetic()]));
    let responses = std::iter::once(live).chain(unending).collect();
    let (session, requests) = items_session(responses);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(page.items[0].status, AgentItemStatus::InProgress);
    assert_eq!(request_lines(&requests).len(), 2 + HISTORY_MAX_PAGES);
}

#[tokio::test]
async fn pages_cover_a_long_turn_once_and_keep_its_turn_id() {
    // 150 steps of one input, served in native pages of 50, newest first.
    let mut messages: Vec<Value> = (0..150)
        .rev()
        .map(|n| assistant(&format!("msg_s{n:03}"), "x", Some("tool-calls")))
        .collect();
    messages.push(user("msg_1", 1.0));
    let native = |index: usize| {
        let cursor = match index {
            3 => json!({}),
            _ => json!({ "next": format!("page{}", index + 1) }),
        };
        let page: Vec<&Value> = messages.iter().skip(index * 50).take(50).collect();
        ok(json!({ "data": page, "cursor": cursor }))
    };
    let mut read = Vec::new();
    let mut page_token = None;
    let mut start = 0;
    loop {
        // A page reads on from its own native page to the input that owns it.
        let history = (start..4).map(native).collect();
        let (session, requests) = match page_token {
            None => items_session(history),
            Some(_) => scripted_session(history),
        };
        let options = AgentPageOptions {
            page_size: Some(40),
            page_token,
        };
        let page = session.read_items(&options).await.unwrap();
        assert!(page.items.len() <= 40);
        assert!(
            page.items
                .iter()
                .all(|i| i.turn_id.as_deref() == Some("msg_1"))
        );
        let first = request_lines(&requests)[0].clone();
        if start > 0 {
            assert!(first.contains(&format!("cursor=page{start}")), "{first}");
        }
        read.extend(page.items.into_iter().map(|item| item.id));
        page_token = page.next_page_token;
        if page_token.is_none() {
            break;
        }
        // The token points at the native page holding the last item returned.
        start = (read.len() - 1) / 50;
    }
    let mut expected: Vec<String> = (0..150)
        .rev()
        .map(|n| format!("msg_s{n:03}:text:0"))
        .collect();
    expected.push("msg_1".into());
    assert_eq!(read, expected);
}

#[tokio::test]
async fn paging_ends_at_the_empty_page_after_the_oldest_message() {
    // OpenCode gives its last page a next cursor too; only an empty page has none.
    let native = || {
        vec![
            history(vec![
                assistant("msg_2", "a", Some("stop")),
                user("msg_1", 1.0),
            ]),
            last_page(vec![]),
        ]
    };
    for (size, expected) in [(2, 2), (1, 3), (50, 1)] {
        let mut pages = 0;
        let mut read = Vec::new();
        let mut page_token = None;
        loop {
            let (session, _) = match page_token {
                None => items_session(native()),
                Some(_) => scripted_session(native()),
            };
            let options = AgentPageOptions {
                page_size: Some(size),
                page_token,
            };
            let page = session.read_items(&options).await.unwrap();
            pages += 1;
            assert!(pages <= expected, "page size {size} never ends");
            read.extend(page.items.into_iter().map(|item| item.id));
            page_token = page.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        assert_eq!(read, ["msg_2:text:0", "msg_1"]);
    }
}

#[tokio::test]
async fn failed_steps_and_shell_and_compaction_records_are_items() {
    let mut failed = step("msg_4", None, vec![]);
    failed["error"] = json!({ "type": "x", "message": "overloaded" });
    let shell = json!({
        "id": "msg_3", "type": "shell", "command": "ls", "status": "exited", "exit": 1,
        "output": { "output": "no", "cursor": 2, "size": 2, "truncated": false },
    });
    let compaction =
        json!({ "id": "msg_2", "type": "compaction", "status": "completed", "summary": "s" });
    let (session, _) = items_session(vec![last_page(vec![
        failed,
        shell,
        compaction,
        user("msg_1", 1.0),
    ])]);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(page.items[0].id, "msg_4:error");
    assert_eq!(page.items[0].error.as_ref().unwrap().message, "overloaded");
    assert_eq!(page.items[1].status, AgentItemStatus::Failed);
    assert_eq!(
        page.items[1].tool.as_ref().unwrap().output.as_deref(),
        Some("no")
    );
    assert_eq!(page.items[2].kind, AgentItemKind::Compaction);
    assert_eq!(page.items[2].status, AgentItemStatus::Completed);
}

#[tokio::test]
async fn a_page_tells_how_each_of_its_turns_ended() {
    use AgentTurnStatus::{Cancelled, Completed, Failed, Running};
    let refused = |error: Value| json!({ "id": "msg_i", "type": "idle", "outcome": "failed", "error": error });
    let secret = json!({ "type": "x", "response": { "body": "provider secret" } });
    let mut overloaded = secret.clone();
    overloaded["message"] = json!("overloaded");
    let page = last_page(vec![
        assistant("msg_a5", "so far", None),
        user("msg_5", 5.0),
        refused(secret),
        user("msg_4", 4.0),
        refused(overloaded),
        user("msg_3", 3.0),
        idle("interrupted"),
        assistant("msg_a2", "par", None),
        user("msg_2", 2.0),
        idle("succeeded"),
        assistant("msg_a1", "done", Some("stop")),
        user("msg_1", 1.0),
    ]);
    // Unfinished text makes the read check what still runs, then read again.
    let (session, _) = items_session(vec![page.clone(), page.clone(), page]);
    let page = session.read_items(&Default::default()).await.unwrap();
    assert_eq!(
        turns(&page),
        [
            ("msg_5", Running, None),
            // Only a message may leave the Box, so an error without one gets a fixed text.
            (
                "msg_4",
                Failed,
                Some("OpenCode reported a failed execution")
            ),
            ("msg_3", Failed, Some("overloaded")),
            ("msg_2", Cancelled, None),
            ("msg_1", Completed, None),
        ]
    );
    assert!(page.turns.iter().all(|turn| turn.text.is_none()));
}

#[tokio::test]
async fn the_newest_page_lists_the_messages_that_wait() {
    use AgentTurnStatus::{Queued, Running};
    let history = || {
        last_page(vec![
            user("msg_2", 2.0),
            assistant("msg_a", "x", Some("tool-calls")),
            user("msg_1", 1.0),
        ])
    };
    // msg_2 was delivered between the two reads, so it is an item and does not wait.
    let entries = vec![
        waiting("msg_2", "delivered"),
        waiting("msg_3", "next"),
        json!({ "id": "msg_s", "type": "synthetic", "payload": { "text": "report" } }),
        waiting("msg_4", "later"),
    ];
    let (session, requests) = scripted_session(vec![inbox(entries), history()]);
    let options = AgentPageOptions {
        page_size: Some(1),
        page_token: None,
    };
    let page = session.read_items(&options).await.unwrap();
    assert_eq!(ids(&page), [("msg_2", Some("msg_2"))]);
    assert_eq!(
        turns(&page),
        [
            ("msg_4", Queued, None),
            ("msg_3", Queued, None),
            ("msg_2", Running, None),
        ]
    );
    let texts: Vec<_> = page.turns.iter().map(|turn| turn.text.as_deref()).collect();
    assert_eq!(texts, [Some("later"), Some("next"), None]);
    // The other order could miss a message delivered between the two reads.
    assert!(request_lines(&requests)[0].contains("/inbox"));

    let (session, requests) = scripted_session(vec![history()]);
    let options = AgentPageOptions {
        page_size: Some(1),
        page_token: page.next_page_token,
    };
    let page = session.read_items(&options).await.unwrap();
    assert_eq!(turns(&page), [("msg_1", Running, None)]);
    assert_eq!(request_lines(&requests).len(), 1);
}

#[tokio::test]
async fn every_page_size_lists_each_turn_once_and_none_as_running() {
    use AgentTurnStatus::{Completed, Unknown};
    // msg_5 joined the turn of msg_3, so one idle marker ends both.
    let messages = [
        idle("succeeded"),
        assistant("msg_6", "both", Some("stop")),
        user("msg_5", 5.0),
        assistant("msg_4", "", Some("tool-calls")),
        user("msg_3", 3.0),
        assistant("msg_2", "one", Some("stop")),
        user("msg_1", 1.0),
    ];
    let native = |index: usize| {
        let cursor = match index {
            3 => json!({}),
            _ => json!({ "next": (index + 1).to_string() }),
        };
        let page: Vec<&Value> = messages.iter().skip(index * 2).take(2).collect();
        ok(json!({ "data": page, "cursor": cursor }))
    };
    for size in 1..=6 {
        let mut listed = Vec::new();
        let mut read = Vec::new();
        let mut page_token = None;
        loop {
            let options = AgentPageOptions {
                page_size: Some(size),
                page_token,
            };
            let cursor = options.position().unwrap().and_then(|at| at.cursor);
            let start = cursor.map_or(0, |cursor| cursor.parse().unwrap());
            let history = (start..4).map(native).collect();
            let (session, _) = match options.page_token {
                None => items_session(history),
                Some(_) => scripted_session(history),
            };
            let page = session.read_items(&options).await.unwrap();
            read.extend(page.items.into_iter().map(|item| item.id));
            listed.extend(page.turns.into_iter().map(|turn| (turn.id, turn.status)));
            page_token = page.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        assert_eq!(read.len(), 6, "{size}: {read:?}");
        // A page that starts between the joined turns cannot see their end.
        let joined = if size <= 2 { Unknown } else { Completed };
        let expected = [
            ("msg_5", Completed),
            ("msg_3", joined),
            ("msg_1", Completed),
        ];
        let expected = expected.map(|(id, status)| (id.to_owned(), status));
        assert_eq!(listed, expected, "page size {size}");
    }
}

#[tokio::test]
async fn a_shell_call_that_did_not_succeed_reads_as_failed() {
    use AgentItemStatus::{Completed, Failed};
    // OpenCode completes every command that ran and reports its end in metadata.
    let cases = [
        ("ok", "shell", json!({ "exit": 0 }), Completed),
        (
            "background",
            "shell",
            json!({ "status": "running" }),
            Completed,
        ),
        ("exit", "shell", json!({ "exit": 1 }), Failed),
        ("signal", "shell", json!({ "signal": "SIGKILL" }), Failed),
        ("timeout", "shell", json!({ "timeout": true }), Failed),
        ("other", "gh_run", json!({ "exit": 1 }), Completed),
    ];
    let calls = cases.iter().map(|(id, name, metadata, _)| {
        let state = json!({ "status": "completed", "input": {}, "metadata": metadata });
        tool(id, name, state)
    });
    let (session, _) = items_session(vec![last_page(vec![
        idle("succeeded"),
        step("msg_2", Some("tool-calls"), calls.collect()),
        user("msg_1", 1.0),
    ])]);
    let page = session.read_items(&Default::default()).await.unwrap();
    for (id, _, _, expected) in cases {
        let id = format!("msg_2:{id}");
        let item = page.items.iter().find(|item| item.id == id).unwrap();
        assert_eq!(item.status, expected, "{id}");
    }
}

#[tokio::test]
async fn every_builtin_tool_has_its_kind_and_file_changes() {
    let done = |input: Value| json!({ "status": "completed", "input": input });
    let mut patch = done(json!({ "patchText": "*** Begin Patch" }));
    patch["metadata"] = json!({ "files": [
        { "file": "new.rs", "patch": "+x", "status": "added" },
        { "file": "old.rs", "patch": "-x", "status": "deleted" },
        { "file": "odd.rs", "patch": "", "status": "unheard-of" },
    ] });
    let todos = done(json!({ "todos": [
        { "content": "next", "status": "pending" },
        { "content": "over", "status": "completed" },
    ] }));
    let kinds = [
        ("shell", AgentToolKind::Execute),
        ("execute", AgentToolKind::Execute),
        ("read", AgentToolKind::Read),
        ("edit", AgentToolKind::Edit),
        ("write", AgentToolKind::Edit),
        ("glob", AgentToolKind::Search),
        ("grep", AgentToolKind::Search),
        ("webfetch", AgentToolKind::Fetch),
        ("websearch", AgentToolKind::Fetch),
        ("subagent", AgentToolKind::Think),
        ("gh_search", AgentToolKind::Other),
    ];
    let named = kinds.iter().map(|(name, _)| {
        let input = json!({ "description": format!("use {name}") });
        tool(name, name, done(input))
    });
    let mut content: Vec<_> = named.collect();
    content.push(tool("patch", "patch", patch));
    let build = json!({ "description": "Build it", "command": "make" });
    content.push(tool("build", "shell", done(build)));
    content.push(tool("todos", "todowrite", todos));
    let (session, _) = items_session(vec![last_page(vec![
        idle("succeeded"),
        step("msg_2", Some("tool-calls"), content),
        user("msg_1", 1.0),
    ])]);
    let page = session.read_items(&Default::default()).await.unwrap();
    let item = |id: &str| {
        let id = format!("msg_2:{id}");
        page.items.iter().find(|item| item.id == id).unwrap()
    };
    let call = |id: &str| item(id).tool.as_ref().unwrap();

    for (name, kind) in kinds {
        assert_eq!(call(name).kind, kind, "{name}");
        assert_eq!(call(name).title, Some(format!("use {name}")));
        assert!(call(name).changes.is_empty(), "{name}");
    }
    assert_eq!(call("build").title.as_deref(), Some("make"));
    assert_eq!(call("patch").kind, AgentToolKind::Edit);
    let changes = call("patch").changes.iter();
    let changes: Vec<_> = changes.map(|change| (change.kind, &*change.path)).collect();
    assert_eq!(
        changes,
        [
            (AgentFileChangeKind::Add, "new.rs"),
            (AgentFileChangeKind::Delete, "old.rs"),
        ]
    );
    let plan = item("todos").plan.as_ref().unwrap().iter();
    let plan: Vec<_> = plan.map(|entry| (&*entry.content, entry.status)).collect();
    assert_eq!(
        plan,
        [
            ("next", AgentPlanStatus::Pending),
            ("over", AgentPlanStatus::Completed),
        ]
    );
}

#[tokio::test]
async fn a_token_cannot_put_text_in_the_query() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let position = json!({ "c": "x&limit=200", "r": "msg_1", "n": 0 });
    let options = AgentPageOptions {
        page_size: None,
        page_token: Some(URL_SAFE_NO_PAD.encode(position.to_string())),
    };
    let (session, requests) = scripted_session(vec![]);
    let error = session.read_items(&options).await.unwrap_err();
    assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");

    let options = AgentPageOptions {
        page_size: None,
        page_token: Some("x&directory=/".into()),
    };
    let error = ListRequest::new(&options).unwrap_err();
    assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
    assert!(request_lines(&requests).is_empty());
}

#[tokio::test]
async fn the_list_holds_root_sessions_and_pages_with_the_native_cursor() {
    let native = json!({
        "data": [
            { "id": "ses_b", "title": "Second" },
            { "id": "ses_child", "parentID": "ses_b", "title": "sub" },
            { "id": "../escape", "title": "bad" },
            { "id": "ses_a" },
        ],
        "cursor": { "next": "bmV4dA" },
    });
    let (session, requests) =
        scripted_session(vec![ok(native), ok(json!({ "data": [], "cursor": {} }))]);
    let request = |page_token| {
        let options = AgentPageOptions {
            page_size: Some(4),
            page_token,
        };
        ListRequest::new(&options).unwrap()
    };
    let page = session.server.list(request(None)).await.unwrap();
    let listed: Vec<_> = page
        .agents
        .iter()
        .map(|a| (a.id.as_str(), a.title.as_deref()))
        .collect();
    assert_eq!(listed, [("ses_b", Some("Second")), ("ses_a", None)]);
    let last = session
        .server
        .list(request(page.next_page_token))
        .await
        .unwrap();
    assert!(last.agents.is_empty() && last.next_page_token.is_none());
    let lines = request_lines(&requests);
    assert!(
        lines[0].contains("parentID=null") && lines[0].contains("limit=4"),
        "{}",
        lines[0]
    );
    assert!(lines[1].contains("cursor=bmV4dA"), "{}", lines[1]);
}
