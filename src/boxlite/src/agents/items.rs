//! Conversation items: one record shape for every adapter, and its bounds.
//!
//! An adapter maps native history records to items on each read; nothing is
//! stored here. The service in the Box writes that history, so every size it
//! can choose is capped before an item leaves this module.
//!
//! ```text
//! native records, newest first ─► PageBuilder ─► AgentItemPage
//!   [r3: a b] [r2: c] [r1: d e]     pageSize=2     items: b a
//!                                                  token: r3, 0 parts left
//! ```

use std::borrow::Cow;
use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::AgentTurnStatus;
use crate::{BoxliteError, BoxliteResult};

/// Longest item, turn, parent or record ID. A longer one is replaced by its hash, because
/// cutting it could give two items the same ID.
const MAX_ID_BYTES: usize = 1024;
/// Longest other string field of an item, in UTF-8 bytes.
const MAX_FIELD_BYTES: usize = 64 * 1024;
/// File changes and plan entries kept per item.
const MAX_ENTRIES: usize = 100;
/// Largest serialized item.
pub(super) const MAX_ITEM_BYTES: usize = 512 * 1024;
/// Largest serialized page. The limits below add up to less: items, then up to
/// 100 turns, whose IDs can grow sixfold when escaped, then waiting messages.
pub(super) const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
/// A page takes another item only while its items stay within this size.
const MAX_ITEMS_BYTES: usize = 1024 * 1024;
/// Longest error of a turn, as JSON.
const MAX_TURN_ERROR_BYTES: usize = 1024;
/// Waiting messages on one page, and their size together, as JSON.
const MAX_QUEUED: usize = 100;
const MAX_QUEUED_BYTES: usize = 256 * 1024;
const _: () = assert!(
    MAX_ITEMS_BYTES
        + MAX_PAGE_SIZE as usize * (6 * MAX_ID_BYTES + MAX_TURN_ERROR_BYTES + 128)
        + MAX_QUEUED_BYTES
        + 4 * MAX_CURSOR_BYTES
        <= MAX_PAGE_BYTES
);
/// Room kept for a turn ID filled in after an item was measured.
const TURN_ID_RESERVE: usize = 128;
const DEFAULT_PAGE_SIZE: usize = 50;
const MAX_PAGE_SIZE: u32 = 100;
/// Longest native cursor carried in a page token, which travels in a URL.
const MAX_CURSOR_BYTES: usize = 4096;
/// Longest page token: a cursor, a record of two IDs and a turn, in base64.
const MAX_TOKEN_BYTES: usize = 3 * MAX_CURSOR_BYTES;
/// Longest agent title in a list entry.
const MAX_TITLE_BYTES: usize = 1024;

/// One message, reasoning block, tool call, plan or compaction marker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentItem {
    /// Stable across reads of the same conversation.
    pub id: String,
    /// `None` when the turn began too far back to find with bounded reads.
    pub turn_id: Option<String>,
    /// The item this one belongs to, when the agent reports one.
    pub parent_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: AgentItemKind,
    pub status: AgentItemStatus,
    /// Set for messages and reasoning.
    pub text: Option<String>,
    pub tool: Option<AgentToolCall>,
    pub plan: Option<Vec<AgentPlanEntry>>,
    pub error: Option<AgentItemError>,
    /// Some content was cut to keep the item within its bounds.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentItemKind {
    UserMessage,
    AgentMessage,
    Reasoning,
    ToolCall,
    Plan,
    Compaction,
}

/// Agent Client Protocol tool-call statuses. The last two are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentItemStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentToolCall {
    pub name: String,
    pub kind: AgentToolKind,
    pub title: Option<String>,
    /// The call's arguments. Oversized arguments become a string holding the
    /// start of their JSON text.
    pub input: Option<Value>,
    pub output: Option<String>,
    pub changes: Vec<AgentFileChange>,
}

/// Agent Client Protocol tool kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentFileChange {
    pub kind: AgentFileChangeKind,
    pub path: String,
    pub old_path: Option<String>,
    /// `None` when the patch was dropped to keep the item within its bounds.
    pub patch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentFileChangeKind {
    Add,
    Delete,
    Modify,
    Move,
    Copy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPlanEntry {
    pub content: String,
    pub status: AgentPlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPlanStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentItemError {
    pub message: String,
}

/// Paging for `agent.items` and `agents.list`.
#[derive(Debug, Clone, Default)]
pub struct AgentPageOptions {
    /// Entries per page, 1 to 100; `None` selects 50.
    pub page_size: Option<u32>,
    /// `next_page_token` of the previous page; `None` reads the newest page.
    pub page_token: Option<String>,
}

/// Items newest first. A page can hold fewer items than asked for, or none,
/// and still have a next page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentItemPage {
    pub items: Vec<AgentItem>,
    /// The turns of `items`, newest first, without one that an earlier page
    /// listed. The newest page starts with the turns that still wait. Servers
    /// from before this field send none.
    #[serde(default)]
    pub turns: Vec<AgentTurnSummary>,
    pub next_page_token: Option<String>,
}

/// How one turn stands: whether it waits, runs, or how it ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTurnSummary {
    /// The `turn_id` of its items.
    pub id: String,
    /// `Unknown` when this page cannot tell. A turn that waits for a person
    /// is `Running`; read the agent's state for its requests.
    pub status: AgentTurnStatus,
    /// The message of a queued turn, which is not an item yet.
    pub text: Option<String>,
    /// Why a failed turn failed.
    pub error: Option<String>,
}

