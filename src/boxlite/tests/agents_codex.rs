//! One SDK contract exercised locally and through the managed Runner.
//! All provider traffic stays inside the guest.

mod common;

use std::time::Duration;

use boxlite::agents::{
    Agent, AgentItem, AgentItemKind, AgentItemPage, AgentItemStatus, AgentPageOptions, AgentStatus,
    AgentToolKind, AgentTurnStatus, AgentWaitOptions,
};
use boxlite::runtime::options::{BoxOptions, RootfsSpec, VolumeSpec};
use boxlite::{BoxCommand, BoxliteOptions, BoxliteRuntime, LiteBox};
use futures::StreamExt;

async fn prepare(sandbox: &LiteBox, hosted: bool) {
    let script = concat!(
        r#"
set -eu
umask 077
if [ "$1" = hosted ]; then
  test -x /opt/boxlite/agents/codex/bin/codex || { echo "managed Codex executable missing" >&2; exit 41; }
  if touch /opt/boxlite/agents/codex/write-test 2>/dev/null; then
    echo "managed Codex release writable" >&2
    exit 42
  fi
  if [ -f "$CODEX_HOME/boxlite.pid" ]; then
    test "$(readlink "/proc/$(cat "$CODEX_HOME/boxlite.pid")/exe" || :)" != /opt/boxlite/agents/codex/bin/codex
  fi
else
  test "$(/opt/test/bin/codex --version)" = 'codex-cli 0.177.4'
  if touch /opt/test/write-test 2>/dev/null; then exit 1; fi
fi
mkdir -p "$CODEX_HOME"
if [ "$1" = local ] && [ ! -e "$CODEX_HOME/boxlite.token" ]; then
  python -c 'import secrets; print(secrets.token_hex(32))' > "$CODEX_HOME/boxlite.token"
fi
cat > "$CODEX_HOME/config.toml" <<'CONFIG'
model = "gpt-5.4-mini"
model_provider = "fixture"
[model_providers.fixture]
name = "Fixture"
base_url = "http://127.0.0.1:48199/v1"
env_key = "FIXTURE_KEY"
wire_api = "responses"
CONFIG
cat > /tmp/provider.py <<'PROVIDER'
"#,
        include_str!("common/codex_provider.py"),
        r#"
PROVIDER
python3 /tmp/provider.py </dev/null >/tmp/provider.log 2>&1 &
if [ "$1" = hosted ]; then exit 0; fi
/opt/test/bin/codex app-server --listen ws://0.0.0.0:47098 --ws-auth capability-token \
  --ws-token-file "$CODEX_HOME/boxlite.token" </dev/null >/tmp/server.log 2>&1 &
python - <<'PY'
import time, urllib.request
for attempt in range(100):
    try:
        urllib.request.urlopen("http://127.0.0.1:47098/readyz", timeout=1).close()
        break
    except OSError:
        time.sleep(.1)
else:
    raise SystemExit("server never became ready")
PY
"#
    );
    let mode = if hosted { "hosted" } else { "local" };
    let mut exec = sandbox
        .exec(BoxCommand::new("sh").args(["-c", script, "fixture", mode]))
        .await
        .unwrap();
    let stderr = exec.stderr().unwrap().collect::<Vec<_>>().await;
    assert_eq!(exec.wait().await.unwrap().exit_code, 0, "{stderr:?}");
}

#[tokio::test]
#[ignore = "requires a VM and BOXLITE_TEST_CODEX_BINARY, run make test:integration:codex"]
async fn codex_over_tunnel_streams_and_recovers_the_same_turn() {
    let home = common::home::PerTestBoxHome::new();
    let binary = std::path::PathBuf::from(std::env::var("BOXLITE_TEST_CODEX_BINARY").unwrap());
    // Codex finds its helper programs through the package around `bin/codex`.
    let package = binary.ancestors().nth(2).unwrap().to_str().unwrap();
    let mut volume = VolumeSpec::bind_mount(package, "/opt/test");
    volume.read_only = true;
    let runtime = BoxliteRuntime::new(BoxliteOptions {
        home_dir: home.path.clone(),
        image_registries: common::test_registries(),
        ..Default::default()
    })
    .unwrap();
    let sandbox = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("python:3.12-slim-bookworm".into()),
                env: vec![
                    ("HOME".into(), "/root".into()),
                    ("CODEX_HOME".into(), "/root/.codex".into()),
                    ("FIXTURE_KEY".into(), "synthetic".into()),
                ],
                volumes: vec![volume],
                memory_mib: Some(1536),
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    exercise(&runtime, &sandbox, false).await;
}

