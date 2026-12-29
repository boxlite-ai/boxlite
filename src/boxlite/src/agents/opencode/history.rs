//! Items and listing: bounded reads of history OpenCode owns.
//!
//! ```text
//! message pages, newest first ─► HistoryWalk ─► PageBuilder ─► items
//!                                     │              │
//!        an item's turn: the nearest earlier         │
//!        user message                                ▼
//! inbox ─► messages that still wait ──────────────► turns
//! ```

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{
    ADAPTER, HISTORY_MAX_PAGES, HISTORY_PAGE, IMPLEMENTATION, Server, Session, input_id,
    is_message_id, is_session_id, is_url_safe, observe, running_inputs,
};
use crate::agents::items::{PageBuilder, carried_cursor, invalid_page_token};
use crate::agents::{
    AgentFileChange, AgentFileChangeKind, AgentItem, AgentItemError, AgentItemKind, AgentItemPage,
    AgentItemStatus, AgentPage, AgentPageOptions, AgentPlanEntry, AgentPlanStatus, AgentSummary,
    AgentToolCall, AgentToolKind, AgentTurnStatus,
};
use crate::{BoxliteError, BoxliteResult};

/// One session's messages newest first, read page by page. It stops after
/// `HISTORY_MAX_PAGES`, so the server in the Box cannot extend a read.
///
/// OpenCode 2.2.2 writes no idle marker when a declined tool call ends a run,
/// so the walk returns one after such a step:
///
/// ```text
/// stored:    U, assistant{declined}, U2, …
/// returned:  U, assistant{declined}, idle{interrupted}, U2, …
/// ```
///
/// Each read decides again, because a restart may still resume that run.
pub(super) struct HistoryWalk<'a> {
    session: &'a Session,
    /// Cursor of the page in `messages`; `None` is the newest page.
    cursor: Option<String>,
    messages: std::vec::IntoIter<Value>,
    next: Next,
    pages: usize,
    /// Whether an input or nothing follows the next older step, so that a
    /// declined tool call in it ended the run.
    is_run_over: bool,
    /// A declined step whose idle marker was returned first.
    declined: Option<Value>,
}

enum Next {
    Page(Option<String>),
    End,
}

impl<'a> HistoryWalk<'a> {
    pub(super) fn new(session: &'a Session, cursor: Option<&str>) -> Self {
        Self {
            session,
            cursor: None,
            messages: Vec::new().into_iter(),
            next: Next::Page(cursor.map(str::to_owned)),
            pages: 0,
            // What follows an older page is unknown here.
            is_run_over: cursor.is_none(),
            declined: None,
        }
    }

    /// The next older message, or `None` at the oldest one or at the bound.
    pub(super) async fn next(&mut self) -> BoxliteResult<Option<Value>> {
        if let Some(step) = self.declined.take() {
            return Ok(Some(step));
        }
        loop {
            if let Some(message) = self.messages.next() {
                match message["type"].as_str() {
                    Some("user") => self.is_run_over = true,
                    Some("idle" | "synthetic") => self.is_run_over = false,
                    Some("assistant") => {
                        let is_run_over = std::mem::replace(&mut self.is_run_over, false);
                        if is_run_over && is_declined(&message) {
                            self.declined = Some(message);
                            return Ok(Some(json!({ "type": "idle", "outcome": "interrupted" })));
                        }
                    }
                    _ => {}
                }
                return Ok(Some(message));
            }
            if self.pages == HISTORY_MAX_PAGES {
                return Ok(None);
            }
            let Next::Page(cursor) = std::mem::replace(&mut self.next, Next::End) else {
                return Ok(None);
            };
            let mut page = self.session.history_page(cursor.as_deref()).await?;
            self.pages += 1;
            self.cursor = cursor;
            let mut messages = match page["data"].take() {
                Value::Array(messages) => messages,
                _ => Vec::new(),
            };
            // The server in the Box chooses the page; keep only the size asked for.
            messages.truncate(HISTORY_PAGE);
            // Cursors are base64url; anything else must not reach the query string.
            if let Some(next) = page["cursor"]["next"].as_str()
                && !messages.is_empty()
                && is_url_safe(next)
            {
                self.next = Next::Page(Some(next.to_owned()));
            }
            self.messages = messages.into_iter();
        }
    }

    /// The native cursor of the page the last message came from.
    fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Whether older messages may exist beyond the last one returned.
    pub(super) fn has_more(&self) -> bool {
        self.declined.is_some() || self.messages.len() > 0 || matches!(self.next, Next::Page(_))
    }
}

