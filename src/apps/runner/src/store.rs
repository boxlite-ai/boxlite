mod inventory;
use super::{Progress, Settings};
use cp_contracts::rpc::*;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

type Result<T> = io::Result<T>;

pub(crate) struct Store {
    cursors: inventory::Cursors,
    db: Connection,
    settings: Settings,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Runner record or binding",
    )
}

fn db(_: rusqlite::Error) -> io::Error {
    io::Error::other("SQLite persistence failure")
}

fn status(r: &ReservationRef, kind: &str) -> Event {
    Event {
        org_id: r.org_id.clone(),
        operation_id: r.operation_id.clone(),
        attempt_no: r.attempt_no,
        status: kind.to_owned(),
        ..Default::default()
    }
}

fn result(r: &ReservationRef, kind: &str, at: u64) -> RunnerResult {
    RunnerResult {
        result_id: Uuid::new_v4().to_string(),
        operation_id: r.operation_id.clone(),
        attempt_no: r.attempt_no,
        hold_id: r.hold_id.clone(),
        org_id: r.org_id.clone(),
        box_id: r.box_id.clone(),
        runner_id: r.runner_id.clone(),
        host_epoch: r.host_epoch,
        kind: kind.to_owned(),
        instance_id: (kind == "STARTED").then(|| Uuid::new_v4().to_string()),
        run_epoch: (kind == "STARTED").then_some(1),
        error_code: match kind {
            "FAILED" => Some("startup_failed".into()),
            "REJECTED" => Some("admission_denied".into()),
            _ => None,
        },
        occurred_at_ms: at,
        wire_version: 1,
    }
}

fn append(
    tx: &Transaction<'_>,
    r: &ReservationRef,
    kind: CapacityKind,
    amount: Resources,
) -> Result<u64> {
    let sign = if kind == CapacityKind::Accept { 1 } else { -1 };
    // STRICT integer columns prevent SQLite silently coercing an overflow to REAL.
    let seq = tx
        .query_row(
            "UPDATE host SET seq=seq+1, cpu=cpu+?1*?4, memory=memory+?2*?4,
        disk=disk+?3*?4 RETURNING seq",
            params![amount.cpu_milli, amount.memory_mib, amount.disk_bytes, sign],
            |row| row.get(0),
        )
        .map_err(db)?;
    let event = CapacityEvent {
        event_seq: seq,
        operation_id: r.operation_id.clone(),
        attempt_no: r.attempt_no,
        hold_id: r.hold_id.clone(),
        box_id: r.box_id.clone(),
        kind: kind as i32,
        resources: Some(amount),
        org_id: r.org_id.clone(),
        origin_host_epoch: r.host_epoch,
        origin_ledger_epoch: r.ledger_epoch,
    };
    tx.execute(
        "INSERT INTO capacity VALUES (?, ?)",
        params![seq, event.encode_to_vec()],
    )
    .map_err(db)?;
    Ok(seq)
}

fn existing(conn: &Connection, item: &Item, strict: bool) -> Result<Option<Vec<Event>>> {
    let r = item.reservation.as_ref().ok_or_else(invalid)?;
    let mut stmt = conn
        .prepare(
            "SELECT binding, fingerprint, ack, accepted_seq, terminal, kind, expires, context, digest
        FROM attempts WHERE org=? AND op=? AND attempt=?",
        )
        .map_err(db)?;
    let mut rows = stmt
        .query(params![r.org_id, r.operation_id, r.attempt_no])
        .map_err(db)?;
    let Some(row) = rows.next().map_err(db)? else {
        return Ok(None);
    };
    let binding: Vec<u8> = row.get(0).map_err(db)?;
    let hash: String = row.get(1).map_err(db)?;
    if binding != r.encode_to_vec()
        || (strict && row.get::<_, Vec<u8>>(7).map_err(db)? != item.payload)
        || ((strict || !item.request_hash.is_empty()) && hash != item.request_hash)
    {
        return Ok(Some(vec![status(r, "CONFLICT")]));
    }
    let mut events = vec![];
    if let Some(raw) = row.get::<_, Option<Vec<u8>>>(2).map_err(db)? {
        events.push(Event {
            result_bytes: raw,
            event_seq: row.get(3).map_err(db)?,
            ..status(r, "ACK")
        });
    }
    if let Some(kind) = row.get::<_, Option<String>>(5).map_err(db)? {
        let raw: Option<Vec<u8>> = row.get(4).map_err(db)?;
        if let Some(raw) = raw
            && now() < row.get(6).map_err(db)?
        {
            if row.get::<_, Vec<u8>>(8).map_err(db)? != Sha256::digest(&raw)[..] {
                return Err(invalid());
            }
            events.push(Event {
                result_bytes: raw,
                ..status(r, &kind)
            });
        } else {
            events.push(status(r, "EXPIRED"));
        }
    }
    Ok(Some(events))
}