/// One conversation in a Box; pass `id` to [`super::Agents::get`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub id: String,
    pub agent: String,
    pub title: Option<String>,
}

/// Agents newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPage {
    pub agents: Vec<AgentSummary>,
    pub next_page_token: Option<String>,
}

impl AgentPageOptions {
    pub(super) fn size(&self) -> BoxliteResult<usize> {
        match self.page_size {
            None => Ok(DEFAULT_PAGE_SIZE),
            Some(size @ 1..=MAX_PAGE_SIZE) => Ok(size as usize),
            Some(size) => Err(BoxliteError::InvalidArgument(format!(
                "page size {size} is outside 1 to {MAX_PAGE_SIZE}"
            ))),
        }
    }

    pub(super) fn position(&self) -> BoxliteResult<Option<Position>> {
        self.page_token.as_deref().map(Position::decode).transpose()
    }
}

impl AgentSummary {
    pub(super) fn new(id: String, agent: &str, title: Option<&str>) -> Self {
        let title = title.filter(|title| !title.is_empty()).map(|title| {
            let mut title = title.to_owned();
            cut(&mut title, MAX_TITLE_BYTES);
            title
        });
        Self {
            id,
            agent: agent.to_owned(),
            title,
        }
    }
}

impl AgentTurnSummary {
    fn new(id: String, status: AgentTurnStatus) -> Self {
        Self {
            id,
            status,
            text: None,
            error: None,
        }
    }

    /// Record how the turn stands. Only a failed turn keeps its error.
    pub(super) fn settle(&mut self, status: AgentTurnStatus, error: Option<&str>) {
        self.status = status;
        self.error = error
            .filter(|_| status == AgentTurnStatus::Failed)
            .map(|error| {
                let mut error = error.to_owned();
                // Two bytes are for the quotes, so plain text is cut only here.
                cut(&mut error, MAX_TURN_ERROR_BYTES - 2);
                cut_json(&mut error, MAX_TURN_ERROR_BYTES);
                error
            });
    }
}

impl AgentItem {
    pub(super) fn new(id: String, kind: AgentItemKind, status: AgentItemStatus) -> Self {
        Self {
            id,
            turn_id: None,
            parent_id: None,
            kind,
            status,
            text: None,
            tool: None,
            plan: None,
            error: None,
            truncated: false,
        }
    }

    pub(super) fn message(
        id: String,
        kind: AgentItemKind,
        status: AgentItemStatus,
        text: &str,
    ) -> Self {
        Self {
            text: Some(text.to_owned()),
            ..Self::new(id, kind, status)
        }
    }

    pub(super) fn tool_call(id: String, status: AgentItemStatus, tool: AgentToolCall) -> Self {
        Self {
            tool: Some(tool),
            ..Self::new(id, AgentItemKind::ToolCall, status)
        }
    }

    pub(super) fn is_final(&self) -> bool {
        matches!(
            self.status,
            AgentItemStatus::Completed | AgentItemStatus::Failed
        )
    }

