use super::*;

// Keep both statements static. Opening a v1 journal must not migrate it or
// discard its unfinished operations. Only v2 has independent failure columns.
macro_rules! journal_update {
    ($tx:expr, $set:literal, $failure:literal, $condition:literal) => {
        if $tx.stats.schema_version == 1 {
            concat!($set, " WHERE ", $condition)
        } else {
            concat!($set, ", last_fail_status=", $failure, " WHERE ", $condition)
        }
    };
}

#[derive(Clone)]
pub(crate) enum Finish {
    Running(String),
    Stopped,
    Removed,
    DiskLeft,
    Failed(&'static str),
    Uncertain(&'static str),
}

impl Tx<'_> {
    pub fn intent(&self, w: &Work, reason: &str, r: Resources) -> Result<()> {
        let i = &w.item;
        self.conn.execute("INSERT INTO cleanup_intent(org_id,operation_id,attempt_no,box_id,instance_id,runner_process_id,
            reason,state,residual_cpu_milli,residual_mem_mib,residual_disk_bytes,created_at_ms)
            SELECT ?,?,?,?,?,runner_process_id,?,'PENDING',?,?,?,? FROM host_meta",
            params![i.org_id,i.operation_id,i.attempt_no,i.box_id,w.id,reason,r.cpu_milli,r.mem_mib,r.disk_bytes,now()])?;
        Ok(())
    }

    fn release(&mut self, w: &Work, amount: Resources) -> Result<Option<u64>> {
        if amount == Resources::default() {
            return Ok(None);
        }
        self.event(&w.item, amount, false).map(Some)
    }