/// Whether a step ended because the user declined one of its tool calls. The
/// step must be complete and its other calls settled: a shutdown leaves a
/// different message, and a step still being written may go on.
fn is_declined(step: &Value) -> bool {
    let tools = || {
        let parts = step["content"].as_array().into_iter().flatten();
        parts.filter(|part| part["type"] == "tool")
    };
    let has_settled = |tool: &Value| {
        let status = &tool["state"]["status"];
        status != "streaming" && status != "running"
    };
    let was_declined = |tool: &Value| {
        let state = &tool["state"];
        tool["executed"] == false
            && state["status"] == "error"
            && state["error"]["type"] == "aborted"
            && state["error"]["message"] == "The user declined this tool call"
    };
    step["finish"] == "error"
        && step["error"]["type"] == "aborted"
        && step["time"]["completed"].is_number()
        && tools().all(has_settled)
        && tools().any(was_declined)
}

impl Session {
    pub(super) async fn read_items(
        &self,
        options: &AgentPageOptions,
    ) -> BoxliteResult<AgentItemPage> {
        // The inbox comes first: a message delivered since then is in history,
        // while the other order could miss it in both.
        let inbox = match options.page_token {
            None => self.inbox().await?,
            Some(_) => Vec::new(),
        };
        let page = self.read_item_page(options, &inbox).await?;
        let mut ended = page.unfinished_turns();
        if ended.is_empty() {
            return Ok(page);
        }
        let Some(busy_period) = self.history_since_idle().await?.complete() else {
            // The open busy period is longer than one read, so an input
            // missing from it may still be running.
            return Ok(page);
        };
        for (_, turn_id, _) in running_inputs(&busy_period) {
            ended.remove(turn_id);
        }
        if ended.is_empty() {
            return Ok(page);
        }
        // The turn may have finished after the first read, so only a read
        // that follows its end can call an item cut off.
        let mut page = self.read_item_page(options, &inbox).await?;
        page.fail_unfinished(&ended);
        Ok(page)
    }

    async fn read_item_page(
        &self,
        options: &AgentPageOptions,
        inbox: &[Value],
    ) -> BoxliteResult<AgentItemPage> {
        let mut page = PageBuilder::new(options)?;
        if page
            .start_cursor()
            .is_some_and(|cursor| !is_url_safe(cursor))
        {
            return Err(invalid_page_token());
        }
        let is_newest = page.start_cursor().is_none();
        let mut walk = HistoryWalk::new(self, page.start_cursor());
        let mut history = Vec::new();
        let mut more = false;
        loop {
            let Some(message) = walk.next().await? else {
                // OpenCode's last page has a next cursor as well, so only the
                // walk's end tells that nothing older is left.
                if !page.is_full() {
                    more = walk.has_more();
                }
                break;
            };
            let Some(id) = message["id"].as_str().filter(|id| is_message_id(id)) else {
                history.push(message);
                continue;
            };
            let is_input = message["type"] == "user";
            if !page.is_full() {
                let cursor = walk.cursor().map(carried_cursor).transpose()?;
                page.offer(cursor.as_deref(), id, items(id, &message));
                more = walk.has_more();
            }
            // An item belongs to the nearest earlier input, so a full page
            // still walks back to the input of its oldest item.
            let mut needs_turn = false;
            for item in page.items_mut().iter_mut().rev() {
                if item.turn_id.is_some() {
                    break;
                }
                needs_turn = !is_input;
                item.turn_id = is_input.then(|| id.to_owned());
            }
            history.push(message);
            if page.is_full() && !needs_turn {
                break;
            }
        }
        history.reverse();
        let mut page = page.finish(more)?;
        settle_turns(&mut page, &history, is_newest);
        let delivered: HashSet<&str> = history.iter().filter_map(input_id).collect();
        page.list_queued(inbox.iter().filter_map(|entry| {
            let id = input_id(entry).filter(|id| !delivered.contains(id))?;
            Some((id, entry["payload"]["text"].as_str().unwrap_or_default()))
        }));
        Ok(page)
    }
}

/// Settle each turn on the page from the messages after its input, given
/// oldest first. Only a read that began at the newest message can call a turn
/// running: an older page may just not hold the turn's end.
fn settle_turns(page: &mut AgentItemPage, history: &[Value], is_newest: bool) {
    for turn in &mut page.turns {
        let is_input = |message: &Value| input_id(message) == Some(&turn.id);
        let Some(input) = history.iter().position(is_input) else {
            continue;
        };
        let observed = observe(&turn.id, &history[input + 1..]);
        let status = match observed.status {
            AgentTurnStatus::Running if !is_newest => AgentTurnStatus::Unknown,
            status => status,
        };
        turn.settle(status, observed.error_message.as_deref());
    }
}

/// One page of the session list, checked before anything touches the Box.
#[derive(Debug)]
pub(in crate::agents) struct ListRequest {
    limit: usize,
    path: String,
}

