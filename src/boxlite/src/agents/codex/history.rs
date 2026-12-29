//! State, items and listing: bounded reads of history Codex owns.
//!
//! ```text
//! state ─► thread/read (no turns) ─► active? ─► thread/turns/list, limit 1
//! items ─► thread/items/list ─► thread/read (no turns) ─► thread/turns/list
//!                    └─ refused ─► thread/read (all turns)
//! list  ─► thread/list, root conversations only
//! ```

use std::collections::HashSet;

use serde_json::{Value, json};

use super::transport::Client;
use super::{IMPLEMENTATION, Session, invalid, protocol};
use crate::agents::items::{PageBuilder, bounded_id, carried_cursor, invalid_page_token};
use crate::agents::{
    AgentFileChange, AgentFileChangeKind, AgentItem, AgentItemError, AgentItemKind, AgentItemPage,
    AgentItemStatus, AgentPage, AgentPageOptions, AgentState, AgentStatus, AgentSummary,
    AgentToolCall, AgentToolKind, AgentTurnStatus, Agents,
};
use crate::{BoxliteError, BoxliteResult};

/// Largest native page. One item can take megabytes, and a reply over the
/// frame limit ends the shared connection, so a smaller page size asks for less.
const NATIVE_PAGE: usize = 50;
/// Native records one `items` read may ask for. It counts records, not pages,
/// so a read with a small page size still finds the record its token names, and
/// passes records that carry no item.
const MAX_NATIVE_RECORDS: usize = 1000;
/// Turns one `items` read may look through for the ones on its page.
const MAX_NATIVE_TURNS: usize = 1000;
/// Root conversations, however they were started. Without a filter Codex lists
/// interactive sources only.
const ROOT_SOURCES: [&str; 5] = ["cli", "vscode", "exec", "appServer", "unknown"];

impl Session {
    /// Read the thread's status and, while it is active, its newest turn.
    ///
    /// This adapter starts threads that never ask for approval and refuses
    /// interactive requests, so `requests` is always empty. Codex queues no
    /// turn either: a queued Send waits in BoxLite until the thread is idle.
    pub(super) async fn read_state(&self) -> BoxliteResult<AgentState> {
        let status = self.read_status().await?;
        let active_turn_id = if status == AgentStatus::Busy {
            self.newest_open_turn().await?
        } else {
            None
        };
        Ok(AgentState {
            id: self.agent.clone(),
            status,
            cursor: None,
            active_turn_id,
            queued_turn_ids: Vec::new(),
            requests: Vec::new(),
            steering: Vec::new(),
        })
    }

    async fn read_status(&self) -> BoxliteResult<AgentStatus> {
        let params = json!({"threadId":self.thread,"includeTurns":false});
        let reply = self.client.read("thread/read", params).await?;
        if reply["thread"]["id"] != self.thread {
            return Err(invalid("thread identity mismatch"));
        }
        thread_status(&reply["thread"])
    }

    /// One page of turns without their items, newest first.
    async fn turns_page(&self, cursor: Option<&str>, limit: usize) -> BoxliteResult<Value> {
        let params = json!({
            "threadId": self.thread, "cursor": cursor, "limit": limit,
            "sortDirection": "desc", "itemsView": "notLoaded",
        });
        self.client.read("thread/turns/list", params).await
    }

    /// The turn an active thread is running, by the ID its items carry, or
    /// `None` when Codex cannot page this thread's turns. The whole-thread read
    /// is no fallback: its size has no bound, and overflowing the frame limit
    /// ends the shared connection.
    async fn newest_open_turn(&self) -> BoxliteResult<Option<String>> {
        let reply = match self.turns_page(None, 1).await {
            Err(BoxliteError::Unsupported(_)) => return Ok(None),
            reply => reply?,
        };
        let turn = &reply["data"][0];
        // An active thread can still show its turn as interrupted before the
        // first model response. A completed one belongs to earlier work.
        match turn["status"].as_str() {
            Some("inProgress" | "interrupted") => {
                let id = bounded_id(protocol::field(turn, "id")?);
                Ok(Some(id.into_owned()))
            }
            _ => Ok(None),
        }
    }

    pub(super) async fn read_items(
        &self,
        options: &AgentPageOptions,
    ) -> BoxliteResult<AgentItemPage> {
        let page = self.read_item_page(options).await?;
        let mut ended = page.unfinished_turns();
        if ended.is_empty() {
            return Ok(page);
        }
        let state = self.read_state().await?;
        match (state.status, state.active_turn_id) {
            (_, Some(active)) => ended.retain(|turn| *turn != active),
            (AgentStatus::Ready, None) => {}
            // Busy or unknown without a turn: nothing proves these turns ended.
            _ => return Ok(page),
        }
        if ended.is_empty() {
            return Ok(page);
        }
        // The turn may have finished after the first read, so only a read
        // that follows its end can call an item cut off.
        let mut page = self.read_item_page(options).await?;
        page.fail_unfinished(&ended);
        Ok(page)
    }

