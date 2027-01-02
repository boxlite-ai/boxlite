use super::*;
use operation_submission::Payload;
use sha2::{Digest, Sha256};

pub(crate) fn fingerprint(i: &OperationSubmission) -> String {
    // The transport budget, trace and sending authority change across retries.
    let stable = OperationSubmission {
        attempt_no: 0,
        dispatch_token: String::new(),
        hold_id: String::new(),
        deadline_ms: 0,
        traceparent: String::new(),
        ..i.clone()
    };
    format!("{:x}", Sha256::digest(stable.encode_to_vec()))
}

impl Tx<'_> {
    pub fn lookup(&self, i: &OperationSubmission) -> Result<Option<AdmissionReceipt>> {
        let Some((closed,attempt,hash))=self.conn.prepare_cached(
            "SELECT closed_through_attempt,accepted_attempt_no,input_fingerprint FROM operation WHERE org_id=? AND operation_id=?")?.query_row(
            params![i.org_id,i.operation_id],|r|Ok((r.get::<_,u32>(0)?,r.get::<_,Option<u32>>(1)?,r.get::<_,Option<String>>(2)?))
        ).optional()? else {return Ok(None)};
        self.replay(i, closed, attempt, hash)
    }

    fn replay(
        &self,
        i: &OperationSubmission,
        closed: u32,
        attempt: Option<u32>,
        hash: Option<String>,
    ) -> Result<Option<AdmissionReceipt>> {
        if i.attempt_no <= closed {
            return Ok(Some(i.reject(Reject::Closed)));
        }
        let Some(a) = attempt else { return Ok(None) };
        if hash != Some(fingerprint(i)) {
            return Ok(Some(i.reject(Reject::InputConflict)));
        }
        let mut reply = i.receipt(AdmissionOutcome::Duplicate);
        reply.original = self
            .progress(&i.org_id, &i.operation_id, a)?
            .progress
            .map(Box::new);
        Ok(Some(reply))
    }

    // One indexed join for up to 32 operation keys. Reuse the SQL text
    // across batches, parameterize all external input, preserve request order.
    fn history(&self, items: &[OperationSubmission]) -> Result<Vec<Option<AdmissionReceipt>>> {
        if items.len() == 1 {
            return Ok(vec![self.lookup(&items[0])?]);
        }
        let mut replies = vec![None; items.len()];
        const LIMIT: usize = 32;
        static SQL: [std::sync::OnceLock<String>; LIMIT] =
            [const { std::sync::OnceLock::new() }; LIMIT];
        for (chunk, output) in items.chunks(LIMIT).zip(replies.chunks_mut(LIMIT)) {
            let sql = SQL[chunk.len() - 1].get_or_init(|| {
                let keys = (0..chunk.len())
                    .map(|i| format!("({i},?,?)"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(
                    "WITH wanted(idx,org,op) AS (VALUES {keys})
                    SELECT w.idx,o.closed_through_attempt,o.accepted_attempt_no,o.input_fingerprint
                    FROM wanted w CROSS JOIN operation o
                    WHERE o.org_id=w.org AND o.operation_id=w.op"
                )
            });
            let mut query = self.conn.prepare_cached(sql)?;
            let params = chunk.iter().flat_map(|i| [&i.org_id, &i.operation_id]);
            let mut rows = query.query(rusqlite::params_from_iter(params))?;
            while let Some(row) = rows.next()? {
                let idx: usize = row.get(0)?;
                output[idx] = self.replay(&chunk[idx], row.get(1)?, row.get(2)?, row.get(3)?)?;
            }
        }
        Ok(replies)
    }

    /// Only distinct Creates holding every Box claim may use a history
    /// miss directly. All other misses must be rechecked after acquiring it.
    pub fn submit(
        &mut self,
        items: Vec<OperationSubmission>,
        state: &State,
        claimed: bool,
        parents: Vec<tracing::Span>,
    ) -> Result<Vec<Decision>> {
        let lookups: Vec<_> = parents.iter()
            .filter(|span| !span.is_disabled())
            .map(|span| {
                tracing::info_span!(target: "cp.operation", parent: span, "runner.journal.lookup")
            })
            .collect();
        let history = self.history(&items)?;
        drop(lookups);
        items.into_iter().zip(history).zip(parents)
            .map(|((item, prior), parent)| {
                if let Some(reply) = prior {
                    return Ok(Decision::Reply(reply));
                }
                if !claimed {
                    return Ok(Decision::Wait);
                }
                let _accept = tracing::info_span!(target: "cp.operation", parent: &parent, "runner.journal.accept").entered();
                if state.stop.is_cancelled() {
                    return Ok(Decision::Reply(item.reject(Reject::NotAdmitting)));
                }
                self.accept_new(item, &state.cfg, state.physical(), state.runtime_ready_for_admission(), |name| {
                    state.runtime.mint_id(name)
                })
            }).collect()
    }

    pub fn accept(
        &mut self,
        i: OperationSubmission,
        cfg: &Settings,
        physical: Resources,
        ready: bool,
        mint: impl FnOnce(&str) -> String,
    ) -> Result<Decision> {
        if let Some(reply) = self.lookup(&i)? {
            return Ok(Decision::Reply(reply));
        }
        self.accept_new(i, cfg, physical, ready, mint)
    }
    fn accept_new(
        &mut self,
        i: OperationSubmission,
        cfg: &Settings,
        physical: Resources,
        ready: bool,
        mint: impl FnOnce(&str) -> String,
    ) -> Result<Decision> {
        let reject = |why| Ok(Decision::Reply(i.reject(why)));
        let kind = i.kind();
        let launch = matches!(kind, Kind::Create | Kind::Start);
        let state = self.stats.control;
        if launch && i.deadline_ms <= now() {
            return reject(Reject::Expired);
        }
        if state.retiring || (launch && (!ready || state.draining || self.stats.full(cfg))) {
            return reject(Reject::NotAdmitting);
        }
        if launch && !self.stats.has_launch_slot(cfg) {
            return reject(Reject::AdmissionFull);
        }
        if i.required_caps
            .iter()
            .any(|cap| !cfg.registration.capabilities.contains(cap))
        {
            return reject(Reject::CapabilityMissing);
        }
        if self.conn.exists("SELECT 1 FROM operation WHERE box_id=? AND accepted_attempt_no IS NOT NULL AND outcome IS NULL",[&i.box_id])? {
            return Ok(Decision::Wait)
        }
        let mut amount = i.reserved.unwrap_or_default();
        let mut epoch = 1;
        let mut idle_ms = 0;
        let id;
        let mut before = String::new();
        // TODO(scheduling): agree on a host safety limit independent of the
        // Create budget. Start can consume the last slot held for a Create,
        // and Runner cannot see reservations lost during Redis promotion.
        let oversized =
            |r: Resources| physical.cpu_milli <= r.cpu_milli || physical.mem_mib <= r.mem_mib;
        if kind == Kind::Create {
            if oversized(amount) {
                return reject(Reject::PhysicalExceeded);
            }
            if i.hold_id.is_empty() || i.dispatch_token.is_empty() {
                return reject(Reject::TokenInvalid);
            }
            if self.conn.exists("SELECT 1 FROM instance WHERE box_id=?1 UNION ALL SELECT 1 FROM box_tombstone WHERE box_id=?1
                  UNION ALL SELECT 1 FROM cleanup_intent WHERE box_id=?1 AND state!='DONE'",[&i.box_id])? {
                return reject(Reject::VersionMismatch)
            }
            id = mint(&i.box_id);
        } else {
            let Some(Payload::Target(t)) = &i.payload else {
                return reject(Reject::VersionMismatch);
            };
            id = t.instance_id.clone();
            let binding=self.conn.query_row("SELECT state,run_epoch,auto_stop_idle_ms,spec_cpu_milli,spec_mem_mib,
                allocated_cpu_milli,allocated_mem_mib,allocated_disk_bytes FROM instance
                WHERE box_id=? AND instance_id=? AND org_id=? AND owner_version=? AND box_version<?",
                params![i.box_id,id,i.org_id,i.owner_version,i.box_op_seq],
                |r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?,r.get(2)?,resources(r,5)?,Resources{cpu_milli:r.get(3)?,mem_mib:r.get(4)?,disk_bytes:0}))).optional()?;
            if let Some((old, run, idle, current, spec)) = binding {
                before = old;
                idle_ms = idle;
                epoch = run;
                amount = current;
                match kind {
                    Kind::Start => {
                        // A higher Box operation sequence number can still target an earlier run
                        // of this instance. Check before charging the next run.
                        if run != t.run_epoch {
                            return reject(Reject::VersionMismatch);
                        }
                        if matches!(before.as_str(), "PENDING_VERIFY" | "STOPPING") {
                            return Ok(Decision::Wait);
                        }
                        if !matches!(before.as_str(), "STOPPED" | "EXITED") {
                            return reject(Reject::VersionMismatch);
                        }
                        epoch += 1;
                        amount = spec;
                    }
                    Kind::Stop
                        if run != t.run_epoch
                            || !matches!(before.as_str(), "STARTED" | "STOPPED" | "EXITED") =>
                    {
                        return reject(Reject::VersionMismatch);
                    }
                    _ => {}
                }
            } else if kind == Kind::Destroy {
                let pending=self.conn.query_row("SELECT o.run_epoch,c.residual_cpu_milli,c.residual_mem_mib,c.residual_disk_bytes
                    FROM cleanup_intent c JOIN operation o USING(org_id,operation_id)
                    WHERE c.box_id=? AND c.org_id=? AND c.instance_id=? AND c.state!='DONE' AND o.owner_version=? AND o.box_version<?
                    AND NOT EXISTS(SELECT 1 FROM instance WHERE box_id=c.box_id)
                    AND NOT EXISTS(SELECT 1 FROM operation newer WHERE newer.box_id=c.box_id AND newer.box_version>=?5)
                    ORDER BY c.rowid LIMIT 1",params![i.box_id,i.org_id,id,i.owner_version,i.box_op_seq],|r|Ok((r.get(0)?,resources(r,1)?))).optional()?;
                let Some((run, residual)) = pending else {
                    return reject(Reject::VersionMismatch);
                };
                epoch = run;
                amount = residual;
                before = "RESIDUAL".into();
            } else {
                return reject(Reject::VersionMismatch);
            }
            if kind == Kind::Destroy && t.run_epoch != epoch {
                return reject(Reject::VersionMismatch);
            }
        }
        if kind == Kind::Start && oversized(amount) {
            return reject(Reject::PhysicalExceeded);
        }
        let name = match kind {
            Kind::Create => "CREATE",
            Kind::Start => "START",
            Kind::Stop => "STOP",
            Kind::Destroy => "DESTROY",
            _ => return reject(Reject::VersionMismatch),
        };
        let mut receipt = i.receipt(AdmissionOutcome::Accepted);
        let seq = if launch {
            let seq = self.event(&i, amount, true)?;
            receipt.event_seq = seq;
            self.stats.launching += 1;
            self.stats.pending_start.cpu_milli += amount.cpu_milli;
            self.stats.pending_start.mem_mib += amount.mem_mib;
            Some(seq)
        } else {
            None
        };
        // The wire request has no owner yet. The first local binding (including
        // a failed Create's cleanup target) uses the API's initial version.
        let owner = if kind == Kind::Create {
            INITIAL_OWNER_VERSION
        } else {
            i.owner_version
        };
        self.conn.prepare_cached("INSERT INTO operation(org_id,operation_id,kind,box_id,box_version,owner_version,input_fingerprint,input_bytes,
            dispatch_token,hold_id,reserved_cpu_milli,reserved_mem_mib,reserved_disk_bytes,accepted_attempt_no,accepted_seq,accepted_at_ms,
            run_epoch,instance_id,prior_state,closed_through_attempt,closed_at_ms)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,
            coalesce((SELECT closed_through_attempt FROM operation WHERE org_id=?1 AND operation_id=?2),0),
            (SELECT closed_at_ms FROM operation WHERE org_id=?1 AND operation_id=?2))
            ON CONFLICT(org_id,operation_id) DO UPDATE SET kind=excluded.kind,box_id=excluded.box_id,box_version=excluded.box_version,
            owner_version=excluded.owner_version,input_fingerprint=excluded.input_fingerprint,input_bytes=excluded.input_bytes,
            dispatch_token=excluded.dispatch_token,hold_id=excluded.hold_id,reserved_cpu_milli=excluded.reserved_cpu_milli,
            reserved_mem_mib=excluded.reserved_mem_mib,reserved_disk_bytes=excluded.reserved_disk_bytes,
            accepted_attempt_no=excluded.accepted_attempt_no,accepted_seq=excluded.accepted_seq,accepted_at_ms=excluded.accepted_at_ms,
            run_epoch=excluded.run_epoch,instance_id=excluded.instance_id,prior_state=excluded.prior_state")?.execute(
            params![i.org_id,i.operation_id,name,i.box_id,i.box_op_seq,owner,fingerprint(&i),i.encode_to_vec(),
                i.dispatch_token,i.hold_id,amount.cpu_milli,amount.mem_mib,amount.disk_bytes,i.attempt_no,seq,now(),epoch,id,before])?;
        self.stats.inflight += 1;
        if before == "STARTED" {
            self.stats.started -= 1;
        }
        if kind != Kind::Create {
            let state = match kind {
                Kind::Start => "STARTING",
                Kind::Stop => "STOPPING",
                _ => "CLEANING",
            };
            self.conn.prepare_cached("UPDATE instance SET state=?1,box_version=?2,run_epoch=?3,updated_at_ms=?4,
                allocated_cpu_milli=CASE WHEN ?1='STARTING' THEN spec_cpu_milli ELSE allocated_cpu_milli END,
                allocated_mem_mib=CASE WHEN ?1='STARTING' THEN spec_mem_mib ELSE allocated_mem_mib END WHERE box_id=?5")?.execute(
                params![state,i.box_op_seq,epoch,now(),i.box_id])?;
        }
        let work = Work {
            item: i,
            id,
            epoch,
            before,
            resources: amount,
            idle_ms,
        };
        if kind == Kind::Destroy {
            self.intent(&work, "DESTROY", Resources::default())?;
            self.conn
                .prepare_cached("INSERT OR IGNORE INTO box_tombstone VALUES(?,?,?,?,?)")?
                .execute(params![
                    work.item.box_id,
                    work.item.org_id,
                    work.id,
                    work.item.operation_id,
                    now()
                ])?;
        }
        Ok(Decision::Accepted(work, receipt))
    }
}
