use super::*;
use capacity::Prefix;

impl Tx<'_> {
    pub fn event(&mut self, i: &OperationSubmission, r: Resources, occupy: bool) -> Result<u64> {
        let s = &mut self.stats;
        let sign = if occupy { 1_i64 } else { -1 };
        let kind = if occupy { "OCCUPY" } else { "RELEASE" };
        let at = now();
        let (allocated,seq,process)=self.conn.query_row(
            "UPDATE host_meta SET event_seq=event_seq+1,allocated_cpu_milli=allocated_cpu_milli+?1*?2,
             allocated_mem_mib=allocated_mem_mib+?1*?3,allocated_disk_bytes=allocated_disk_bytes+?1*?4
             RETURNING allocated_cpu_milli,allocated_mem_mib,allocated_disk_bytes,event_seq,runner_process_id",
            params![sign,r.cpu_milli,r.mem_mib,r.disk_bytes],|row|Ok((resources(row,0)?,row.get::<_,u64>(3)?,row.get::<_,String>(4)?)))?;
        // Logical payload bytes: fixed-width numeric fields plus the stored text.
        let bytes = (7 * 8
            + process.len()
            + kind.len()
            + i.org_id.len()
            + i.operation_id.len()
            + i.hold_id.len()
            + i.box_id.len()) as u64;
        self.conn.execute(
            "INSERT INTO capacity_event VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                seq,
                process,
                kind,
                i.org_id,
                i.operation_id,
                i.attempt_no,
                i.hold_id,
                i.box_id,
                r.cpu_milli,
                r.mem_mib,
                r.disk_bytes,
                bytes,
                at
            ],
        )?;
        s.event_seq = seq;
        s.allocated = allocated;
        s.event_bytes += bytes;
        if s.oldest_event == 0 {
            s.oldest_event = at;
        }
        Ok(seq)
    }
    pub(super) fn refresh_events(&mut self) -> Result<()> {
        (self.stats.event_bytes,self.stats.oldest_event)=self.conn.query_row("SELECT coalesce(sum(event_bytes),0),coalesce(min(created_at_ms),0) FROM capacity_event",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        Ok(())
    }
    // The journal writer orders epoch changes with prefix deletion. Submit
    // carries only a position and cannot authorize a change of ledger.
    // TODO(recovery): fence old ACKs before promotion. Until Runner learns
    // the new epoch, a delayed ACK can prune events the replica never saw.
    // If applied_through falls below acked_seq, the API must rebuild this
    // host's ledger; replay starts after the deleted prefix.
    pub fn position(&mut self, epoch: u64, position: Option<CapacityPosition>) -> Result<bool> {
        let s = &mut self.stats;
        if epoch > cp_contracts::types::MAX_LUA || (epoch != 0 && epoch < s.ledger_epoch) {
            return Ok(false);
        }
        s.ledger_epoch = s.ledger_epoch.max(epoch);
        let Some(pos) = position else {
            return Ok(false);
        };
        if pos.ledger_epoch == 0
            || pos.ledger_epoch != s.ledger_epoch
            || s.stream_epoch != pos.stream_epoch
            || pos.acked_seq <= s.acked_seq
            || pos.acked_seq > s.event_seq
            || s.fault == Some("event_log_gap")
        {
            return Ok(false);
        }
        self.conn
            .execute("UPDATE host_meta SET acked_seq=?", [pos.acked_seq])?;
        let mut stmt = self
            .conn
            .prepare("DELETE FROM capacity_event WHERE seq<=? RETURNING event_bytes")?;
        let mut rows = stmt.query([pos.acked_seq])?;
        while let Some(row) = rows.next()? {
            s.event_bytes -= row.get::<_, u64>(0)?;
        }
        s.acked_seq = pos.acked_seq;
        s.oldest_event = self
            .conn
            .query_row(
                "SELECT created_at_ms FROM capacity_event ORDER BY seq LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        Ok(true)
    }
    pub fn prefix(
        &mut self,
        host: &str,
        mode: Prefix,
        mut budget: usize,
    ) -> Result<Vec<CapacityEvent>> {
        let s = &mut self.stats;
        let mut stmt=self.conn.prepare("SELECT seq,runner_process_id,kind,org_id,operation_id,attempt_no,hold_id,box_id,cpu_milli,mem_mib,disk_bytes
            FROM capacity_event WHERE seq>? ORDER BY seq LIMIT ?")?;
        // A concurrent PollRunner or Submit may have advanced the journal
        // after the reporter scheduled its probe. Resume batching immediately.
        let limit = match mode {
            Prefix::Attach => 16,
            Prefix::Probe { acked_seq } if acked_seq == s.acked_seq => 1,
            Prefix::Report | Prefix::Probe { .. } => 512,
        };
        let mut rows = stmt.query(params![s.acked_seq, limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let seq = row.get(0)?;
            if seq != s.acked_seq + 1 + out.len() as u64 {
                break;
            }
            let event = CapacityEvent {
                runner_id: host.into(),
                ledger_epoch: s.ledger_epoch,
                stream_epoch: s.stream_epoch,
                event_seq: seq,
                runner_process_id: row.get(1)?,
                kind: if row.get::<_, String>(2)? == "OCCUPY" {
                    CapacityEventKind::Occupy
                } else {
                    CapacityEventKind::Release
                } as i32,
                org_id: row.get(3)?,
                operation_id: row.get(4)?,
                attempt_no: row.get(5)?,
                hold_id: row.get(6)?,
                box_id: row.get(7)?,
                resources: Some(resources(row, 8)?),
            };
            // Both repeated tags (3 and 5) occupy one byte. Never skip an
            // event: the next batch starts at the first unacknowledged seq.
            let size = event.encoded_len();
            let cost = 1 + prost::length_delimiter_len(size) + size;
            if cost > budget {
                break;
            }
            budget -= cost;
            out.push(event);
        }
        if matches!(mode, Prefix::Attach)
            && let Some(last) = out.last()
        {
            s.attached = last.event_seq;
            self.conn
                .execute("UPDATE host_meta SET last_attached_seq=?", [s.attached])?;
        }
        Ok(out)
    }
}