impl ListRequest {
    /// Root sessions, newest first. The native cursor carries the filter.
    pub(in crate::agents) fn new(options: &AgentPageOptions) -> BoxliteResult<Self> {
        let limit = options.size()?;
        let cursor = match options.page_token.as_deref() {
            None => String::new(),
            Some(token) if !token.is_empty() && is_url_safe(token) => {
                format!("&cursor={}", carried_cursor(token)?)
            }
            Some(_) => return Err(invalid_page_token()),
        };
        let path = format!("/api/session?parentID=null&order=desc&limit={limit}{cursor}");
        Ok(Self { limit, path })
    }
}

impl Server {
    pub(in crate::agents) async fn list(&self, request: ListRequest) -> BoxliteResult<AgentPage> {
        let page = self.client.get(&request.path).await?;
        let sessions = page["data"]
            .as_array()
            .ok_or_else(|| BoxliteError::Internal(format!("{ADAPTER}: malformed session list")))?;
        let agents = sessions
            .iter()
            .take(request.limit)
            .filter(|session| session["parentID"].is_null())
            .filter_map(|session| {
                let id = session["id"].as_str().filter(|id| is_session_id(id))?;
                let title = session["title"].as_str();
                Some(AgentSummary::new(id.to_owned(), IMPLEMENTATION, title))
            })
            .collect();
        let next_page_token = page["cursor"]["next"]
            .as_str()
            .filter(|next| !sessions.is_empty() && is_url_safe(next))
            .map(carried_cursor)
            .transpose()?;
        Ok(AgentPage {
            agents,
            next_page_token,
        })
    }
}

/// Map one native message to items, oldest part first. Unlisted types carry
/// no conversation content and map to nothing.
fn items(id: &str, message: &Value) -> Vec<AgentItem> {
    use AgentItemStatus::{Completed, Failed, InProgress};
    match message["type"].as_str() {
        Some("user") => vec![AgentItem::message(
            id.to_owned(),
            AgentItemKind::UserMessage,
            Completed,
            message["text"].as_str().unwrap_or_default(),
        )],
        Some("assistant") => step(id, message),
        Some("shell") => {
            let command = message["command"].as_str().unwrap_or_default();
            let status = match message["status"].as_str() {
                Some("running") => InProgress,
                Some("exited") if message["exit"].as_f64() == Some(0.0) => Completed,
                _ => Failed,
            };
            let call = AgentToolCall {
                name: "shell".into(),
                kind: AgentToolKind::Execute,
                title: Some(command.to_owned()),
                input: Some(json!({ "command": command })),
                output: message["output"]["output"].as_str().map(str::to_owned),
                changes: Vec::new(),
            };
            vec![AgentItem::tool_call(id.to_owned(), status, call)]
        }
        Some("compaction") => {
            let status = match message["status"].as_str() {
                Some("running") => InProgress,
                Some("completed") => Completed,
                _ => Failed,
            };
            vec![AgentItem {
                error: error(&message["error"]),
                ..AgentItem::new(id.to_owned(), AgentItemKind::Compaction, status)
            }]
        }
        _ => Vec::new(),
    }
}

/// The parts of one model step. Part IDs start with the message ID, because
/// providers may reuse a tool call ID in a later step.
fn step(id: &str, message: &Value) -> Vec<AgentItem> {
    let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    let has_ended = !message["finish"].is_null()
        || !message["error"].is_null()
        || !message["time"]["completed"].is_null();
    let mut parts: Vec<AgentItem> = content
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            let status = if has_ended || index + 1 < content.len() {
                AgentItemStatus::Completed
            } else {
                AgentItemStatus::InProgress
            };
            let (kind, name) = match part["type"].as_str()? {
                "text" => (AgentItemKind::AgentMessage, "text"),
                "reasoning" => (AgentItemKind::Reasoning, "reasoning"),
                "tool" => return Some(tool_item(id, part)),
                _ => return None,
            };
            let text = part["text"].as_str().unwrap_or_default();
            let id = format!("{id}:{name}:{index}");
            Some(AgentItem::message(id, kind, status, text))
        })
        .collect();
    if let Some(error) = error(&message["error"]) {
        let id = format!("{id}:error");
        parts.push(AgentItem {
            error: Some(error),
            ..AgentItem::new(id, AgentItemKind::AgentMessage, AgentItemStatus::Failed)
        });
    }
    parts
}