    fn exit(&self, w: &Work, reason: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE run SET exit_reason=?,exited_at_ms=?,image_digest=coalesce(image_digest,'')
            WHERE instance_id=? AND run_epoch=? AND exited_at_ms IS NULL",
            params![reason, now(), w.id, w.epoch],
        )?;
        Ok(())
    }

    fn stopped(&mut self, w: &Work, state: &str) -> Result<Option<u64>> {
        self.exit(w, state)?;
        self.conn.execute(
            "UPDATE instance SET state=?,allocated_cpu_milli=0,allocated_mem_mib=0,updated_at_ms=?
            WHERE instance_id=? AND run_epoch=?",
            params![state, now(), w.id, w.epoch],
        )?;
        self.release(
            w,
            Resources {
                disk_bytes: 0,
                ..w.resources
            },
        )
    }

    fn set_state(&mut self, w: &Work, state: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE instance SET state=?,updated_at_ms=? WHERE instance_id=? AND run_epoch=?",
            params![state, now(), w.id, w.epoch],
        )?;
        if state == "STARTED" {
            self.stats.started += 1;
        }
        Ok(())
    }

    fn done(&self, w: &Work, seq: Option<u64>) -> Result<()> {
        self.conn.execute(
            journal_update!(
                self,
                "UPDATE cleanup_intent SET state='DONE',done_at_ms=?,release_seq=?",
                "NULL",
                "instance_id=? AND state!='DONE'"
            ),
            params![now(), seq, w.id],
        )?;
        Ok(())
    }
    fn remove(&mut self, w: &Work, partial: bool) -> Result<Option<u64>> {
        self.exit(w, "STOPPED")?;
        self.conn.execute(
            "DELETE FROM instance WHERE instance_id=? AND run_epoch=?",
            params![w.id, w.epoch],
        )?;
        let mut amount = w.resources;
        if partial {
            // The oldest outstanding intent owns the remaining disk, even if
            // several independent destroy operations tried to remove it.
            self.conn.execute(journal_update!(self,
                "UPDATE cleanup_intent SET residual_cpu_milli=0,residual_mem_mib=0,residual_disk_bytes=?,state='PENDING'",
                "'REMOVE_FAILED'", "rowid=(SELECT min(rowid) FROM cleanup_intent WHERE instance_id=? AND state!='DONE')"),
                params![amount.disk_bytes,w.id])?;
            amount.disk_bytes = 0;
        }
        let seq = self.release(w, amount)?;
        if !partial {
            self.done(w, seq)?;
        }
        Ok(seq)
    }

    fn running(&mut self, w: &Work, digest: &str) -> Result<()> {
        let i = &w.item;
        let r = w.resources;
        if i.kind() == Kind::Create {
            self.conn.execute("INSERT INTO instance(box_id,org_id,instance_id,owner_version,box_version,run_epoch,state,
                spec_cpu_milli,spec_mem_mib,allocated_cpu_milli,allocated_mem_mib,allocated_disk_bytes,auto_stop_idle_ms,updated_at_ms)
                VALUES(?1,?2,?3,?4,?5,?6,'STARTED',?7,?8,?7,?8,?9,?10,?11)",
                params![i.box_id,i.org_id,w.id,INITIAL_OWNER_VERSION,i.box_version,w.epoch,r.cpu_milli,r.mem_mib,r.disk_bytes,w.idle_ms,now()])?;
            self.stats.started += 1;
        } else {
            self.set_state(w, "STARTED")?;
        }
        self.conn.execute("INSERT OR IGNORE INTO run(instance_id,run_epoch,box_id,started_at_ms,image_digest) VALUES(?,?,?,?,?)",
            params![w.id,w.epoch,i.box_id,now(),(!digest.is_empty()).then_some(digest)])?;
        Ok(())
    }

    pub fn complete(
        &mut self,
        w: &Work,
        f: &Finish,
        process: &str,
        host: &str,
    ) -> Result<Option<ExecutionResult>> {
        let i = &w.item;
        if !self.conn.exists("SELECT 1 FROM operation WHERE org_id=? AND operation_id=? AND accepted_attempt_no=? AND outcome IS NULL",
            params![i.org_id,i.operation_id,i.attempt_no])? {return Ok(None)}
        let mut result = ExecutionResult {
            org_id: i.org_id.clone(),
            operation_id: i.operation_id.clone(),
            attempt_no: i.attempt_no,
            box_id: i.box_id.clone(),
            box_version: i.box_version,
            result_id: uuid::Uuid::new_v4().to_string(),
            result_version: 1,
            runner_id: host.into(),
            runner_process_id: process.into(),
            wire_version: 1,
            occurred_at_ms: now(),
            instance_id: w.id.clone(),
            run_epoch: w.epoch,
            ..Default::default()
        };
        let mut retained = false;
        let mut disk = false;
        let seq = match f {
            Finish::Running(digest) => {
                self.running(w, digest)?;
                result.image_digest = digest.clone();
                None
            }
            Finish::Stopped => self.stopped(w, "STOPPED")?,
            Finish::Removed => self.remove(w, false)?,
            Finish::DiskLeft => {
                result.error_code = "REMOVE_FAILED".into();
                disk = true;
                self.remove(w, true)?
            }
            Finish::Failed(code) | Finish::Uncertain(code) => {
                result.error_code = (*code).into();
                let unknown = matches!(f, Finish::Uncertain(_));
                match i.kind() {
                    Kind::Create if !unknown => {
                        retained = *code == "NAME_CONFLICT";
                        self.release(w, w.resources)?
                    }
                    Kind::Create => {
                        retained = true;
                        disk = true;
                        self.intent(w, "CREATE_FAILED", w.resources)?;
                        None
                    }
                    Kind::Start if !unknown => self.stopped(w, "STOPPED")?,
                    Kind::Start => {
                        retained = true;
                        self.set_state(w, "PENDING_VERIFY")?;
                        // A missing handle precedes start(). If it reappears,
                        // observe the run; only a failed launch needs stopping.
                        if *code == "START_FAILED" {
                            self.intent(w, "START_FAILED", Resources::default())?;
                        }
                        None
                    }
                    Kind::Stop => {
                        retained = true;
                        self.set_state(w, if unknown { "PENDING_VERIFY" } else { "STARTED" })?;
                        None
                    }
                    _ => {
                        retained = true;
                        disk = true;
                        None
                    }
                }
            }
        };
        if retained || disk {
            result.residual = Some(Residual {
                instance_retained: retained,
                retained_disk_bytes: if disk { w.resources.disk_bytes } else { 0 },
            });
        }
        if seq.is_some() {
            result.released = Some(Resources {
                disk_bytes: if matches!(f, Finish::Stopped | Finish::DiskLeft) {
                    0
                } else {
                    w.resources.disk_bytes
                },
                ..w.resources
            });
        }
        let success = result.error_code.is_empty();
        result.outcome = if success {
            ExecutionOutcome::Succeeded
        } else {
            ExecutionOutcome::Failed
        } as i32;
        let bytes = result.encode_to_vec();
        self.conn.execute(journal_update!(self,
            "UPDATE operation SET outcome=?,error_code=?,result_id=?,result_version=?,result_bytes=?,result_at_ms=?,instance_id=?,release_seq=?",
            "nullif(?2,'')", "org_id=? AND operation_id=? AND outcome IS NULL AND accepted_attempt_no=?"),
            params![if success{"SUCCEEDED"}else{"FAILED"},result.error_code,result.result_id,result.result_version,bytes,
                result.occurred_at_ms,w.id,seq,i.org_id,i.operation_id,i.attempt_no])?;
        self.stats.inflight -= 1;
        if matches!(i.kind(), Kind::Create | Kind::Start) {
            self.stats.launching -= 1;
        }
        if self.stats.pending_results == 0 {
            self.stats.oldest_result = result.occurred_at_ms;
        }
        self.stats.pending_results += 1;
        self.stats.result_bytes += bytes.len() as u64;
        Ok(Some(result))
    }

    // The scan precedes the per-box claim. Recheck it before touching the
    // Runtime: an intervening Destroy may have cleared or replaced the intent.
    // IN_PROGRESS from a previous process is eligible for recovery.
    pub fn claim_cleanup(&mut self, o: Observed) -> Result<Option<Observed>> {
        let w = &o.work;
        let changed = self.conn.execute(
            "UPDATE cleanup_intent SET state='IN_PROGRESS'
             WHERE org_id=?1 AND operation_id=?2 AND state!='DONE'
             AND NOT EXISTS(SELECT 1 FROM operation WHERE box_id=?3 AND accepted_attempt_no IS NOT NULL AND outcome IS NULL)
             AND coalesce((SELECT state FROM instance WHERE instance_id=?4 AND run_epoch=?5),'RESIDUAL')=?6
             AND (?6!='RESIDUAL' OR (residual_cpu_milli,residual_mem_mib,residual_disk_bytes)=(?7,?8,?9))",
            params![w.item.org_id, w.item.operation_id, w.item.box_id, w.id, w.epoch, w.before,
                w.resources.cpu_milli, w.resources.mem_mib, w.resources.disk_bytes],
        )?;
        Ok((changed == 1).then_some(o))
    }

    pub fn reconcile(&mut self, o: &Observed, f: Finish) -> Result<bool> {
        let w = &o.work;
        if self.conn.exists("SELECT 1 FROM operation WHERE box_id=? AND accepted_attempt_no IS NOT NULL AND outcome IS NULL",[&w.item.box_id])? {return Ok(false)}
        if w.before != "RESIDUAL"
            && !self.conn.exists(
                "SELECT 1 FROM instance WHERE instance_id=? AND run_epoch=? AND state=?",
                params![w.id, w.epoch, w.before],
            )?
        {
            return Ok(false);
        }
        if !o.reason.is_empty() {
            if !self.conn.exists(
                "SELECT 1 FROM cleanup_intent WHERE org_id=? AND operation_id=? AND state!='DONE'",
                params![w.item.org_id, w.item.operation_id],
            )? {
                return Ok(false);
            }
            match f {
                Finish::Stopped => {
                    let seq = self.stopped(w, "STOPPED")?;
                    self.done(w, seq)?;
                }
                Finish::Removed | Finish::DiskLeft => {
                    self.remove(w, matches!(f, Finish::DiskLeft))?;
                }
                Finish::Uncertain(code) | Finish::Failed(code) => {
                    let (org, op) = (&w.item.org_id, &w.item.operation_id);
                    if self.stats.schema_version == 1 {
                        self.conn.execute(
                            "UPDATE cleanup_intent SET state='PENDING' WHERE org_id=? AND operation_id=? AND state='IN_PROGRESS'",
                            params![org, op])?;
                    } else {
                        self.conn.execute(
                            "UPDATE cleanup_intent SET state='PENDING',last_fail_status=?
                             WHERE org_id=? AND operation_id=? AND state='IN_PROGRESS'",
                            params![code, org, op],
                        )?;
                    }
                    return Ok(false);
                }
                Finish::Running(_) => return Err(rusqlite::Error::InvalidQuery),
            }
        } else {
            if w.before == "STARTED" {
                self.stats.started -= 1;
            }
            match f {
                Finish::Running(digest) => self.running(w, &digest)?,
                Finish::Stopped => {
                    self.stopped(
                        w,
                        if w.before == "STARTED" {
                            "EXITED"
                        } else {
                            "STOPPED"
                        },
                    )?;
                }
                _ => self.set_state(w, "PENDING_VERIFY")?,
            }
        }
        Ok(true)
    }
}
