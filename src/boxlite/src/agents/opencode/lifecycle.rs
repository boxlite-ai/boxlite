//! Parent-scoped continuation anchors for OpenCode sessions and user inputs.
use std::collections::{HashMap, HashSet};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    HISTORY_MAX_PAGES, HISTORY_PAGE, Server, Session, TurnWindow, is_message_id, is_session_id,
    is_url_safe, observe,
};
use crate::agents::{
    AgentListOptions, AgentListPage, AgentSummary, AgentTurnListPage, AgentTurnStatus,
    AgentTurnSummary,
};
use crate::{BoxliteError, BoxliteResult};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    box_id: String,
    agent_id: Option<String>,
    time: i64,
    id: String,
}

impl Anchor {
    fn read(
        options: &AgentListOptions,
        box_id: &str,
        agent_id: Option<&str>,
    ) -> BoxliteResult<Option<Self>> {
        let Some(raw) = &options.page_token else {
            return Ok(None);
        };
        let invalid =
            || BoxliteError::InvalidArgument("invalid page token for this collection".into());
        // This adapter issues short encoded anchors. Bound allocation before
        // decoding client input without limiting other adapters' opaque tokens.
        if raw.len() > 8192 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
        let value: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let valid_id = if agent_id.is_some() {
            is_message_id(&value.id)
        } else {
            is_session_id(&value.id)
        };
        if value.box_id != box_id
            || value.agent_id.as_deref() != agent_id
            || !valid_id
            || DateTime::<Utc>::from_timestamp_millis(value.time).is_none()
        {
            return Err(invalid());
        }
        Ok(Some(value))
    }

    fn token(box_id: &str, agent_id: Option<&str>, time: i64, id: &str) -> BoxliteResult<String> {
        let value = Self {
            box_id: box_id.to_owned(),
            agent_id: agent_id.map(str::to_owned),
            time,
            id: id.to_owned(),
        };
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value)?))
    }
}

fn invalid_record(field: &str) -> BoxliteError {
    BoxliteError::Internal(format!(
        "OpenCode returned an invalid {field} in a list response"
    ))
}

fn timestamp(value: &Value, field: &str) -> BoxliteResult<DateTime<Utc>> {
    value["time"][field]
        .as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .ok_or_else(|| invalid_record(field))
}

impl Server {
    pub(in crate::agents) async fn list(
        &self,
        options: &AgentListOptions,
    ) -> BoxliteResult<AgentListPage> {
        let limit = options.limit()?;
        let anchor = Anchor::read(options, &self.box_id, None)?;
        // OpenCode takes filters from its cursor. Construct it only from a scoped
        // anchor, with the root filter fixed, so a caller cannot select children.
        let query = match anchor {
            None => "order=desc&parentID=null".to_owned(),
            Some(anchor) => {
                let native = json!({"parentID":"null", "order":"desc", "anchor":{"time":anchor.time,"id":anchor.id,"direction":"next"}});
                format!(
                    "cursor={}",
                    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&native)?)
                )
            }
        };
        let page = self
            .client
            .get(&format!("/api/session?limit={}&{query}", limit + 1))
            .await?;
        let entries = page["data"]
            .as_array()
            .ok_or_else(|| invalid_record("sessions"))?;
        let mut agents = Vec::new();
        for item in entries.iter().take(limit) {
            let id = item["id"]
                .as_str()
                .filter(|id| is_session_id(id))
                .ok_or_else(|| invalid_record("session id"))?;
            if !item["parentID"].is_null() {
                return Err(invalid_record("root session"));
            }
            agents.push(AgentSummary {
                id: id.to_owned(),
                title: serde_json::from_value(item["title"].clone())?,
                created_at: timestamp(item, "created")?,
            });
        }
        let next_page_token = if entries.len() > limit {
            let last = &entries[limit - 1];
            Some(Anchor::token(
                &self.box_id,
                None,
                timestamp(last, "updated")?.timestamp_millis(),
                &agents[limit - 1].id,
            )?)
        } else {
            None
        };
        Ok(AgentListPage {
            agents,
            next_page_token,
        })
    }
}

