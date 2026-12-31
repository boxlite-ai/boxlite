//! Acknowledgements are hints for a single live journal. Only the operation's
//! own terminal proof can release a waiter.
use super::{CapacityEvent, CapacityPosition, CapacityStore, Host};
use crate::{ResultOf, UNKNOWN};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::terminal::Batch;

#[derive(Hash, PartialEq, Eq)]
struct Key {
    runner: String,
    process: String,
    ledger: u64,
    stream: u64,
}

#[derive(Default, Clone)]
pub(crate) struct Journals(Arc<Mutex<HashMap<Key, Weak<Journal>>>>);

impl Journals {
    pub fn session(&self, host: &Host) -> Arc<Journal> {
        self.get(&host.id, &host.process, host.position)
    }

    pub(super) fn get(
        &self,
        runner: &str,
        process: &str,
        position: CapacityPosition,
    ) -> Arc<Journal> {
        let key = Key {
            runner: runner.into(),
            process: process.into(),
            ledger: position.ledger_epoch,
            stream: position.stream_epoch,
        };
        let mut live = self.0.lock().unwrap();
        if let Some(journal) = live.get(&key).and_then(Weak::upgrade) {
            return journal;
        }
        if live.len() == live.capacity() {
            live.retain(|_, v| v.strong_count() > 0);
        }
        let journal = Arc::new(Journal::default());
        live.insert(key, Arc::downgrade(&journal));
        journal
    }
}

#[derive(Default)]
pub(crate) struct Journal {
    pub(super) through: watch::Sender<u64>,
    pub(super) current: Mutex<Weak<Batch>>,
}

impl Journal {
    pub fn through(&self) -> u64 {
        *self.through.borrow()
    }

    pub(crate) fn advance(&self, seq: u64) {
        self.through.send_if_modified(|current| {
            if seq <= *current {
                return false;
            }
            *current = seq;
            true
        });
    }
}

/// One PollRunner response can carry results for many operations. All share
/// this exact prefix. Retain partial progress only while the delivery lives.
#[derive(Default)]
pub(crate) struct Attached {
    events: Vec<CapacityEvent>,
    applied: AsyncMutex<Option<u64>>,
}

impl Attached {
    pub fn new(events: Vec<CapacityEvent>) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub async fn apply(&self, store: &CapacityStore, host: &Host, seq: u64) -> ResultOf<u64> {
        let mut applied = self.applied.lock().await;
        if let Some(through) = *applied {
            // A newly recorded Create can unblock exactly the first gap.
            // Other gaps remain recoverable from the independent report.
            if through >= self.events.last().ok_or(UNKNOWN)?.event_seq
                || (seq != 0 && seq != through.saturating_add(1))
            {
                return Ok(through);
            }
        }
        let position = store
            .apply(
                &host.id,
                &host.process,
                host.position.ledger_epoch,
                host.position.stream_epoch,
                &self.events,
            )
            .await?;
        *applied = Some(position.acked_seq);
        Ok(position.acked_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_fences_and_lifetime_match_one_journal() {
        let journals = Journals::default();
        let position = CapacityPosition {
            ledger_epoch: 1,
            stream_epoch: 1,
            acked_seq: 3,
        };
        let live = journals.get("r", "p", position);
        live.advance(19);
        live.advance(12);
        assert_eq!(journals.get("r", "p", position).through(), 19);
        assert_eq!(journals.get("r", "q", position).through(), 0);
        assert_eq!(journals.get("s", "p", position).through(), 0);
        assert_eq!(
            journals
                .get(
                    "r",
                    "p",
                    CapacityPosition {
                        stream_epoch: 2,
                        ..position
                    }
                )
                .through(),
            0
        );
        assert_eq!(
            journals
                .get(
                    "r",
                    "p",
                    CapacityPosition {
                        ledger_epoch: 2,
                        ..position
                    }
                )
                .through(),
            0
        );
        drop(live);
        assert_eq!(journals.get("r", "p", position).through(), 0);
    }
}
