//! Changing a thread's model and effort with a send.
use super::super::models::MAX_LIST_BYTES;
use super::history::{answer, serve, thread};
use super::*;

fn list() -> Result<Value, &'static str> {
    let levels = |names: &[&str]| -> Value {
        let level = |name: &&str| json!({ "reasoningEffort": name });
        names.iter().map(level).collect()
    };
    Ok(json!({ "nextCursor": null, "data": [
        { "id": "one", "model": "one", "displayName": "One", "hidden": false,
          "supportedReasoningEfforts": levels(&["low", "high"]), "defaultReasoningEffort": "low" },
        { "id": "two", "model": "two", "displayName": "Two", "hidden": false,
          "supportedReasoningEfforts": levels(&["medium"]), "defaultReasoningEffort": "medium" },
        { "id": "old", "model": "old", "displayName": "Old", "hidden": true,
          "supportedReasoningEfforts": [], "defaultReasoningEffort": null },
    ] }))
}

fn started(id: &str) -> Result<Value, &'static str> {
    Ok(json!({ "turn": { "id": id, "status": "inProgress" } }))
}

fn on(client: Client, model: &str, effort: Option<&str>) -> Agent {
    let response = json!({ "thread": { "id": THREAD }, "model": model, "reasoningEffort": effort });
    Agent::new(Session::new(client, response, None, AgentConfig::default()).unwrap())
}

fn asking(model: Option<&str>, reasoning: Option<&str>) -> AgentSendOptions {
    AgentSendOptions {
        model: model.map(Into::into),
        reasoning: reasoning.map(Into::into),
        ..Default::default()
    }
}

fn settings(agent: &Agent) -> (Option<String>, Option<String>) {
    let config = agent.config().unwrap();
    (config.model, config.reasoning)
}

fn pair_of(model: &str, effort: &str) -> (Option<String>, Option<String>) {
    (Some(model.into()), Some(effort.into()))
}

#[tokio::test]
async fn models_follows_pages_and_leaves_hidden_ones_out() {
    let (client, socket) = pair().await;
    let agent = session(client);
    let first = Ok(json!({ "nextCursor": "p2", "data": [{ "model": "zero" }] }));
    let script = vec![("model/list", first), ("model/list", list())];

    let (models, params) = tokio::join!(agent.models(), serve(socket, script));

    let listed: Vec<_> = models
        .unwrap()
        .into_iter()
        .map(|entry| (entry.id, entry.name, entry.reasoning_levels.join(",")))
        .collect();
    let row = |id: &str, name: &str, levels: &str| (id.into(), name.into(), levels.into());
    assert_eq!(
        listed,
        [
            row("zero", "zero", ""),
            row("one", "One", "low,high"),
            row("two", "Two", "medium")
        ]
    );
    assert_eq!(params[1]["cursor"], "p2");
}

#[tokio::test]
async fn an_idle_thread_takes_the_new_model_with_its_default_effort() {
    for (options, model, effort) in [
        (asking(Some("two"), None), json!("two"), json!("medium")),
        (
            asking(Some("one"), Some("high")),
            json!("one"),
            json!("high"),
        ),
        (asking(None, Some("high")), Value::Null, json!("high")),
        // A provider's own model, which Codex runs without listing it.
        (
            asking(Some("theirs"), Some("odd")),
            json!("theirs"),
            json!("odd"),
        ),
    ] {
        let (client, socket) = pair().await;
        let agent = on(client, "one", Some("low"));
        let script = vec![("model/list", list()), ("turn/start", started("t"))];

        let (sent, params) = tokio::join!(agent.send("hi", options), serve(socket, script));

        sent.unwrap();
        assert_eq!(
            (&params[1]["model"], &params[1]["effort"]),
            (&model, &effort)
        );
        let now = pair_of(model.as_str().unwrap_or("one"), effort.as_str().unwrap());
        assert_eq!(settings(&agent), now);
    }
}

/// The caller can go away while Codex starts the turn. The thread then still
/// runs on the new model.
#[tokio::test]
async fn a_switch_counts_after_its_caller_has_gone_only_when_codex_took_it() {
    for (reply, now) in [
        (
            json!({ "result": started("turn-1").unwrap() }),
            pair_of("two", "medium"),
        ),
        (
            json!({ "error": { "code": -32600, "message": "no" } }),
            pair_of("one", "low"),
        ),
    ] {
        let (client, mut socket) = pair().await;
        let agent = on(client, "one", Some("low"));
        let mut sent = Box::pin(agent.send("hello", asking(Some("two"), None)));
        let start = async {
            answer(&mut socket, vec![("model/list", list())], &mut Vec::new()).await;
            receive(&mut socket, "turn/start").await
        };
        let start = tokio::select! {
            _ = &mut sent => panic!("Codex has not replied"),
            request = start => request,
        };
        drop(sent);
        let mut reply = reply;
        reply["id"] = start["id"].clone();
        write(&mut socket, reply).await;
        // An answered read shows that the reply before it was handled.
        let (listed, _) = tokio::join!(agent.models(), serve(socket, vec![("model/list", list())]));
        listed.unwrap();

        assert_eq!(settings(&agent), now);
    }
}