impl Store {
    pub(crate) fn open(path: &Path, settings: Settings) -> Result<Self> {
        let conn = Connection::open(path).map_err(db)?;
        conn.execute_batch(include_str!("schema.sql")).map_err(db)?;
        let journal: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(db)?;
        let sync: u32 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .map_err(db)?;
        if journal != "wal" || sync != 2 {
            return Err(invalid());
        }
        conn.execute(
            "INSERT OR IGNORE INTO host(id,runner,stream,rev) VALUES (1,?,?,?)",
            params![
                settings.runner_id,
                settings.stream_epoch,
                settings.control_rev
            ],
        )
        .map_err(db)?;
        let valid: bool = conn
            .query_row(
                "SELECT runner=? AND stream=? FROM host",
                params![settings.runner_id, settings.stream_epoch],
                |row| row.get(0),
            )
            .map_err(db)?;
        if !valid {
            return Err(invalid());
        }
        Ok(Self {
            db: conn,
            settings,
            cursors: inventory::Cursors::default(),
        })
    }

    pub(crate) fn control(&mut self, control: Control) -> Result<bool> {
        if control.runner_id != self.settings.runner_id
            || control.host_epoch != self.settings.host_epoch
        {
            return Ok(false);
        }
        self.db
            .execute(
                "UPDATE host SET rev=?1, draining=?2 WHERE rev<?1 OR (rev=?1 AND draining=?2)",
                params![control.control_rev, control.draining],
            )
            .map(|n| n == 1)
            .map_err(db)
    }

    pub(crate) fn admit(&mut self, item: &Item) -> Result<(Vec<Event>, bool)> {
        let r = item.reservation.as_ref().ok_or_else(invalid)?;
        let tx = self.db.transaction().map_err(db)?;
        if let Some(events) = existing(&tx, item, true)? {
            return Ok((events, false));
        }
        let allowed: bool = tx
            .query_row(
                "SELECT rev=? AND draining=0 FROM host",
                [item.control_rev],
                |row| row.get(0),
            )
            .map_err(db)?;
        let s = &self.settings;
        let accepted = allowed
            && !item.request_hash.is_empty()
            && !r.org_id.is_empty()
            && !r.operation_id.is_empty()
            && r.attempt_no != 0
            && !r.box_id.is_empty()
            && !r.hold_id.is_empty()
            && r.runner_id == s.runner_id
            && r.region_id == s.region_id
            && r.host_epoch == s.host_epoch
            && r.ledger_epoch == s.ledger_epoch
            && r.stream_epoch == s.stream_epoch
            && r.policy_version > 0
            && r.requested
                .is_some_and(|v| v.cpu_milli > 0 && v.memory_mib > 0)
            && r.startup_estimate.is_some()
            && item
                .required_caps
                .iter()
                .all(|cap| s.capabilities.contains(cap));
        let seq = if accepted {
            append(
                &tx,
                r,
                CapacityKind::Accept,
                r.requested.ok_or_else(invalid)?,
            )?
        } else {
            0
        };
        let at = now();
        let receipt = result(r, if accepted { "ACK" } else { "REJECTED" }, at);
        let raw = receipt.encode_to_vec();
        tx.execute(
            "INSERT INTO attempts(org,op,attempt,box,binding,fingerprint,context,ack,accepted_seq)
            VALUES(?,?,?,?,?,?,?,?,?)",
            params![
                r.org_id,
                r.operation_id,
                r.attempt_no,
                r.box_id,
                r.encode_to_vec(),
                item.request_hash,
                item.payload,
                accepted.then_some(&raw),
                seq
            ],
        )
        .map_err(db)?;
        if !accepted {
            Self::terminal(&tx, &receipt, &raw, s.ttl.as_millis() as u64)?;
        }
        tx.commit().map_err(db)?;
        Ok((
            vec![Event {
                result_bytes: raw,
                event_seq: seq,
                ..status(r, &receipt.kind)
            }],
            accepted,
        ))
    }