    async fn read_item_page(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        let mut page = match self.read_paged_items(options).await {
            Err(BoxliteError::Unsupported(_)) => return self.read_whole_thread(options).await,
            page => page?,
        };
        self.settle_turns(&mut page).await?;
        Ok(page)
    }

    /// Find how the page's turns stand; one behind the bound stays unknown.
    ///
    /// The status is read between the items and the turns. A turn with items
    /// that is not running by then has ended, so the turns read shows how.
    async fn settle_turns(&self, page: &mut AgentItemPage) -> BoxliteResult<()> {
        let mut missing = page.turns.len();
        if missing == 0 {
            return Ok(());
        }
        let mut status = Some(self.read_status().await?);
        let mut cursor = None;
        for _ in 0..MAX_NATIVE_TURNS / NATIVE_PAGE {
            let reply = match self.turns_page(cursor.as_deref(), NATIVE_PAGE).await {
                Err(BoxliteError::Unsupported(_)) => return Ok(()),
                reply => reply?,
            };
            let turns = reply["data"]
                .as_array()
                .ok_or_else(|| invalid("missing turn page"))?;
            if turns.len() > NATIVE_PAGE {
                return Err(invalid("oversized turn page"));
            }
            for turn in turns {
                missing -= usize::from(settle_turn(page, turn, status.take())?);
                if missing == 0 {
                    return Ok(());
                }
            }
            match reply["nextCursor"].as_str() {
                Some(next) if !turns.is_empty() => cursor = Some(carried_cursor(next)?),
                _ => return Ok(()),
            }
        }
        Ok(())
    }

    async fn read_paged_items(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        let mut page = PageBuilder::new(options)?;
        let mut cursor = page.start_cursor().map(str::to_owned);
        let size = options.size()?.min(NATIVE_PAGE);
        let mut remaining = MAX_NATIVE_RECORDS;
        while remaining > 0 {
            let limit = size.min(remaining);
            remaining -= limit;
            let params = json!({
                "threadId": self.thread, "cursor": cursor, "limit": limit,
                "sortDirection": "desc",
            });
            let reply = self.client.read("thread/items/list", params).await?;
            let entries = reply["data"]
                .as_array()
                .ok_or_else(|| invalid("missing item page"))?;
            // Bounds the work of one read; dropping the rest would lose items.
            if entries.len() > limit {
                return Err(invalid("oversized item page"));
            }
            for (index, entry) in entries.iter().enumerate() {
                let turn = bounded_id(protocol::field(entry, "turnId")?);
                offer(&mut page, cursor.as_deref(), &turn, &entry["item"])?;
                if page.is_full() {
                    let more = index + 1 < entries.len() || reply["nextCursor"].is_string();
                    return page.finish(more);
                }
            }
            match reply["nextCursor"].as_str() {
                Some(next) if !entries.is_empty() => cursor = Some(carried_cursor(next)?),
                _ => return page.finish(false),
            }
        }
        page.finish(true)
    }

    /// Whole-thread fallback for threads Codex cannot page.
    async fn read_whole_thread(&self, options: &AgentPageOptions) -> BoxliteResult<AgentItemPage> {
        let mut page = PageBuilder::new(options)?;
        if page.start_cursor().is_some() {
            return Err(invalid_page_token());
        }
        let reply = self.client.read_whole_thread(&self.thread).await?;
        let turns = reply["thread"]["turns"]
            .as_array()
            .ok_or_else(|| invalid("missing turns"))?;
        'turns: for turn in turns.iter().rev() {
            // Once per turn: its items may be many and its ID long.
            let id = bounded_id(protocol::field(turn, "id")?);
            for item in turn["items"].as_array().into_iter().flatten().rev() {
                offer(&mut page, None, &id, item)?;
                if page.is_full() {
                    break 'turns;
                }
            }
        }
        // An empty last page is cheaper than searching for older items.
        let more = page.is_full();
        let mut page = page.finish(more)?;
        let mut status = Some(thread_status(&reply["thread"])?);
        for turn in turns.iter().rev() {
            settle_turn(&mut page, turn, status.take())?;
        }
        Ok(page)
    }
}

/// List this Box's root threads over a connection of its own.
pub(in crate::agents) async fn list(
    agents: &Agents,
    options: &AgentPageOptions,
) -> BoxliteResult<AgentPage> {
    let limit = options.size()?;
    if options.page_token.as_ref().is_some_and(String::is_empty) {
        return Err(invalid_page_token());
    }
    let client =
        Client::connect(agents.box_backend.as_ref(), agents.network_backend.clone()).await?;
    list_threads(&client, limit, options.page_token.as_deref()).await
}

