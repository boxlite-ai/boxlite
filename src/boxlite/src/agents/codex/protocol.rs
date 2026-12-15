//! Translation of the pinned app-server v2 wire records. Never forward native
//! errors or whole notifications: they can contain provider headers or prompts.

use serde_json::{Value, json};

use super::{AgentEvent, AgentOutcome, AgentResult, AgentTurnState, AgentTurnStatus, invalid};
use crate::{BoxliteError, BoxliteResult};

pub(super) fn thread_id(agent: &str) -> Option<&str> {
    let suffix = agent.strip_prefix("codex_")?;
    let uuid = uuid::Uuid::parse_str(suffix).ok()?;
    (uuid.to_string() == suffix).then_some(suffix)
}

pub(super) fn field<'a>(record: &'a Value, key: &str) -> BoxliteResult<&'a str> {
    record[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("malformed response"))
}

pub(super) fn failure(error: &Value) -> &'static str {
    let info = &error["codexErrorInfo"];
    let code = info
        .as_str()
        .or_else(|| info.as_object()?.keys().next().map(String::as_str));
    let status = code.and_then(|key| info[key]["httpStatusCode"].as_u64());
    match (code, status) {
        (
            Some(
                "usageLimitExceeded"
                | "sessionBudgetExceeded"
                | "apiKeySpendLimitExceeded"
                | "projectSpendLimitExceeded"
                | "organizationSpendLimitExceeded",
            ),
            _,
        ) => "Codex provider quota exhausted",
        (Some("rateLimitExceeded"), _) | (_, Some(429)) => "Codex provider rate limit reached",
        (Some("unauthorized"), _) | (_, Some(401)) => {
            "Codex authentication failed. Configure a provider key or log in to Codex in this Box."
        }
        (_, Some(403)) => "Codex provider access denied",
        (Some("contextWindowExceeded"), _) => "Codex context window exceeded",
        _ => "Codex turn failed",
    }
}

fn answer(items: &Value) -> Option<String> {
    let mut fallback = None;
    for item in items.as_array()?.iter().rev() {
        if item["type"] != "agentMessage" {
            continue;
        }
        if item["phase"] == "final_answer" {
            return item["text"].as_str().map(str::to_owned);
        }
        if item["phase"].is_null() && fallback.is_none() {
            fallback = item["text"].as_str();
        }
    }
    fallback.map(str::to_owned)
}

pub(super) fn turn_state(agent: &str, turn: &Value) -> BoxliteResult<AgentTurnState> {
    use AgentTurnStatus::{Cancelled, Completed, Failed, Running};
    let id = field(turn, "id")?.to_owned();
    let status = match field(turn, "status")? {
        "inProgress" => Running,
        "completed" => Completed,
        "interrupted" => Cancelled,
        "failed" => Failed,
        _ => return Err(invalid("unknown turn status")),
    };
    let result = (status != Running).then(|| AgentResult {
        turn_id: id.clone(),
        status,
        outcome: (status == Completed).then_some(AgentOutcome::Answer),
        text: if status == Completed {
            answer(&turn["items"])
        } else {
            None
        },
        error: (status == Failed).then(|| failure(&turn["error"]).to_owned()),
        data: None,
        artifacts: vec![],
        usage: None,
    });
    Ok(AgentTurnState {
        id,
        agent_id: agent.to_owned(),
        status,
        result,
        cursor: None,
        requests: vec![],
        steering: vec![],
    })
}

pub(super) fn lookup(agent: &str, thread: &Value, id: &str) -> BoxliteResult<AgentTurnState> {
    if Some(field(thread, "id")?) != thread_id(agent) {
        return Err(invalid("thread identity mismatch"));
    }
    let turn = thread["turns"]
        .as_array()
        .ok_or_else(|| invalid("missing turns"))?
        .iter()
        .find(|turn| turn["id"] == id)
        .ok_or_else(|| BoxliteError::NotFound("Codex turn not found".into()))?;
    turn_state(agent, turn)
}

pub(super) fn event(message: &Value) -> Option<AgentEvent> {
    let method = message["method"].as_str()?;
    let params = &message["params"];
    let agent_id = format!("codex_{}", field(params, "threadId").ok()?);
    thread_id(&agent_id)?;
    let (turn, data) = match method {
        "item/agentMessage/delta" => (
            field(params, "turnId").ok()?,
            json!({"itemId":field(params,"itemId").ok()?, "delta":params["delta"].as_str()?}),
        ),
        "turn/started" | "turn/completed" => {
            let turn = &params["turn"];
            (
                field(turn, "id").ok()?,
                json!({"status":field(turn,"status").ok()?}),
            )
        }
        _ => return None,
    };
    Some(AgentEvent {
        cursor: None,
        agent_id,
        turn_id: Some(turn.to_owned()),
        kind: method.to_owned(),
        data,
    })
}
