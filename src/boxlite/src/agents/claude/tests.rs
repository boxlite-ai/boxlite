use super::*;

#[test]
fn only_canonical_claude_session_ids_route_to_the_worker() {
    let id = format!("claude_{}", Uuid::new_v4());
    assert!(is_agent_id(&id));
    for invalid in [
        id.to_uppercase(),
        id.replace('-', ""),
        format!("{id}/../.."),
        id.replace("claude_", "codex_"),
    ] {
        assert!(!is_agent_id(&invalid));
    }
}

#[test]
fn errors_do_not_reflect_guest_output() {
    for reply in [
        r#"{"error":"guest-debug-payload"}"#,
        r#"{"ok":"guest-debug-payload"}"#,
        "guest-debug-payload",
    ] {
        assert!(
            !decode::<usize>(reply)
                .unwrap_err()
                .to_string()
                .contains("guest-debug-payload")
        );
    }
}

#[test]
fn supervisor_keeps_turns_and_correlates_permissions() {
    // Run the embedded worker unchanged, supplying a test main that drives the
    // same dispatch boundary as an authenticated client in the Box.
    let program = format!(
        "__name__ = 'worker'\n{WORKER}\n{}",
        include_str!("tests/sessions.py")
    );
    let output = std::process::Command::new("python3")
        .args(["-I", "-c", &program])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut records: Value = serde_json::from_slice(&output.stdout).unwrap();
    let state: records::State = serde_json::from_value(records["state"].take()).unwrap();
    let state = AgentState::try_from(state).unwrap();
    let turn: records::Turn = serde_json::from_value(records["result"].take()).unwrap();
    let turn = AgentTurnState::try_from(turn).unwrap();
    assert_eq!(turn.id, state.requests[0].turn_id);
    assert!(matches!(
        state.requests[0].kind,
        AgentRequestKind::Permission { .. }
    ));
    let page: AgentItemPage = serde_json::from_value(records["page"].take()).unwrap();
    assert_eq!(page.items[0].status, AgentItemStatus::Failed);
    let batch: Batch = serde_json::from_value(records["events"].take()).unwrap();
    assert!(
        batch
            .events
            .iter()
            .any(|e| e.turn == turn.id && e.kind == "claude.text.delta")
    );
}

#[tokio::test]
#[ignore = "requires local VM and BOXLITE_TEST_CLAUDE_DIR containing Linux Claude 2.1.352"]
async fn claude_box_proof() {
    use crate::runtime::options::VolumeSpec;
    use crate::{BoxOptions, BoxliteOptions, BoxliteRuntime, LiteBox, RootfsSpec};

    async fn run(sandbox: &LiteBox, script: &str) {
        let result = BoxCommand::new("sh")
            .args(["-ec", script])
            .sync()
            .run(sandbox)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0, "fixture failed: {}", result.stderr);
    }

    async fn exercise(sandbox: &LiteBox, existing: Option<&str>) -> String {
        run(
            sandbox,
            concat!(
                "umask 077\ncd /home/boxlite\nmkdir -p .boxlite-agent\n",
                "echo synthetic >.boxlite-agent/model-key\n",
                "echo http://127.0.0.1:48199 >.boxlite-agent/base\n",
                "echo claude-sonnet-4-6 >.boxlite-agent/model\n",
                "python3 -I - >/tmp/provider.log 2>&1 <<'PROVIDER' &\n",
                include_str!("tests/provider.py"),
                "\nPROVIDER\n",
            ),
        )
        .await;
        let agents = sandbox.agents();
        let agent = match existing {
            Some(id) => agents.get(id).await.unwrap(),
            None => agents.create("claude", Default::default()).await.unwrap(),
        };
        let allow = existing.is_none();
        let mut events = agent.events(Default::default()).await.unwrap();
        let prompt = if allow {
            "Write a file"
        } else {
            "Write another file"
        };
        let turn = agent.send(prompt, Default::default()).await.unwrap();
        let request = tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let event = events.next().await.unwrap().unwrap();
                assert_ne!(event.kind, "claude.turn.ended", "ended without approval");
                if event.kind == "claude.request" {
                    break;
                }
            }
            agent.requests().await.unwrap().remove(0)
        })
        .await
        .unwrap();
        assert_eq!(request.turn_id, turn.state().unwrap().id);
        assert!(
            matches!(request.kind, AgentRequestKind::Permission { ref tool, .. } if tool == "Write")
        );
        drop(events);
        agent
            .respond(
                &request.id,
                AgentResponse::Permission { approved: allow },
                Default::default(),
            )
            .await
            .unwrap();
        let answer = turn
            .wait(AgentWaitOptions {
                timeout: Some(Duration::from_secs(40)),
            })
            .await
            .unwrap();
        assert_eq!(
            answer.text.as_deref(),
            Some(if allow { "verified 3" } else { "verified 7" })
        );
        run(
            sandbox,
            "test -s /workspace/test1 && test ! -e /workspace/test5",
        )
        .await;
        let history = agent.items(Default::default()).await.unwrap();
        assert_eq!(history.turns.len(), if allow { 1 } else { 2 });
        assert_eq!(
            agents
                .list("claude", Default::default())
                .await
                .unwrap()
                .agents[0]
                .id,
            agent.id()
        );
        agent.id().to_owned()
    }

    let home = tempfile::tempdir().unwrap();
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path().into(),
        ..Default::default()
    })
    .unwrap();
    let directory = std::env::var("BOXLITE_TEST_CLAUDE_DIR").unwrap();
    let mut volume = VolumeSpec::bind_mount(&directory, "/usr/local/lib/boxlite-agent");
    volume.read_only = true;
    let sandbox = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0".into()),
                volumes: vec![volume],
                memory_mib: Some(2048),
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let id = sandbox.id().as_str().to_owned();
    let session = exercise(&sandbox, None).await;
    sandbox.stop().await.unwrap();
    drop(sandbox);
    let sandbox = runtime.get(&id).await.unwrap().unwrap();
    assert_eq!(exercise(&sandbox, Some(&session)).await, session);
    sandbox.stop().await.unwrap();
    runtime.remove(&id, true).await.unwrap();
}

#[test]
fn quota_handoff_keeps_the_turn_and_resumes_the_native_session() {
    let program = format!(
        "__name__ = 'worker'\n{WORKER}\n{}",
        include_str!("tests/fallback.py")
    );
    let output = std::process::Command::new("python3")
        .args(["-I", "-c", &program])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