fn tool_item(message_id: &str, part: &Value) -> AgentItem {
    let name = part["name"].as_str().unwrap_or_default();
    let state = &part["state"];
    let input = &state["input"];
    let id = format!("{message_id}:{}", part["id"].as_str().unwrap_or_default());
    let status = match state["status"].as_str() {
        Some("streaming") => AgentItemStatus::Pending,
        Some("running") => AgentItemStatus::InProgress,
        Some("completed") if name != "shell" || has_succeeded(&state["metadata"]) => {
            AgentItemStatus::Completed
        }
        _ => AgentItemStatus::Failed,
    };
    let error = error(&state["error"]);
    if name == "todowrite"
        && let Some(todos) = input["todos"].as_array()
    {
        return AgentItem {
            plan: Some(todos.iter().filter_map(plan_entry).collect()),
            error,
            ..AgentItem::new(id, AgentItemKind::Plan, status)
        };
    }
    let outputs = state["content"].as_array().into_iter().flatten();
    let outputs: Vec<&str> = outputs.filter_map(|part| part["text"].as_str()).collect();
    let call = AgentToolCall {
        name: name.to_owned(),
        kind: tool_kind(name),
        title: ["command", "path", "pattern", "url", "query", "description"]
            .iter()
            .find_map(|key| input[key].as_str())
            .map(str::to_owned),
        input: (!input.is_null()).then(|| input.clone()),
        output: (!outputs.is_empty()).then(|| outputs.join("\n")),
        changes: changes(&state["metadata"]["files"]),
    };
    AgentItem {
        error,
        ..AgentItem::tool_call(id, status, call)
    }
}

/// Whether a shell command ended well, or runs on in the background. OpenCode
/// completes the call of every command that ran.
fn has_succeeded(metadata: &Value) -> bool {
    let exit = &metadata["exit"];
    (exit.is_null() || exit.as_f64() == Some(0.0))
        && metadata["signal"].is_null()
        && metadata["timeout"] != true
}

/// Kinds of OpenCode's built-in tools; plugins and MCP tools are `other`.
fn tool_kind(name: &str) -> AgentToolKind {
    match name {
        "shell" | "execute" => AgentToolKind::Execute,
        "read" => AgentToolKind::Read,
        "edit" | "write" | "patch" => AgentToolKind::Edit,
        "glob" | "grep" => AgentToolKind::Search,
        "webfetch" | "websearch" => AgentToolKind::Fetch,
        "subagent" => AgentToolKind::Think,
        _ => AgentToolKind::Other,
    }
}

/// A cancelled entry is no longer part of the plan.
fn plan_entry(todo: &Value) -> Option<AgentPlanEntry> {
    let status = match todo["status"].as_str()? {
        "pending" => AgentPlanStatus::Pending,
        "in_progress" => AgentPlanStatus::InProgress,
        "completed" => AgentPlanStatus::Completed,
        _ => return None,
    };
    let content = todo["content"].as_str()?.to_owned();
    Some(AgentPlanEntry { content, status })
}

/// The file tools report what they changed as patches.
fn changes(files: &Value) -> Vec<AgentFileChange> {
    let change = |file: &Value| {
        let kind = match file["status"].as_str()? {
            "added" => AgentFileChangeKind::Add,
            "deleted" => AgentFileChangeKind::Delete,
            "modified" => AgentFileChangeKind::Modify,
            _ => return None,
        };
        Some(AgentFileChange {
            kind,
            path: file["file"].as_str()?.to_owned(),
            old_path: None,
            patch: file["patch"].as_str().map(str::to_owned),
        })
    };
    let files = files.as_array().into_iter().flatten();
    files.filter_map(change).collect()
}

/// Only the message leaves the Box: the native record can hold a provider's
/// whole response body.
fn error(native: &Value) -> Option<AgentItemError> {
    (!native.is_null()).then(|| AgentItemError {
        message: native["message"]
            .as_str()
            .unwrap_or("OpenCode reported an error")
            .to_owned(),
    })
}

/// The messages of the busy period that is still open, oldest first.
pub(super) struct BusyPeriod {
    pub(super) messages: Vec<Value>,
    is_complete: bool,
}

impl BusyPeriod {
    /// The messages, unless the read stopped at its bound before their start.
    pub(super) fn complete(self) -> Option<Vec<Value>> {
        self.is_complete.then_some(self.messages)
    }
}

impl Session {
    /// The messages after the newest idle marker: the inputs and steps of the
    /// open busy period. Stops at the bound when it finds no marker.
    pub(super) async fn history_since_idle(&self) -> BoxliteResult<BusyPeriod> {
        let mut walk = HistoryWalk::new(self, None);
        let mut messages = Vec::new();
        let mut is_complete = false;
        while let Some(message) = walk.next().await? {
            if message["type"] == "idle" {
                is_complete = true;
                break;
            }
            messages.push(message);
        }
        messages.reverse();
        Ok(BusyPeriod {
            messages,
            is_complete: is_complete || !walk.has_more(),
        })
    }
}
