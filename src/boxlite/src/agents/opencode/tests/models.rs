//! Changing a session's model and effort with a send.

use super::*;

fn on(model: &str, variant: &str) -> String {
    ok(json!({ "data": {
        "id": "ses_test",
        "model": { "providerID": "fake", "id": model, "variant": variant },
    } }))
}

fn catalog() -> String {
    ok(json!({ "data": [
        { "providerID": "fake", "id": "model", "name": "Model", "variants": [{ "id": "high" }], "enabled": true },
        { "providerID": "fake", "id": "org/other", "name": "Other", "variants": [], "enabled": true },
        { "providerID": "fake", "id": "off", "name": "Off", "variants": [], "enabled": false },
        { "providerID": "opencode", "id": "free", "name": "Free", "variants": [], "enabled": true },
    ] }))
}

fn admitted() -> String {
    ok(json!({ "data": {} }))
}

fn asking(model: Option<&str>, reasoning: Option<&str>) -> AgentSendOptions {
    AgentSendOptions {
        model: model.map(Into::into),
        reasoning: reasoning.map(Into::into),
        ..Default::default()
    }
}

/// The path and body of each POST, without the prompt's minted ID.
fn posts(requests: &Requests) -> Vec<(String, Value)> {
    let requests = requests.lock().unwrap();
    let posts = requests.iter().filter(|head| head.starts_with("POST "));
    posts
        .map(|request| {
            let path = request.split(' ').nth(1).unwrap();
            let mut body = body_of(request);
            body.as_object_mut().unwrap().remove("id");
            let name = path.rsplit('/').next().unwrap().to_owned();
            (name, body)
        })
        .collect()
}

fn switch(id: &str, variant: &str) -> (String, Value) {
    let model = json!({ "providerID": "fake", "id": id, "variant": variant });
    ("model".into(), json!({ "model": model }))
}

fn prompt() -> (String, Value) {
    let body = json!({ "text": "hello", "delivery": "queue" });
    ("prompt".into(), body)
}

#[tokio::test]
async fn models_lists_what_the_sessions_provider_can_switch_to() {
    let (session, _) = scripted_session(vec![on("model", "default"), catalog()]);

    let models = session.models().await.unwrap();

    let listed: Vec<_> = models
        .iter()
        .map(|entry| {
            (
                entry.id.as_str(),
                entry.name.as_str(),
                entry.reasoning_levels.join(","),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("fake/model", "Model", "default,high".to_owned()),
            ("fake/org/other", "Other", String::new()),
        ]
    );
}

#[tokio::test]
async fn an_idle_session_switches_before_the_message_goes_in() {
    for (current, model, reasoning, expected) in [
        (
            ("model", "default"),
            Some("fake/org/other"),
            None,
            switch("org/other", "default"),
        ),
        (
            ("model", "default"),
            None,
            Some("high"),
            switch("model", "high"),
        ),
        (
            ("org/other", "default"),
            Some("fake/model"),
            Some("high"),
            switch("model", "high"),
        ),
        // The new model starts at its default, not at the old one's effort.
        (
            ("model", "high"),
            Some("fake/org/other"),
            None,
            switch("org/other", "default"),
        ),
        (
            ("model", "high"),
            None,
            Some("default"),
            switch("model", "default"),
        ),
    ] {
        let (session, requests) = scripted_session(vec![
            on(current.0, current.1),
            catalog(),
            empty(),
            history(vec![idle("succeeded")]),
            admitted(),
            admitted(),
        ]);

        session
            .send("hello", &asking(model, reasoning))
            .await
            .unwrap();

        assert_eq!(
            posts(&requests),
            [expected, prompt()],
            "{current:?} {model:?}"
        );
    }
}

#[tokio::test]
async fn naming_the_current_model_works_while_the_session_is_busy() {
    for (model, reasoning) in [
        (Some("fake/model"), None),
        (None, Some("high")),
        (Some("fake/model"), Some("high")),
    ] {
        let (session, requests) = scripted_session(vec![on("model", "high"), admitted()]);

        session
            .send("hello", &asking(model, reasoning))
            .await
            .unwrap();

        assert_eq!(posts(&requests), [prompt()]);
    }
}

#[tokio::test]
async fn a_busy_session_refuses_a_different_model_or_effort() {
    let waiting = json!({ "data": [{ "id": "msg_w", "type": "user", "delivery": "queue" }] });
    let running = history(vec![user("msg_1", 1.0), idle("succeeded")]);
    let ended = history(vec![idle("succeeded")]);
    for (inbox, history) in [(empty(), running), (ok(waiting.clone()), ended)] {
        for options in [
            asking(Some("fake/org/other"), None),
            asking(None, Some("high")),
        ] {
            let (session, requests) = scripted_session(vec![
                on("model", "default"),
                catalog(),
                inbox.clone(),
                history.clone(),
                inbox.clone(),
            ]);

            let error = session.send("hello", &options).await.err().unwrap();

            assert!(
                matches!(&error, BoxliteError::InvalidState(text) if text.contains("busy")),
                "{error}"
            );
            assert_eq!(posts(&requests), []);
        }
    }
}

#[tokio::test]
async fn an_unknown_model_or_effort_is_refused_before_anything_changes() {
    for options in [
        asking(Some("fake/missing"), None),
        asking(Some("fake/off"), None),
        asking(Some("opencode/free"), None),
        asking(Some("model"), None),
        asking(Some(""), None),
        asking(None, Some("extreme")),
        asking(Some("fake/org/other"), Some("high")),
    ] {
        let (session, requests) = scripted_session(vec![on("model", "default"), catalog()]);

        let error = session.send("hello", &options).await.err().unwrap();

        assert!(
            matches!(error, BoxliteError::InvalidArgument(_)),
            "{options:?}: {error}"
        );
        assert_eq!(posts(&requests), []);
    }
}

#[tokio::test]
async fn a_session_without_a_model_can_be_given_one_but_not_an_effort_alone() {
    let unset = || ok(json!({ "data": { "id": "ses_test" } }));
    let (session, requests) = scripted_session(vec![
        unset(),
        catalog(),
        empty(),
        history(vec![]),
        admitted(),
        admitted(),
    ]);
    session
        .send("hello", &asking(Some("fake/model"), None))
        .await
        .unwrap();
    assert_eq!(posts(&requests), [switch("model", "default"), prompt()]);

    let (session, _) = scripted_session(vec![unset()]);
    let error = session
        .send("hello", &asking(None, Some("high")))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, BoxliteError::InvalidArgument(_)), "{error}");
}