pub(super) async fn list_threads(
    client: &Client,
    limit: usize,
    cursor: Option<&str>,
) -> BoxliteResult<AgentPage> {
    let params = json!({
        "cursor": cursor.map(carried_cursor).transpose()?, "limit": limit,
        "sortDirection": "desc", "sourceKinds": ROOT_SOURCES, "modelProviders": [],
    });
    let reply = client.read("thread/list", params).await?;
    let agents = reply["data"]
        .as_array()
        .ok_or_else(|| invalid("missing thread page"))?
        .iter()
        .take(limit)
        .filter(|thread| thread["parentThreadId"].is_null())
        .filter_map(|thread| {
            let id = format!("codex_{}", thread["id"].as_str()?);
            protocol::thread_id(&id)?;
            let title = thread["name"].as_str().or(thread["preview"].as_str());
            Some(AgentSummary::new(id, IMPLEMENTATION, title))
        })
        .collect();
    Ok(AgentPage {
        agents,
        next_page_token: reply["nextCursor"]
            .as_str()
            .map(carried_cursor)
            .transpose()?,
    })
}

fn thread_status(thread: &Value) -> BoxliteResult<AgentStatus> {
    Ok(match protocol::field(&thread["status"], "type")? {
        "active" => AgentStatus::Busy,
        "idle" | "notLoaded" => AgentStatus::Ready,
        _ => AgentStatus::Unknown,
    })
}

/// Settle the page's turn that this native one describes, if it has one.
/// `newest` is the thread's status when this is its newest turn, the only one
/// that can still run. Codex can show that turn as interrupted before the
/// first model response, so an active thread overrules it.
fn settle_turn(
    page: &mut AgentItemPage,
    native: &Value,
    newest: Option<AgentStatus>,
) -> BoxliteResult<bool> {
    use AgentTurnStatus::{Cancelled, Completed, Failed, Running, Unknown};
    let id = bounded_id(protocol::field(native, "id")?);
    let Some(turn) = page.turns.iter_mut().find(|turn| turn.id == id) else {
        return Ok(false);
    };
    let status = match (native["status"].as_str(), newest) {
        (Some("completed"), _) => Completed,
        (Some("failed"), _) => Failed,
        (Some("inProgress" | "interrupted"), Some(AgentStatus::Busy)) => Running,
        (Some("interrupted"), _) => Cancelled,
        _ => Unknown,
    };
    turn.settle(status, Some(protocol::failure(&native["error"])));
    Ok(true)
}

/// Offer one native item of the turn with this already bounded ID.
fn offer(
    page: &mut PageBuilder,
    cursor: Option<&str>,
    turn: &str,
    native: &Value,
) -> BoxliteResult<()> {
    let id = protocol::field(native, "id")?;
    let part = item(id, native).map(|item| AgentItem {
        turn_id: Some(turn.to_owned()),
        ..item
    });
    let record = format!("{turn}/{}", bounded_id(id));
    page.offer(cursor, &record, part.into_iter().collect());
    Ok(())
}

/// Map one native item. Each type names the fields it reads; everything else,
/// and every unlisted type, is dropped.
fn item(id: &str, native: &Value) -> Option<AgentItem> {
    use AgentItemKind::{AgentMessage, Compaction, Reasoning, UserMessage};
    use AgentItemStatus::Completed;
    let text = |key: &str| native[key].as_str().unwrap_or_default();
    let message = |kind, body: &str| AgentItem::message(id.to_owned(), kind, Completed, body);
    Some(match native["type"].as_str()? {
        "userMessage" => message(UserMessage, &joined(&native["content"], "text", "\n")),
        // A proposed plan is prose; Codex reports its step list only live.
        "agentMessage" | "plan" => message(AgentMessage, text("text")),
        "reasoning" => {
            let summary = strings(&native["summary"]);
            let body = if summary.is_empty() {
                strings(&native["content"])
            } else {
                summary
            };
            message(Reasoning, &body.join("\n\n"))
        }
        "contextCompaction" => AgentItem::new(id.to_owned(), Compaction, Completed),
        "commandExecution" => tool(
            id,
            native,
            AgentToolCall {
                name: "shell".into(),
                kind: command_kind(&native["commandActions"]),
                title: Some(text("command").into()),
                input: Some(json!({"command":text("command"),"cwd":native["cwd"].as_str()})),
                output: native["aggregatedOutput"].as_str().map(str::to_owned),
                changes: Vec::new(),
            },
        ),
        "fileChange" => {
            let changes = changes(&native["changes"]);
            let deletes = |change: &AgentFileChange| change.kind == AgentFileChangeKind::Delete;
            let kind = if !changes.is_empty() && changes.iter().all(deletes) {
                AgentToolKind::Delete
            } else {
                AgentToolKind::Edit
            };
            let title = changes.first().map(|change| change.path.clone());
            tool(
                id,
                native,
                AgentToolCall {
                    changes,
                    ..call("apply_patch".into(), kind, title)
                },
            )
        }
        "mcpToolCall" => {
            let name = format!("{}.{}", text("server"), text("tool"));
            tool(
                id,
                native,
                AgentToolCall {
                    input: Some(native["arguments"].clone()),
                    output: output(&native["result"]["content"]),
                    ..call(name, AgentToolKind::Other, None)
                },
            )
        }
        "dynamicToolCall" => tool(
            id,
            native,
            AgentToolCall {
                input: Some(native["arguments"].clone()),
                output: output(&native["contentItems"]),
                ..call(text("tool").into(), AgentToolKind::Other, None)
            },
        ),
        "collabAgentToolCall" => tool(
            id,
            native,
            AgentToolCall {
                input: native["prompt"]
                    .as_str()
                    .map(|prompt| json!({"prompt":prompt})),
                ..call(text("tool").into(), AgentToolKind::Think, None)
            },
        ),
        "webSearch" => {
            let title = Some(text("query").to_owned());
            let call = call("web_search".into(), AgentToolKind::Fetch, title);
            AgentItem::tool_call(id.to_owned(), Completed, call)
        }
        "imageView" => {
            let title = Some(text("path").to_owned());
            let call = call("view_image".into(), AgentToolKind::Read, title);
            AgentItem::tool_call(id.to_owned(), Completed, call)
        }
        _ => return None,
    })
}