    fn terminal(tx: &Transaction<'_>, receipt: &RunnerResult, raw: &[u8], ttl: u64) -> Result<()> {
        let n = tx
            .execute(
                "UPDATE attempts SET terminal=?,kind=?,expires=?,result_id=?,digest=?,instance=?,
            run_epoch=?,written=? WHERE org=? AND op=? AND attempt=? AND kind IS NULL",
                params![
                    raw,
                    receipt.kind,
                    receipt
                        .occurred_at_ms
                        .checked_add(ttl)
                        .ok_or_else(invalid)?,
                    receipt.result_id,
                    &Sha256::digest(raw)[..],
                    receipt.instance_id,
                    receipt.run_epoch,
                    receipt.occurred_at_ms,
                    receipt.org_id,
                    receipt.operation_id,
                    receipt.attempt_no
                ],
            )
            .map_err(db)?;
        if n != 1 {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, r: &ReservationRef, failed: bool) -> Result<Event> {
        let tx = self.db.transaction().map_err(db)?;
        let receipt = result(r, if failed { "FAILED" } else { "STARTED" }, now());
        if failed {
            append(
                &tx,
                r,
                CapacityKind::Release,
                r.requested.ok_or_else(invalid)?,
            )?;
        }
        let raw = receipt.encode_to_vec();
        Self::terminal(&tx, &receipt, &raw, self.settings.ttl.as_millis() as u64)?;
        tx.commit().map_err(db)?;
        Ok(Event {
            result_bytes: raw,
            ..status(r, &receipt.kind)
        })
    }

    pub(crate) fn get(&mut self, item: &Item) -> Result<Event> {
        let r = item.reservation.as_ref().ok_or_else(invalid)?;
        Ok(existing(&self.db, item, false)?
            .and_then(|mut v| v.pop())
            .unwrap_or_else(|| status(r, "UNKNOWN")))
    }

    pub(crate) fn cleanup(&mut self) -> Result<usize> {
        self.db
            .execute(
                "UPDATE attempts SET terminal=NULL WHERE terminal IS NOT NULL AND expires<=?",
                [now()],
            )
            .map_err(db)
    }

    pub(crate) fn progress(&mut self) -> Result<Progress> {
        self.db
            .query_row(
                "SELECT seq,acked,cpu,memory,disk,rev,draining FROM host",
                [],
                |r| {
                    Ok(Progress {
                        event_seq: r.get(0)?,
                        acked_seq: r.get(1)?,
                        allocated: Resources {
                            cpu_milli: r.get(2)?,
                            memory_mib: r.get(3)?,
                            disk_bytes: r.get(4)?,
                        },
                        control_rev: r.get(5)?,
                        draining: r.get(6)?,
                    })
                },
            )
            .map_err(db)
    }

    pub(crate) fn batch(&mut self, limit: usize) -> Result<CapacityBatch> {
        let s = &self.settings;
        let mut stmt = self
            .db
            .prepare("SELECT event FROM capacity ORDER BY seq LIMIT ?")
            .map_err(db)?;
        let rows = stmt
            .query_map([limit], |row| row.get::<_, Vec<u8>>(0))
            .map_err(db)?;
        let events = rows
            .map(|row| CapacityEvent::decode(row.map_err(db)?.as_slice()).map_err(|_| invalid()))
            .collect::<Result<Vec<_>>>()?;
        Ok(CapacityBatch {
            runner_id: s.runner_id.clone(),
            host_epoch: s.host_epoch,
            ledger_epoch: s.ledger_epoch,
            stream_epoch: s.stream_epoch,
            events,
        })
    }

    pub(crate) fn confirm(&mut self, ack: CapacityAck) -> Result<bool> {
        let s = &self.settings;
        if ack.runner_id != s.runner_id
            || ack.host_epoch != s.host_epoch
            || ack.stream_epoch != s.stream_epoch
            || ack.ledger_epoch != s.ledger_epoch
        {
            return Ok(false);
        }
        let tx = self.db.transaction().map_err(db)?;
        if tx
            .execute(
                "UPDATE host SET acked=?1 WHERE acked<?1 AND ?1<=seq",
                [ack.applied_through],
            )
            .map_err(db)?
            == 0
        {
            return Ok(false);
        }
        tx.execute("DELETE FROM capacity WHERE seq<=?", [ack.applied_through])
            .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(true)
    }

    pub(crate) fn operate(&mut self, item: &Item, stop: bool) -> Result<Event> {
        let route = item.route.as_ref().ok_or_else(invalid)?;
        if route.host_epoch != self.settings.host_epoch
            || route.runner_id != self.settings.runner_id
            || route.instance_id.is_none()
            || route.owner_version != 1
            || route.box_version != 1
        {
            return Err(invalid());
        }
        let tx = self.db.transaction().map_err(db)?;
        let row: Option<(Vec<u8>, bool)> = tx
            .query_row(
                "SELECT binding, stopped FROM attempts WHERE
            org=? AND box=? AND instance=? AND run_epoch=? AND kind='STARTED'",
                params![
                    route.org_id,
                    route.box_id,
                    route.instance_id,
                    route.run_epoch
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db)?;
        let (binding, stopped) = row.ok_or_else(invalid)?;
        let r = ReservationRef::decode(binding.as_slice()).map_err(|_| invalid())?;
        let mut event = status(&r, if stop { "STOPPED" } else { "EXECUTED" });
        if stop && !stopped {
            tx.execute(
                "UPDATE attempts SET stopped=1 WHERE instance=?",
                [&route.instance_id],
            )
            .map_err(db)?;
            let mut released = r.requested.ok_or_else(invalid)?;
            released.disk_bytes = 0;
            append(&tx, &r, CapacityKind::Release, released)?;
        } else if !stop {
            if stopped {
                return Err(invalid());
            }
            let id = route
                .execution_id
                .as_ref()
                .filter(|s| !s.is_empty())
                .ok_or_else(invalid)?;
            tx.execute(
                "INSERT OR IGNORE INTO executions VALUES (?,?,?)",
                params![route.instance_id, id, item.payload],
            )
            .map_err(db)?;
            event.payload = tx
                .query_row(
                    "SELECT output FROM executions WHERE instance=? AND id=?",
                    params![route.instance_id, id],
                    |r| r.get(0),
                )
                .map_err(db)?;
        }
        tx.commit().map_err(db)?;
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> Item {
        let r = Resources {
            cpu_milli: 1000,
            memory_mib: 256,
            disk_bytes: 128,
        };
        Item {
            reservation: Some(ReservationRef {
                org_id: "org".into(),
                operation_id: id.into(),
                box_id: id.into(),
                attempt_no: 1,
                hold_id: "hold".into(),
                region_id: "us-east5".into(),
                runner_id: "r7".into(),
                host_epoch: 1,
                ledger_epoch: 1,
                stream_epoch: 1,
                policy_version: 1,
                requested: Some(r),
                startup_estimate: Some(r),
            }),
            request_hash: "hash".into(),
            control_rev: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn idle_restart_replays_a_lost_capacity_reply_and_drains_the_tail() -> Result<()> {
        use crate::Runner;
        use cp_rpc::Server;
        use std::{
            sync::{Arc, Mutex},
            time::Duration,
        };
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("backlog.sqlite");
        {
            let mut store = Store::open(&file, Settings::default())?;
            for n in 1..=513 {
                assert!(store.admit(&item(&n.to_string()))?.1);
                if matches!(n, 16 | 17 | 512 | 513) {
                    let piggyback = store.batch(16)?;
                    assert_eq!(piggyback.events.len(), 16);
                    assert_eq!(piggyback.events[15].event_seq, 16);
                    assert_eq!(store.batch(512)?.events.len(), n.min(512));
                }
            }
        }
        let observed = Arc::new(Mutex::new(Vec::new()));
        let calls = observed.clone();
        let api = Server::bind(
            ([127, 0, 0, 1], 0).into(),
            Default::default(),
            move |call| {
                let calls = calls.clone();
                async move {
                    let batch = call.capacity_batch.unwrap();
                    let sequences = batch.events.iter().map(|e| e.event_seq).collect::<Vec<_>>();
                    let applied_through = *sequences.last().unwrap();
                    let mut calls = calls.lock().unwrap();
                    calls.push(sequences);
                    // The API applied the first batch but its acknowledgement never arrived.
                    if calls.len() == 1 {
                        return Ok(Reply::default());
                    }
                    Ok(Reply {
                        capacity_ack: Some(CapacityAck {
                            runner_id: batch.runner_id,
                            host_epoch: batch.host_epoch,
                            ledger_epoch: batch.ledger_epoch,
                            stream_epoch: batch.stream_epoch,
                            applied_through,
                        }),
                        ..Default::default()
                    })
                }
            },
        )
        .await?;
        let runner = Runner::open(
            &file,
            Settings {
                report_to: Some(api.addr()),
                retry: Duration::from_millis(20),
                ..Default::default()
            },
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while runner.progress().await.unwrap().acked_seq < 513 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        runner.shutdown().await;
        api.shutdown().await?;
        let prefix = (1..=512).collect::<Vec<_>>();
        assert_eq!(
            *observed.lock().unwrap(),
            [prefix.clone(), prefix, vec![513]]
        );
        Ok(())
    }

    #[test]
    fn atomic_acceptance_replay_expiry_and_ack_boundaries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("attempts.db");
        let mut store = Store::open(&file, Settings::default())?;
        let a = item("a");
        let b = item("b");
        let r = a.reservation.as_ref().unwrap();
        assert_eq!(store.get(&a)?.status, "UNKNOWN");
        let (ack, start) = store.admit(&a)?;
        assert!(start);
        assert_eq!(ack[0].event_seq, 1);
        assert_eq!(store.get(&a)?.status, "ACK");
        let done = store.finish(r, false)?;
        assert!(store.finish(r, true).is_err());
        assert_eq!(store.progress()?.event_seq, 1);
        drop(store);
        let mut store = Store::open(
            &file,
            Settings {
                host_epoch: 2,
                ..Default::default()
            },
        )?;
        assert_eq!(store.get(&a)?, done);
        let (again, start) = store.admit(&a)?;
        assert!(!start);
        assert_eq!(again, [ack[0].clone(), done]);
        let mut conflicting = a.clone();
        conflicting.request_hash.push('x');
        assert_eq!(store.admit(&conflicting)?.0[0].status, "CONFLICT");
        assert_eq!(store.admit(&b)?.0[0].status, "REJECTED");
        let expired = store
            .db
            .execute("UPDATE attempts SET expires=1 WHERE op='a'", [])
            .map_err(db)?;
        assert_eq!(expired, 1);
        assert_eq!(store.cleanup()?, 1);
        assert_eq!(store.get(&a)?.status, "EXPIRED");
        assert!(!store.admit(&a)?.1);
        assert_eq!(store.progress()?.allocated, r.requested.unwrap());
        assert_eq!(store.batch(16)?.events[0].origin_host_epoch, 1);
        let mut ack = CapacityAck {
            runner_id: "r7".into(),
            host_epoch: 1,
            ledger_epoch: 1,
            stream_epoch: 1,
            applied_through: 1,
        };
        assert!(!store.confirm(ack.clone())?);
        ack.host_epoch = 2;
        assert!(!store.confirm(CapacityAck {
            applied_through: 2,
            ..ack.clone()
        })?);
        assert!(store.confirm(ack.clone())?);
        assert!(!store.confirm(ack)?);
        assert!(store.batch(16)?.events.is_empty());
        assert_eq!(store.get(&a)?.status, "EXPIRED");
        assert_eq!(store.progress()?.acked_seq, 1);
        Ok(())
    }

    #[test]
    fn rejects_late_attempts_and_rolls_back_overflow() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(&tmp.path().join("db"), Settings::default())?;
        let mut large = item("large");
        large
            .reservation
            .as_mut()
            .unwrap()
            .requested
            .as_mut()
            .unwrap()
            .cpu_milli = u64::MAX;
        assert!(store.admit(&large).is_err());
        assert_eq!(store.get(&large)?.status, "UNKNOWN");
        assert_eq!(store.progress()?.event_seq, 0);
        let mut unsupported = item("missing");
        unsupported.required_caps.push("future".into());
        assert_eq!(store.admit(&unsupported)?.0[0].status, "REJECTED");
        let control = Control {
            runner_id: "r7".into(),
            host_epoch: 1,
            control_rev: 2,
            draining: true,
        };
        assert!(store.control(control.clone())?);
        assert!(!store.control(Control {
            draining: false,
            ..control.clone()
        })?);
        assert_eq!(store.admit(&item("late"))?.0[0].status, "REJECTED");
        assert!(store.control(Control {
            draining: false,
            control_rev: 3,
            ..control
        })?);
        let mut late = item("late");
        late.control_rev = 3;
        assert_eq!(store.admit(&late)?.0[0].status, "REJECTED");
        assert_eq!(store.progress()?.event_seq, 0);
        Ok(())
    }
    #[test]
    fn inventory_preserves_pending_and_expired_evidence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("db");
        let mut store = Store::open(&path, Settings::default())?;
        let a = item("a");
        let b = item("b");
        store.admit(&a)?;
        store.admit(&b)?;
        store.finish(b.reservation.as_ref().unwrap(), false)?;
        store
            .db
            .execute("UPDATE attempts SET expires=1 WHERE op='b'", [])
            .map_err(db)?;
        assert_eq!(store.cleanup()?, 1);
        drop(store);
        let mut store = Store::open(
            &path,
            Settings {
                host_epoch: 2,
                ..Default::default()
            },
        )?;
        let page = store.inventory(InventoryRequest {
            limit: 2,
            cursor: None,
        })?;
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.entries[0].state, "ACK");
        assert!(page.entries[0].instance_id.is_none());
        assert_eq!(page.entries[1].state, "STARTED");
        assert!(page.entries[1].instance_id.is_some());
        assert_eq!(store.get(&b)?.status, "EXPIRED");
        assert_eq!(store.progress()?.event_seq, 2);
        Ok(())
    }
}