impl Session {
    pub(super) async fn turn_page(
        &self,
        options: &AgentListOptions,
    ) -> BoxliteResult<AgentTurnListPage> {
        let limit = options.limit()?;
        let anchor = Anchor::read(options, &self.server.box_id, Some(&self.id))?;
        let inbox = self
            .server
            .client
            .get(&format!("/api/session/{}/inbox", self.id))
            .await?;
        let mut candidates = HashMap::new();
        for entry in inbox["data"]
            .as_array()
            .ok_or_else(|| invalid_record("inbox"))?
        {
            if entry["type"] != "user" {
                continue;
            }
            if entry["sessionID"].as_str() != Some(self.id.as_str()) {
                return Err(invalid_record("inbox parent"));
            }
            let summary = Self::summary(entry, &entry["payload"])?;
            candidates.insert(summary.id.clone(), (summary, None));
        }
        // Fetch each native history page once. Delivery between the two reads
        // replaces the queued summary with the delivered one under the same ID.
        let mut history = Vec::new();
        let mut cursor = None;
        let mut seen = HashSet::new();
        for _ in 0..HISTORY_MAX_PAGES {
            let page = self.history_page(cursor.as_deref()).await?;
            let entries = page["data"]
                .as_array()
                .ok_or_else(|| invalid_record("history"))?;
            if entries.len() > HISTORY_PAGE {
                return Err(invalid_record("history page size"));
            }
            history.extend(entries.iter().cloned());
            let Some(next) = page["cursor"]["next"].as_str() else {
                break;
            };
            if entries.is_empty() {
                break;
            }
            if !is_url_safe(next) || !seen.insert(next.to_owned()) {
                return Err(invalid_record("history cursor"));
            }
            cursor = Some(next.to_owned());
        }
        history.reverse();
        // observe() uses assistant steps up to the next input, then only the
        // first idle marker. Index those boundaries in one backward pass.
        let mut next_user = history.len();
        let mut next_idle = None;
        let mut idle_after_user = None;
        for (i, entry) in history.iter().enumerate().rev() {
            match entry["type"].as_str() {
                Some("idle") => next_idle = Some(i),
                Some("user") => {
                    let summary = Self::summary(entry, entry)?;
                    candidates.insert(
                        summary.id.clone(),
                        (summary, Some((i, next_user, idle_after_user))),
                    );
                    next_user = i;
                    idle_after_user = next_idle;
                }
                _ => {}
            }
        }
        let mut sorted: Vec<_> = candidates
            .into_values()
            .filter(|(s, _)| {
                anchor
                    .as_ref()
                    .is_none_or(|a| (s.created_at.timestamp_millis(), &s.id) < (a.time, &a.id))
            })
            .collect();
        sorted.sort_unstable_by(|(a, _), (b, _)| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        let more = sorted.len() > limit;
        let mut turns = Vec::new();
        for (mut summary, position) in sorted.into_iter().take(limit) {
            if let Some((i, next, idle)) = position {
                let end = (next + 1).min(history.len());
                let following = history[i + 1..end].iter().chain(idle.map(|n| &history[n]));
                let observed = observe(&summary.id, following);
                summary.status = observed.status;
                if observed.status == AgentTurnStatus::Running {
                    let window = TurnWindow {
                        started: summary.created_at.timestamp_millis() as f64,
                        next_input: observed.next_input,
                        continued: &observed.continued,
                    };
                    if !self
                        .pending_requests(&summary.id, &observed.steps, window)
                        .await?
                        .is_empty()
                    {
                        summary.status = AgentTurnStatus::WaitingInput;
                    }
                }
            }
            turns.push(summary);
        }
        let next_page_token = turns
            .last()
            .filter(|_| more)
            .map(|s| {
                Anchor::token(
                    &self.server.box_id,
                    Some(&self.id),
                    s.created_at.timestamp_millis(),
                    &s.id,
                )
            })
            .transpose()?;
        Ok(AgentTurnListPage {
            turns,
            next_page_token,
        })
    }

    fn summary(entry: &Value, prompt: &Value) -> BoxliteResult<AgentTurnSummary> {
        let id = entry["id"]
            .as_str()
            .filter(|id| is_message_id(id))
            .ok_or_else(|| invalid_record("input id"))?;
        let text = prompt["text"].as_str().unwrap_or_default();
        Ok(AgentTurnSummary {
            id: id.to_owned(),
            created_at: timestamp(entry, "created")?,
            input_preview: text.chars().take(120).collect(),
            status: AgentTurnStatus::Queued,
        })
    }
}