fn call(name: String, kind: AgentToolKind, title: Option<String>) -> AgentToolCall {
    AgentToolCall {
        name,
        kind,
        title,
        input: None,
        output: None,
        changes: Vec::new(),
    }
}

/// A tool call with its native status. A failure gets a fixed message, since
/// native errors can carry provider details.
fn tool(id: &str, native: &Value, call: AgentToolCall) -> AgentItem {
    let (status, error) = match native["status"].as_str() {
        Some("inProgress") => (AgentItemStatus::InProgress, None),
        Some("completed") => (AgentItemStatus::Completed, None),
        Some("declined") => (AgentItemStatus::Failed, Some("Codex declined this call")),
        Some("interrupted") => (AgentItemStatus::Failed, Some("Codex call interrupted")),
        _ => (AgentItemStatus::Failed, Some("Codex call failed")),
    };
    AgentItem {
        error: error.map(|message| AgentItemError {
            message: message.into(),
        }),
        ..AgentItem::tool_call(id.to_owned(), status, call)
    }
}

/// What a shell command does, when Codex parsed every part of it alike.
fn command_kind(actions: &Value) -> AgentToolKind {
    let kinds: HashSet<&str> = actions
        .as_array()
        .into_iter()
        .flatten()
        .map(|action| match action["type"].as_str() {
            Some("read") => "read",
            Some("search" | "listFiles") => "search",
            _ => "execute",
        })
        .collect();
    match (kinds.len(), kinds.iter().next()) {
        (1, Some(&"read")) => AgentToolKind::Read,
        (1, Some(&"search")) => AgentToolKind::Search,
        _ => AgentToolKind::Execute,
    }
}

fn changes(native: &Value) -> Vec<AgentFileChange> {
    let change = |change: &Value| {
        let path = change["path"].as_str()?.to_owned();
        let kind = &change["kind"];
        let target = kind["move_path"].as_str().map(str::to_owned);
        let (kind, path, old_path) = match (kind["type"].as_str()?, target) {
            ("add", _) => (AgentFileChangeKind::Add, path, None),
            ("delete", _) => (AgentFileChangeKind::Delete, path, None),
            ("update", None) => (AgentFileChangeKind::Modify, path, None),
            ("update", Some(target)) => (AgentFileChangeKind::Move, target, Some(path)),
            _ => return None,
        };
        Some(AgentFileChange {
            kind,
            path,
            old_path,
            patch: change["diff"].as_str().map(str::to_owned),
        })
    };
    let records = native.as_array().into_iter().flatten();
    records.filter_map(change).collect()
}

fn strings(values: &Value) -> Vec<&str> {
    let values = values.as_array().into_iter().flatten();
    values.filter_map(Value::as_str).collect()
}

fn joined(parts: &Value, key: &str, separator: &str) -> String {
    let parts = parts.as_array().into_iter().flatten();
    let texts: Vec<&str> = parts.filter_map(|part| part[key].as_str()).collect();
    texts.join(separator)
}

/// The text parts of a tool result; `None` while it has none.
fn output(content: &Value) -> Option<String> {
    let text = joined(content, "text", "\n");
    (!text.is_empty()).then_some(text)
}