/// The script answers in order, so the second send finds the first one's
/// message only when it starts after the first has finished.
#[tokio::test]
async fn of_two_sends_with_different_models_the_second_finds_the_first_waiting() {
    let waiting = ok(json!({ "data": [{ "id": "msg_w", "type": "user", "delivery": "queue" }] }));
    let (first, requests) = scripted_session(vec![
        on("model", "default"),
        catalog(),
        empty(),
        history(vec![idle("succeeded")]),
        admitted(),
        admitted(),
        on("org/other", "default"),
        catalog(),
        waiting.clone(),
        history(vec![idle("succeeded")]),
        waiting,
    ]);
    let info = json!({ "id": "ses_test" });
    let second = Session::new(Arc::clone(&first.server), &info).unwrap();
    let (to_other, to_model) = (
        asking(Some("fake/org/other"), None),
        asking(Some("fake/model"), None),
    );

    let (sent, refused) = tokio::join!(
        first.send("hello", &to_other),
        second.send("late", &to_model)
    );

    sent.unwrap();
    assert!(matches!(refused, Err(BoxliteError::InvalidState(_))));
    assert_eq!(posts(&requests), [switch("org/other", "default"), prompt()]);
}

/// Each read stays within its own timeout; together they would hold the
/// session's send lock for longer than one read may take.
#[tokio::test]
async fn a_switch_ends_at_the_deadline_when_every_read_is_slow() {
    let script = vec![
        on("model", "default"),
        catalog(),
        empty(),
        history(vec![idle("succeeded")]),
        admitted(),
        admitted(),
    ];
    let password = uuid::Uuid::new_v4().to_string();
    let (session, requests) = slow_session(script, &password, Duration::from_secs(25));

    let sent = session
        .send("hello", &asking(Some("fake/org/other"), None))
        .await;

    let error = sent.expect_err("the send outlived the deadline");
    assert!(error.to_string().contains("did not finish"), "{error}");
    assert_eq!(posts(&requests), []);
}

/// The service in a Box chooses its session IDs, so another Box can have the
/// same one.
#[tokio::test]
async fn a_send_does_not_wait_for_the_same_session_id_in_another_box() {
    let (held, _) = scripted_session(vec![]);
    let (session, requests) = scripted_session(vec![admitted()]);
    assert_eq!(held.id, session.id);
    let lock = held.send_lock();
    let _send = lock.lock().await;

    let options = AgentSendOptions::default();
    let sent = session.send("hello", &options);
    let sent = tokio::time::timeout(Duration::from_secs(5), sent).await;

    sent.expect("waited for the other Box").unwrap();
    assert_eq!(posts(&requests), [prompt()]);
}

#[test]
fn a_handle_reports_the_model_and_effort_of_its_session() {
    let (session, _) = scripted_session(vec![]);
    let info = json!({ "id": "ses_test", "model": { "providerID": "fake", "id": "a/b", "variant": "high" } });
    let config = Session::new(Arc::clone(&session.server), &info)
        .unwrap()
        .config();
    assert_eq!(config.model.as_deref(), Some("fake/a/b"));
    assert_eq!(config.reasoning.as_deref(), Some("high"));
}
