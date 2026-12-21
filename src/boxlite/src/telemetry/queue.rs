//! One sender owns the ordered outbox. The disk copy is read once on startup.
//! In-flight entries are removed from the ready list until the HTTP result arrives.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use uuid::Uuid;

use super::{
    ENDPOINT,
    event::{Context, Event, Payload},
};

const MAX_EVENTS: usize = 50;
const MAX_BYTES: usize = 64 * 1024;
const CAPACITY: usize = 2048;
const ATTEMPTS: u8 = 5;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Pending {
    // Local routing only. Entries without an override belong to the default receiver.
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    pub context: Context,
    pub event: Event,
    pub attempts: u8,
    // Each half of a 413 response must stay isolated even across a restart.
    pub group: Option<Uuid>,
}

impl Pending {
    pub fn new(context: Context, event: Event, endpoint: &str) -> Self {
        Self {
            endpoint: (endpoint != ENDPOINT).then(|| endpoint.to_owned()),
            context,
            event,
            attempts: 0,
            group: None,
        }
    }

    pub fn id(&self) -> Uuid {
        self.event.event_id
    }

    fn destination(&self) -> &str {
        self.endpoint.as_deref().unwrap_or(ENDPOINT)
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub(super) struct Backoff {
    pub until_ms: i64,
    pub failures: u32,
}

impl Backoff {
    fn pause(&mut self, now: DateTime<Utc>, retry_after: Option<u64>) {
        let delay = retry_after
            .map(|seconds| seconds.saturating_mul(1_000))
            .unwrap_or_else(|| {
                let base = 5_000_u64 << self.failures.min(6);
                (base + rand::random_range(0..=base / 4)).min(300_000)
            });
        self.failures = self.failures.saturating_add(1);
        self.until_ms = now.timestamp_millis().saturating_add_unsigned(delay);
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    Accepted,
    Discard,
    Split,
    Retry(Option<u64>),
}

#[derive(Default)]
pub(super) struct Queue {
    pub ready: VecDeque<Pending>,
    pub backoff: Backoff,
}

#[derive(Default)]
pub(super) struct Changes {
    pub forget: bool,
    pub insert: Vec<Pending>,
    pub update: Vec<Pending>,
    pub delete: Vec<Uuid>,
    pub backoff: Option<Backoff>,
}

pub(super) struct Batch {
    pub entries: Vec<Pending>,
    pub body: Vec<u8>,
}

impl Queue {
    pub fn push(&mut self, entry: Pending, in_flight: usize, changes: &mut Changes) {
        if self.ready.len() + in_flight >= CAPACITY
            && let Some(oldest) = self.ready.pop_front()
        {
            changes.delete.push(oldest.id());
        }
        changes.insert.push(entry.clone());
        self.ready.push_back(entry);
    }

    pub fn expire(&mut self, now: DateTime<Utc>, changes: &mut Changes) {
        let cutoff = now - chrono::Duration::hours(24);
        self.ready.retain(|item| {
            if item.event.timestamp <= cutoff || item.attempts >= ATTEMPTS {
                changes.delete.push(item.id());
                false
            } else {
                true
            }
        });
    }

    pub fn take_batch(&mut self, endpoint: &str, changes: &mut Changes) -> Option<Batch> {
        let index = self
            .ready
            .iter()
            .position(|item| item.destination() == endpoint)?;
        let first = &self.ready[index];
        let mut entries: Vec<_> = self
            .ready
            .iter()
            .skip(index)
            .filter(|item| {
                item.destination() == endpoint
                    && item.context == first.context
                    && item.group == first.group
            })
            .take(MAX_EVENTS)
            .cloned()
            .collect();
        let body = loop {
            let payload = Payload {
                context: &first.context,
                events: entries.iter().map(|item| &item.event).collect(),
            };
            let encoded = serde_json::to_vec(&payload).ok()?;
            if encoded.len() <= MAX_BYTES {
                break encoded;
            }
            entries.pop();
            if entries.is_empty() {
                changes.delete.push(first.id());
                self.ready.remove(index);
                return None;
            }
        };
        let mut selected = entries.iter().peekable();
        self.ready.retain(|item| {
            if selected.peek().is_some_and(|next| next.id() == item.id()) {
                selected.next();
                false
            } else {
                true
            }
        });
        for item in &mut entries {
            item.attempts += 1;
            if let Some(new) = changes.insert.iter_mut().find(|new| new.id() == item.id()) {
                new.attempts = item.attempts;
            } else {
                changes.update.push(item.clone());
            }
        }
        Some(Batch { entries, body })
    }

    pub fn finish(
        &mut self,
        mut entries: Vec<Pending>,
        outcome: Outcome,
        now: DateTime<Utc>,
        changes: &mut Changes,
    ) {
        match outcome {
            Outcome::Accepted => {
                self.backoff = Backoff::default();
                changes.backoff = Some(self.backoff);
                changes.delete.extend(entries.iter().map(Pending::id));
                return;
            }
            Outcome::Split if entries.len() > 1 => {
                let half = entries.len() / 2;
                let (left, right) = entries.split_at_mut(half);
                for group in [left, right] {
                    let id = group[0].id();
                    for entry in group {
                        entry.group = Some(id);
                        changes.update.push(entry.clone());
                    }
                }
            }
            Outcome::Discard | Outcome::Split => {
                if outcome == Outcome::Split {
                    tracing::debug!(status = 413, count = 1, "Telemetry event too large");
                }
                changes.delete.extend(entries.iter().map(Pending::id));
                return;
            }
            Outcome::Retry(retry_after) => {
                self.backoff.pause(now, retry_after);
                changes.backoff = Some(self.backoff);
            }
        }
        for entry in entries.into_iter().rev() {
            self.ready.push_front(entry);
        }
        self.expire(now, changes);
    }
}