    /// Cut the item to its bounds and return the size to count for it, which
    /// leaves room for a turn ID.
    ///
    /// Fields and lists are capped first. An item still too large loses
    /// patches from the last change backwards, then its longest string is
    /// halved until it fits. Sizes are tracked per string, so the work stays
    /// linear in the item however its content is spread.
    fn fit(&mut self) -> usize {
        let ids = std::iter::once(&mut self.id)
            .chain(&mut self.turn_id)
            .chain(&mut self.parent_id);
        for id in ids {
            if let Cow::Owned(hash) = bounded_id(id) {
                *id = hash;
            }
        }
        let mut truncated = false;
        if let Some(tool) = &mut self.tool {
            truncated |= tool.changes.len() > MAX_ENTRIES;
            tool.changes.truncate(MAX_ENTRIES);
            if let Some(input) = &mut tool.input
                && !input.is_string()
            {
                let json = input.to_string();
                if json.len() > MAX_FIELD_BYTES {
                    *input = Value::String(json);
                }
            }
        }
        if let Some(plan) = &mut self.plan {
            truncated |= plan.len() > MAX_ENTRIES;
            plan.truncate(MAX_ENTRIES);
        }
        for text in self.strings() {
            truncated |= cut(text, MAX_FIELD_BYTES);
        }
        self.truncated |= truncated;
        let mut size = json_size(self) + TURN_ID_RESERVE;
        if size > MAX_ITEM_BYTES {
            self.truncated = true;
            for change in self
                .tool
                .iter_mut()
                .flat_map(|t| t.changes.iter_mut().rev())
            {
                if size <= MAX_ITEM_BYTES {
                    break;
                }
                if let Some(patch) = change.patch.take() {
                    size = size - json_size(&patch) + "null".len();
                }
            }
            let mut strings: Vec<(usize, &mut String)> = self
                .strings()
                .into_iter()
                .map(|text| (json_size(text), text))
                .collect();
            while size > MAX_ITEM_BYTES {
                let Some((bytes, text)) = strings
                    .iter_mut()
                    .max_by_key(|(bytes, _)| *bytes)
                    .filter(|(_, text)| !text.is_empty())
                else {
                    break;
                };
                cut(text, text.len() / 2);
                let halved = json_size(text);
                size -= *bytes - halved;
                *bytes = halved;
            }
        }
        size
    }

    fn strings(&mut self) -> Vec<&mut String> {
        let mut strings = Vec::new();
        strings.extend(self.text.as_mut());
        strings.extend(self.error.as_mut().map(|error| &mut error.message));
        for entry in self.plan.iter_mut().flatten() {
            strings.push(&mut entry.content);
        }
        if let Some(tool) = &mut self.tool {
            strings.push(&mut tool.name);
            strings.extend(tool.title.as_mut());
            strings.extend(tool.output.as_mut());
            if let Some(Value::String(input)) = &mut tool.input {
                strings.push(input);
            }
            for change in &mut tool.changes {
                strings.push(&mut change.path);
                strings.extend(change.old_path.as_mut());
                strings.extend(change.patch.as_mut());
            }
        }
        strings
    }
}

/// The ID itself, or a stable hash in place of one that is too long.
pub(super) fn bounded_id(id: &str) -> Cow<'_, str> {
    if id.len() <= MAX_ID_BYTES {
        return Cow::Borrowed(id);
    }
    Cow::Owned(format!("sha256:{}", hex::encode(Sha256::digest(id))))
}

/// Cut at a character boundary; reports whether anything was removed.
fn cut(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Halve until the text fits as JSON, where an escape takes up to six bytes.
fn cut_json(text: &mut String, max: usize) {
    while json_size(text) > max {
        cut(text, text.len() / 2);
    }
}

fn json_size(value: &impl Serialize) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("item fields are JSON-serializable");
    counter.0
}

/// Where the next page resumes: inside or after one native record.
///
/// `remaining` counts the record's parts not returned yet, from its oldest.
/// A record that gains parts at its newest end therefore repeats nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Position {
    /// Native cursor of the page that holds `record`; `None` is the newest page.
    #[serde(rename = "c")]
    pub(super) cursor: Option<String>,
    #[serde(rename = "r")]
    pub(super) record: String,
    #[serde(rename = "n")]
    pub(super) remaining: usize,
    /// The oldest turn listed so far. Its items can go on over later pages,
    /// which know less about how it ended and leave it out.
    #[serde(rename = "t", default, skip_serializing_if = "Option::is_none")]
    pub(super) listed_turn: Option<String>,
}

impl Position {
    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("position is JSON-serializable"))
    }

    fn decode(token: &str) -> BoxliteResult<Self> {
        let decoded = (token.len() <= MAX_TOKEN_BYTES)
            .then(|| URL_SAFE_NO_PAD.decode(token).ok())
            .flatten()
            .and_then(|json| serde_json::from_slice::<Self>(&json).ok());
        decoded.ok_or_else(invalid_page_token)
    }
}

pub(super) fn invalid_page_token() -> BoxliteError {
    BoxliteError::InvalidArgument(
        "page token is invalid or its position is gone; read again from the newest page".into(),
    )
}

/// A native cursor short enough to travel in a page token.
pub(super) fn carried_cursor(cursor: &str) -> BoxliteResult<String> {
    if cursor.len() > MAX_CURSOR_BYTES {
        return Err(BoxliteError::ResourceExhausted(format!(
            "the agent service returned a page cursor over {MAX_CURSOR_BYTES} bytes"
        )));
    }
    Ok(cursor.to_owned())
}

/// Fills one page from native records given newest first.
pub(super) struct PageBuilder {
    limit: usize,
    resume: Option<Position>,
    items: Vec<AgentItem>,
    bytes: usize,
    last: Option<Position>,
    listed_turn: Option<String>,
    full: bool,
}