#[tokio::test]
async fn an_effort_the_model_lacks_never_reaches_a_turn() {
    let (client, socket) = pair().await;
    let agent = on(client, "one", Some("low"));

    let script = vec![("model/list", list())];
    let options = asking(Some("two"), Some("high"));
    let (sent, _) = tokio::join!(agent.send("hi", options), serve(socket, script));

    let error = sent.err().unwrap();
    assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
    assert_eq!(settings(&agent), pair_of("one", "low"));
}

#[tokio::test]
async fn a_busy_thread_refuses_a_change_and_queues_the_current_model() {
    let (client, mut socket) = pair().await;
    let agent = on(client, "one", Some("low"));
    let running = |status: &str| {
        let turn = json!({ "id": "t1", "status": status, "items": [] });
        Ok(json!({ "thread": { "id": THREAD, "turns": [turn] } }))
    };
    let mut params = Vec::new();
    let script = vec![("turn/start", started("t1"))];
    let (first, _) = tokio::join!(
        agent.send("first", Default::default()),
        answer(&mut socket, script, &mut params)
    );
    first.unwrap();

    // Queue mode is the default: a change is refused instead of waiting.
    let script = vec![("thread/read", running("inProgress"))];
    let (refused, _) = tokio::join!(
        agent.send("other", asking(Some("two"), None)),
        answer(&mut socket, script, &mut params)
    );
    let error = refused.err().unwrap();
    assert!(
        matches!(&error, BoxliteError::InvalidState(text) if text.contains("busy")),
        "{error}"
    );

    let script = vec![
        ("thread/read", running("inProgress")),
        ("thread/read", running("completed")),
        ("turn/start", started("t2")),
    ];
    let same = async {
        // While this one waits for the turn, a change is refused as well.
        let queued = agent.send("same", asking(Some("one"), None));
        let change = async {
            tokio::time::sleep(TURN_POLL_INTERVAL / 5).await;
            agent.send("other", asking(None, Some("high"))).await
        };
        tokio::join!(queued, change)
    };
    let ((queued, change), _) = tokio::join!(same, answer(&mut socket, script, &mut params));
    queued.unwrap();
    assert!(matches!(change, Err(BoxliteError::InvalidState(_))));
    assert_eq!(params.last().unwrap()["model"], "one");
    assert_eq!(settings(&agent), pair_of("one", "low"));
}

#[tokio::test]
async fn a_thread_found_again_reports_and_resumes_its_own_settings() {
    let (client, socket) = pair().await;
    let read = json!({ "thread": { "id": THREAD, "model": "one", "reasoningEffort": null } });
    let found = Session::new(client, read, Some(AGENT), AgentConfig::default()).unwrap();
    let agent = Agent::new(found);
    assert_eq!(settings(&agent), (Some("one".into()), None));

    // Resuming tells what the thread really runs on, before the comparison.
    let mut resumed = thread("idle").unwrap();
    resumed["thread"]["turns"] = json!([]);
    resumed["model"] = json!("two");
    resumed["reasoningEffort"] = json!("medium");
    let script = vec![("thread/resume", Ok(resumed)), ("turn/start", started("t"))];
    let options = asking(Some("two"), Some("medium"));
    let (sent, _) = tokio::join!(agent.send("hi", options), serve(socket, script));
    sent.unwrap();
    assert_eq!(settings(&agent), pair_of("two", "medium"));
}

#[tokio::test]
async fn an_empty_model_or_effort_never_reaches_codex() {
    for options in [asking(Some(""), None), asking(None, Some(""))] {
        let (client, socket) = pair().await;
        let agent = on(client, "unlisted", Some("low"));

        let script = vec![("model/list", list())];
        let sent = tokio::select! {
            sent = agent.send("hi", options) => sent,
            _ = serve(socket, script) => panic!("Codex was asked"),
        };

        let error = sent.err().unwrap();
        assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
    }
}

/// Every text that is kept counts, whichever field brings it.
#[tokio::test]
async fn a_model_list_that_keeps_growing_is_refused() {
    let long = "m".repeat(MAX_LIST_BYTES / 2);
    for entry in [
        json!({ "model": long }),
        json!({ "model": "m", "displayName": long }),
        json!({ "model": "m", "defaultReasoningEffort": long }),
        json!({ "model": "m", "supportedReasoningEfforts": [{ "reasoningEffort": long }] }),
    ] {
        let (client, socket) = pair().await;
        let agent = session(client);
        let page = || {
            let page = json!({ "nextCursor": "more", "data": [entry] });
            ("model/list", Ok(page))
        };

        let models = tokio::select! {
            models = agent.models() => models,
            _ = serve(socket, vec![page(), page(), page()]) => panic!("a third page was read"),
        };

        let error = models.err().unwrap();
        assert!(
            matches!(error, BoxliteError::ResourceExhausted(_)),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_switch_ends_at_the_deadline_when_every_page_is_slow() {
    let (client, mut socket) = pair().await;
    let agent = on(client, "one", Some("low"));
    let started = tokio::time::Instant::now();
    let slow_pages = async {
        loop {
            let page = json!({ "nextCursor": "more", "data": [] });
            let request = receive(&mut socket, "model/list").await;
            // The clock jumps over the delay only, never while a message travels.
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(8)).await;
            tokio::time::resume();
            write(&mut socket, json!({ "id": request["id"], "result": page })).await;
        }
    };

    let sent = tokio::select! {
        sent = agent.send("hi", asking(Some("two"), None)) => sent,
        () = slow_pages => unreachable!(),
    };

    let error = sent.err().unwrap();
    assert!(error.to_string().contains("did not finish"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(70));
}
