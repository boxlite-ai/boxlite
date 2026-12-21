//! Reconciliation scans are read-only and do not pin a SQLite transaction across RPCs.
use std::collections::VecDeque;

use super::*;

const SCAN_LIMIT: u32 = 512;
const CURSOR_LIMIT: usize = 1024;

#[derive(Clone, Copy, PartialEq)]
struct Position {
    after: u64,
    through: u64,
}

#[derive(Default)]
pub(super) struct Cursors(VecDeque<(String, Position)>);

impl Cursors {
    // Process-local tokens are automatically invalid after a host/stream change
    // or restart. Replaying a page can reuse its token without growing the cache.
    fn remember(&mut self, position: Position) -> String {
        if let Some((token, _)) = self.0.iter().find(|(_, p)| *p == position) {
            return token.clone();
        }
        if self.0.len() == CURSOR_LIMIT {
            self.0.pop_front();
        }
        let token = Uuid::new_v4().simple().to_string();
        self.0.push_back((token.clone(), position));
        token
    }

    fn resolve(&self, token: &str) -> Result<Position> {
        self.0
            .iter()
            .find_map(|(key, position)| (key == token).then_some(*position))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "stale inventory cursor"))
    }
}

impl Store {
    pub(crate) fn inventory(&mut self, request: InventoryRequest) -> Result<InventoryPage> {
        if !(1..=SCAN_LIMIT).contains(&request.limit) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut position = match request.cursor {
            None => Position {
                after: 0,
                through: self.progress()?.event_seq,
            },
            Some(token) => self.cursors.resolve(&token)?,
        };
        let s = &self.settings;
        let mut page = InventoryPage {
            runner_id: s.runner_id.clone(),
            host_epoch: s.host_epoch,
            stream_epoch: s.stream_epoch,
            ..Default::default()
        };
        // Allow for the cursor, enclosing Reply, field lengths and RPC identifier.
        let mut bytes = page.encoded_len() + 64;
        let mut stmt = self
            .db
            .prepare_cached(
                "SELECT accepted_seq, binding, kind, instance, run_epoch, stopped
               FROM attempts
              WHERE accepted_seq>? AND accepted_seq<=? AND ack IS NOT NULL
                AND (kind IS NULL OR kind='STARTED')
              ORDER BY accepted_seq LIMIT ?",
            )
            .map_err(db)?;
        let mut rows = stmt
            .query(params![position.after, position.through, SCAN_LIMIT + 1])
            .map_err(db)?;
        let mut scanned = 0;
        while let Some(row) = rows.next().map_err(db)? {
            if scanned == SCAN_LIMIT || page.entries.len() == request.limit as usize {
                page.next_cursor = Some(self.cursors.remember(position));
                break;
            }
            let accepted_seq: u64 = row.get(0).map_err(db)?;
            let raw: Vec<u8> = row.get(1).map_err(db)?;
            let reservation = ReservationRef::decode(raw.as_slice()).map_err(|_| invalid())?;
            if reservation.runner_id != s.runner_id
                || reservation.stream_epoch != s.stream_epoch
                || accepted_seq <= position.after
            {
                return Err(invalid());
            }
            let stopped: bool = row.get(5).map_err(db)?;
            let kind: Option<String> = row.get(2).map_err(db)?;
            let instance_id: Option<String> = row.get(3).map_err(db)?;
            let run_epoch: Option<u64> = row.get(4).map_err(db)?;
            let state = match (kind.as_deref(), stopped, &instance_id, run_epoch) {
                (None, false, None, None) => "ACK",
                (Some("STARTED"), false, Some(_), Some(_)) => "STARTED",
                (Some("STARTED"), true, Some(_), Some(_)) => "STOPPED",
                _ => return Err(invalid()),
            };
            scanned += 1;
            if stopped && reservation.requested.ok_or_else(invalid)?.disk_bytes == 0 {
                position.after = accepted_seq;
                continue;
            }
            let entry = InventoryEntry {
                reservation: Some(reservation),
                accepted_seq,
                state: state.into(),
                instance_id,
                run_epoch,
            };
            bytes += entry.encoded_len() + 6;
            if bytes > s.rpc.frame_bytes {
                if page.entries.is_empty() {
                    return Err(invalid());
                }
                page.next_cursor = Some(self.cursors.remember(position));
                break;
            }
            position.after = accepted_seq;
            page.entries.push(entry);
        }
        Ok(page)
    }
}