impl PageBuilder {
    pub(super) fn new(options: &AgentPageOptions) -> BoxliteResult<Self> {
        let resume = options.position()?;
        Ok(Self {
            limit: options.size()?,
            listed_turn: resume.as_ref().and_then(|at| at.listed_turn.clone()),
            resume,
            items: Vec::new(),
            bytes: 0,
            last: None,
            full: false,
        })
    }

    /// The native cursor to read first.
    pub(super) fn start_cursor(&self) -> Option<&str> {
        self.resume.as_ref()?.cursor.as_deref()
    }

    pub(super) fn is_full(&self) -> bool {
        self.full
    }

    /// Items already on the page, for filling in what older records tell.
    pub(super) fn items_mut(&mut self) -> &mut [AgentItem] {
        &mut self.items
    }

    /// Offer one native record's items, oldest part first. Records before the
    /// resume position are skipped. Returns once the page is full.
    pub(super) fn offer(&mut self, cursor: Option<&str>, record: &str, mut parts: Vec<AgentItem>) {
        let record = bounded_id(record);
        if let Some(resume) = &self.resume {
            if resume.record != record {
                return;
            }
            parts.truncate(resume.remaining);
            self.last = self.resume.take();
        }
        let position = |remaining| Position {
            cursor: cursor.map(str::to_owned),
            record: record.clone().into_owned(),
            remaining,
            listed_turn: None,
        };
        while let Some(mut item) = parts.pop() {
            let bytes = item.fit();
            let fits = self.items.is_empty() || self.bytes + bytes <= MAX_ITEMS_BYTES;
            if self.items.len() == self.limit || !fits {
                self.full = true;
                self.last = Some(position(parts.len() + 1));
                return;
            }
            self.bytes += bytes;
            self.items.push(item);
        }
        self.last = Some(position(0));
        self.full = self.items.len() == self.limit;
    }

    /// Close the page. `more` tells whether older records may exist. Its turns
    /// are `Unknown` until the adapter settles them.
    pub(super) fn finish(self, more: bool) -> BoxliteResult<AgentItemPage> {
        // The resume record never appeared: history changed or the token is foreign.
        if self.resume.is_some() {
            return Err(invalid_page_token());
        }
        let mut turns: Vec<AgentTurnSummary> = Vec::new();
        for id in self.items.iter().filter_map(|item| item.turn_id.as_ref()) {
            let is_listed =
                self.listed_turn.as_ref() == Some(id) || turns.iter().any(|turn| turn.id == *id);
            if !is_listed {
                turns.push(AgentTurnSummary::new(id.clone(), AgentTurnStatus::Unknown));
            }
        }
        let oldest = turns.last().map(|turn| turn.id.clone());
        let listed_turn = oldest.or(self.listed_turn);
        let split = self.last.as_ref().is_some_and(|last| last.remaining > 0);
        let next_page_token = self.last.filter(|_| more || split).map(|position| {
            let position = Position {
                listed_turn,
                ..position
            };
            position.encode()
        });
        Ok(AgentItemPage {
            items: self.items,
            turns,
            next_page_token,
        })
    }
}

impl AgentItemPage {
    /// List the messages that still wait, given next to run first. A message
    /// over the bound is cut; those behind it are left out.
    pub(super) fn list_queued<'a>(&mut self, inputs: impl Iterator<Item = (&'a str, &'a str)>) {
        let mut queued = Vec::new();
        let mut room = MAX_QUEUED_BYTES;
        for (id, text) in inputs.take(MAX_QUEUED) {
            let mut text = text.to_owned();
            cut(&mut text, MAX_FIELD_BYTES);
            cut_json(&mut text, MAX_QUEUED_BYTES / 2);
            let turn = AgentTurnSummary {
                text: Some(text),
                ..AgentTurnSummary::new(bounded_id(id).into_owned(), AgentTurnStatus::Queued)
            };
            let bytes = json_size(&turn);
            if bytes > room {
                break;
            }
            room -= bytes;
            queued.push(turn);
        }
        self.turns.splice(0..0, queued.into_iter().rev());
    }

    /// Known turns that hold an unfinished item on this page.
    pub(super) fn unfinished_turns(&self) -> HashSet<String> {
        self.items
            .iter()
            .filter(|item| !item.is_final())
            .filter_map(|item| item.turn_id.clone())
            .collect()
    }

    /// Nothing will finish an item whose turn is over, so report it `failed`.
    /// `turns` must have ended before this page was read.
    pub(super) fn fail_unfinished(&mut self, turns: &HashSet<String>) {
        for item in &mut self.items {
            let has_ended = item.turn_id.as_ref().is_some_and(|id| turns.contains(id));
            if has_ended && !item.is_final() {
                item.status = AgentItemStatus::Failed;
            }
        }
    }
}

#[cfg(test)]
mod tests;