#[cfg(feature = "rest")]
#[tokio::test]
#[ignore = "requires an explicitly selected dev deployment with managed Codex"]
async fn managed_codex_over_rest() {
    use futures::FutureExt;
    use std::{env, panic::AssertUnwindSafe};
    let runtime = BoxliteRuntime::rest(
        boxlite::BoxliteRestOptions::new(env::var("BOXLITE_E2E_URL").unwrap())
            .with_api_key(env::var("BOXLITE_E2E_API_KEY").unwrap())
            .with_path_prefix(env::var("BOXLITE_E2E_PREFIX").unwrap()),
    )
    .unwrap();
    let sandbox = runtime
        .create(
            BoxOptions {
                rootfs: RootfsSpec::Image("ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0".into()),
                env: vec![
                    ("CODEX_HOME".into(), "/home/boxlite/.codex".into()),
                    ("FIXTURE_KEY".into(), "synthetic".into()),
                ],
                memory_mib: Some(2048),
                auto_delete: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let outcome = AssertUnwindSafe(tokio::time::timeout(
        Duration::from_secs(240),
        exercise(&runtime, &sandbox, true),
    ))
    .catch_unwind()
    .await;
    runtime.remove(sandbox.id().as_str(), true).await.unwrap();
    match outcome {
        Ok(done) => done.expect("hosted Codex test timed out"),
        Err(error) => std::panic::resume_unwind(error),
    }
}

/// Every item of the conversation, newest first, read in pages of `size`.
async fn all_items(agent: &Agent, size: u32) -> Vec<AgentItem> {
    whole_conversation(agent, size).await.items
}

/// All pages of `size` as one: every item, and every turn once.
async fn whole_conversation(agent: &Agent, size: u32) -> AgentItemPage {
    let options = |page_token| AgentPageOptions {
        page_size: Some(size),
        page_token,
    };
    let mut whole = agent.items(options(None)).await.unwrap();
    while let Some(token) = whole.next_page_token.take() {
        let page = agent.items(options(Some(token))).await.unwrap();
        assert!(page.items.len() <= size as usize);
        whole.items.extend(page.items);
        whole.turns.extend(page.turns);
        whole.next_page_token = page.next_page_token;
    }
    whole
}

/// How each turn of a conversation stands, newest first.
fn outcomes(page: &AgentItemPage) -> Vec<(&str, AgentTurnStatus)> {
    let turns = page.turns.iter();
    turns.map(|turn| (turn.id.as_str(), turn.status)).collect()
}

/// The kind and text of each item of one turn, newest first.
fn texts<'a>(items: &'a [AgentItem], turn: &str) -> Vec<(AgentItemKind, Option<&'a str>)> {
    items
        .iter()
        .filter(|item| item.turn_id.as_deref() == Some(turn))
        .map(|item| (item.kind, item.text.as_deref()))
        .collect()
}

/// The output of `denied-shell`: it reaches a service in the Box, then fails
/// with the words that Codex reads as a block by its own sandbox.
const DENIED: &str = "reached\nPermission denied";

/// Has Codex run one command, then checks its single saved call.
async fn run_command(agent: &Agent, prompt: &str, status: AgentItemStatus, output: &str) {
    let turn = agent.send(prompt, Default::default()).await.unwrap();
    let wait = AgentWaitOptions {
        timeout: Some(Duration::from_secs(60)),
    };
    let outcome = turn.wait(wait).await.unwrap();
    assert_eq!(outcome.status, AgentTurnStatus::Completed, "{outcome:?}");
    let mut items = all_items(agent, 100).await;
    items.retain(|item| item.turn_id.as_ref() == Some(&outcome.turn_id));
    let calls: Vec<_> = items.iter().filter(|item| item.tool.is_some()).collect();
    let [call] = calls[..] else {
        panic!("expected one call for {prompt}: {items:?}")
    };
    assert_eq!(call.status, status, "{call:?}");
    let tool = call.tool.as_ref().unwrap();
    assert_eq!(
        (tool.name.as_str(), tool.kind),
        ("shell", AgentToolKind::Execute)
    );
    assert_eq!(tool.output.as_deref().map(str::trim), Some(output));
}

async fn exercise(runtime: &BoxliteRuntime, sandbox: &LiteBox, hosted: bool) {
    sandbox.start().await.unwrap();
    prepare(sandbox, hosted).await;
    let created = sandbox
        .agents()
        .create("codex", Default::default())
        .await
        .unwrap();
    let id = created.id().to_owned();
    assert!(id.starts_with("codex_"));
    let before = created.get_state().await.unwrap();
    assert_eq!(before.status, AgentStatus::Ready);
    assert_eq!(before.active_turn_id, None);
    assert!(all_items(&created, 100).await.is_empty());
    drop(created);
    let mut stream = sandbox
        .agents()
        .get(&id)
        .await
        .unwrap()
        .events(Default::default())
        .await
        .unwrap();
    let agent = sandbox.agents().get(&id).await.unwrap();
    let turn = agent
        .send("reply with BOX_OK", Default::default())
        .await
        .unwrap();
    let turn_id = turn.state().unwrap().id;
    let wait = AgentWaitOptions {
        timeout: Some(Duration::from_secs(60)),
    };
    let result = turn.wait(wait.clone()).await.unwrap();
    assert_eq!(result.status, AgentTurnStatus::Completed, "{result:?}");
    assert_eq!(result.text.as_deref(), Some("BOX_OK"));
    let mut text = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            assert_eq!(event.agent_id, id);
            if event.turn_id.as_deref() != Some(&turn_id) {
                continue;
            }
            if event.kind == "turn/completed" {
                break;
            }
            if event.kind == "item/agentMessage/delta" {
                text.push_str(event.data["delta"].as_str().unwrap());
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(text, "WorkingBOX_OK");
    use AgentItemStatus::{Completed, Failed};
    run_command(&agent, "run-shell", Completed, "42").await;
    run_command(&agent, "fail-shell", Failed, "42").await;
    run_command(&agent, "denied-shell", Failed, DENIED).await;

    assert_eq!(agent.get_state().await.unwrap().status, AgentStatus::Ready);
    let refused = agent
        .send("refuse-turn", Default::default())
        .await
        .unwrap()
        .wait(wait.clone())
        .await
        .unwrap();
    assert_eq!(refused.status, AgentTurnStatus::Failed);

    let whole = whole_conversation(&agent, 100).await;
    let pages = whole_conversation(&agent, 1).await;
    assert_eq!(whole, pages, "pages match one read");
    use AgentTurnStatus as Turn;
    let statuses: Vec<_> = whole.turns.iter().map(|turn| turn.status).collect();
    let done = Turn::Completed;
    assert_eq!(statuses, [Turn::Failed, done, done, done, done]);
    assert_eq!(whole.turns[0].id, refused.turn_id);
    assert_eq!(whole.turns[0].error, refused.error);
    let items = whole.items.clone();
    use AgentItemKind::{AgentMessage, UserMessage};
    assert_eq!(
        texts(&items, &turn_id),
        [
            (AgentMessage, Some("BOX_OK")),
            (AgentMessage, Some("Working")),
            (UserMessage, Some("reply with BOX_OK")),
        ]
    );
    let listed = sandbox
        .agents()
        .list("codex", Default::default())
        .await
        .unwrap();
    let ids: Vec<_> = listed.agents.iter().map(|agent| &agent.id).collect();
    assert_eq!(ids, [&id]);
    drop((stream, turn, agent));
    sandbox.stop().await.unwrap();
    let restarted = runtime.get(sandbox.id().as_ref()).await.unwrap().unwrap();
    restarted.start().await.unwrap();
    prepare(&restarted, hosted).await;
    let recovered = restarted.agents().get(&id).await.unwrap();
    let history = recovered
        .get_turn(&turn_id)
        .await
        .unwrap()
        .wait(wait)
        .await
        .unwrap();
    assert_eq!(history.turn_id, turn_id);
    assert_eq!(history.text, result.text);
    assert_eq!(
        whole,
        whole_conversation(&recovered, 100).await,
        "a restart keeps items and turns"
    );
    // A cold lookup must resume the original thread before accepting controls.
    let mut events = recovered.events(Default::default()).await.unwrap();
    run_command(&recovered, "denied-shell", Failed, DENIED).await;
    for action in ["steer", "interrupt"] {
        let running = recovered
            .send(&format!("hold-for-{action}"), Default::default())
            .await
            .unwrap();
        let current = running.state().unwrap().id;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = events.next().await.unwrap().unwrap();
                if event.turn_id.as_deref() == Some(&current)
                    && event.kind == "item/agentMessage/delta"
                    && event.data["delta"] == "Working"
                {
                    break;
                }
            }
        })
        .await
        .expect("provider never reached its control barrier");
        let state = recovered.get_state().await.unwrap();
        assert_eq!(state.status, AgentStatus::Busy);
        assert_eq!(state.active_turn_id.as_deref(), Some(current.as_str()));
        let held = whole_conversation(&recovered, 100).await;
        assert_eq!(outcomes(&held)[0], (current.as_str(), Turn::Running));
        let held = held.items;
        let open: Vec<_> = held
            .iter()
            .filter(|item| item.turn_id.as_deref() == Some(current.as_str()))
            .collect();
        assert!(!open.is_empty(), "{held:?}");
        assert!(open.iter().all(|item| item.status != Failed), "{held:?}");
        if action == "steer" {
            let receipt = running
                .steer("change-to-steered", Default::default())
                .await
                .unwrap();
            assert_eq!(receipt.turn_id, current);
            let release = restarted
                .exec(BoxCommand::new("touch").args(["/tmp/release-steer"]))
                .await
                .unwrap();
            assert_eq!(release.wait().await.unwrap().exit_code, 0);
        } else {
            running.interrupt(Default::default()).await.unwrap();
        }
        let outcome = running
            .wait(AgentWaitOptions {
                timeout: Some(Duration::from_secs(25)),
            })
            .await
            .unwrap();
        assert_eq!(outcome.turn_id, current);
        if action == "steer" {
            assert_eq!(outcome.status, AgentTurnStatus::Completed);
            assert_eq!(outcome.text.as_deref(), Some("STEERED"));
        } else {
            assert_eq!(outcome.status, AgentTurnStatus::Cancelled);
        }
        let after = whole_conversation(&recovered, 100).await;
        assert_eq!(outcomes(&after)[0], (current.as_str(), outcome.status));
    }
    let state = recovered.get_state().await.unwrap();
    assert_eq!(state.status, AgentStatus::Ready);
    assert_eq!(state.active_turn_id, None);
    restarted.stop().await.unwrap();
}
