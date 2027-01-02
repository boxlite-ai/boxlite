use super::*;

pub(crate) struct Observed {
    pub work: Work,
    pub reason: String,
}

impl Tx<'_> {
    pub fn current(&self, d: &ReportImageDigestRequest) -> Result<bool> {
        self.conn.exists(
            "SELECT 1 FROM instance WHERE instance_id=? AND run_epoch=? AND state='STARTED'",
            params![d.instance_id, d.run_epoch],
        )
    }
    pub fn bound(&self, id: &str) -> Result<bool> {
        self.conn
            .exists("SELECT 1 FROM instance WHERE instance_id=?", [id])
    }
    pub fn register(&mut self, process: &str, region: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE host_meta SET region_id=?,runner_process_id=?,last_attached_seq=acked_seq",
            params![region, process],
        )?;
        self.event_process = Some(process.to_owned());
        self.stats.attached = self.stats.acked_seq;
        Ok(())
    }

    pub fn control(&mut self, c: ControlState) -> Result<()> {
        if c.control_version > self.stats.control.control_version
            && c.control_version <= cp_contracts::types::MAX_LUA
        {
            self.conn.execute(
                "UPDATE host_meta SET control_version=?,draining=?,retiring=?",
                params![c.control_version, c.draining, c.retiring],
            )?;
            self.stats.control = c;
        }
        Ok(())
    }

    pub fn progress(
        &self,
        org: &str,
        op: &str,
        attempt: u32,
    ) -> Result<QueryOperationProgressResponse> {
        use OperationProgressState as Status;
        let Some((closed,accepted,seq,finished,bytes))=self.conn.query_row(
            "SELECT closed_through_attempt,accepted_attempt_no,coalesce(accepted_seq,0),outcome IS NOT NULL,result_bytes
             FROM operation WHERE org_id=? AND operation_id=?",params![org,op],
            |r|Ok((r.get::<_,u32>(0)?,r.get::<_,Option<u32>>(1)?,r.get(2)?,r.get::<_,bool>(3)?,r.get::<_,Option<Vec<u8>>>(4)?))
        ).optional()? else {return Ok(QueryOperationProgressResponse{state:Status::NotFound as i32,progress:None})};
        if attempt <= closed || accepted.is_none() {
            return Ok(QueryOperationProgressResponse {
                state: if attempt <= closed {
                    Status::Closed
                } else {
                    Status::NotFound
                } as i32,
                progress: None,
            });
        }
        let receipt = AdmissionReceipt {
            org_id: org.into(),
            operation_id: op.into(),
            attempt_no: accepted.unwrap(),
            event_seq: seq,
            outcome: AdmissionOutcome::Accepted as i32,
            ..Default::default()
        };
        Ok(QueryOperationProgressResponse {
            state: if finished {
                Status::Finished
            } else {
                Status::Accepted
            } as i32,
            progress: Some(OperationProgress {
                receipt: Some(receipt),
                result: bytes,
            }),
        })
    }

    pub fn close(&mut self, c: CloseAttemptRequest) -> Result<CloseOutcome> {
        if let Some(state) = c.control {
            self.control(state)?;
        }
        let n=self.conn.execute("INSERT INTO operation(org_id,operation_id,closed_through_attempt,closed_at_ms)
            VALUES(?,?,?,?) ON CONFLICT(org_id,operation_id) DO UPDATE SET closed_through_attempt=excluded.closed_through_attempt,
            closed_at_ms=excluded.closed_at_ms WHERE accepted_attempt_no IS NULL AND closed_through_attempt<excluded.closed_through_attempt",
            params![c.org_id,c.operation_id,c.attempt_no,now()])?;
        if n == 1 {
            return Ok(CloseOutcome::Closed);
        }
        if self.conn.exists("SELECT 1 FROM operation WHERE org_id=? AND operation_id=? AND accepted_attempt_no IS NOT NULL",params![c.org_id,c.operation_id])? {
            Ok(CloseOutcome::Accepted)
        } else {Ok(CloseOutcome::AlreadyClosed)}
    }

    pub fn confirm_many(&mut self, items: &[ConfirmResultRequest]) -> Result<Vec<ConfirmOutcome>> {
        let before = self.stats.pending_results;
        let outcomes = items
            .iter()
            .map(|item| self.confirm_one(item))
            .collect::<Result<Vec<_>>>()?;
        if before != self.stats.pending_results {
            self.stats.oldest_result = if self.stats.pending_results == 0 {
                0
            } else {
                self.conn.prepare_cached("SELECT coalesce(min(result_at_ms),0) FROM operation WHERE result_bytes IS NOT NULL")?.query_row([],|r|r.get(0))?
            };
        }
        Ok(outcomes)
    }

    fn confirm_one(&mut self, c: &ConfirmResultRequest) -> Result<ConfirmOutcome> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT accepted_attempt_no,result_version,length(result_bytes) FROM operation
            WHERE org_id=? AND operation_id=? AND outcome IS NOT NULL",
            )?
            .query_row(params![c.org_id, c.operation_id], |r| {
                Ok((
                    r.get::<_, u32>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, Option<u64>>(2)?,
                ))
            })
            .optional()?;
        let Some((a, v, len)) = row else {
            return Ok(ConfirmOutcome::NotFound);
        };
        if a != c.attempt_no || v != c.result_version {
            return Ok(ConfirmOutcome::VersionMismatch);
        }
        if let Some(bytes) = len {
            self.conn.prepare_cached("UPDATE operation SET result_bytes=NULL,input_bytes=NULL,result_confirmed_ms=? WHERE org_id=? AND operation_id=?")?.execute(
                params![now(),c.org_id,c.operation_id])?;
            self.stats.result_bytes -= bytes;
            self.stats.pending_results -= 1;
        }
        Ok(ConfirmOutcome::Confirmed)
    }

    pub fn results(&self, cursor: &str, limit: u32, max: usize) -> Result<(Vec<Vec<u8>>, String)> {
        let (org, op) = cursor.split_once('/').unwrap_or(("", ""));
        let mut stmt = self.conn.prepare(
            "SELECT result_bytes FROM operation WHERE result_bytes IS NOT NULL
             AND (org_id,operation_id)>(?,?) ORDER BY org_id,operation_id LIMIT ?",
        )?;
        let rows = stmt.query_map(params![org, op, limit + 1], |r| r.get(0))?;
        page(rows, limit, max, Vec::len, |bytes| {
            let result = ExecutionResult::decode(bytes.as_slice())
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(format!("{}/{}", result.org_id, result.operation_id))
        })
    }

    // TODO(recovery): expose one consistent journal snapshot with the event
    // and ACK positions, pending Creates, residuals and operation history
    // (including closed attempts and confirmed outcomes). Pages can straddle
    // a release, and an instance scan alone misses work without an instance.
    pub fn instances(
        &self,
        cursor: &str,
        limit: u32,
        max: usize,
    ) -> Result<(Vec<InstanceEntry>, String)> {
        let mut stmt=self.conn.prepare("WITH inventory AS (
            SELECT box_id,org_id,instance_id,run_epoch,state,allocated_cpu_milli c,allocated_mem_mib m,allocated_disk_bytes d,
             spec_cpu_milli sc,spec_mem_mib sm,
             EXISTS(SELECT 1 FROM cleanup_intent c WHERE c.instance_id=instance.instance_id AND c.state!='DONE') pending
             FROM instance WHERE box_id>?1
            UNION ALL SELECT c.box_id,c.org_id,c.instance_id,o.run_epoch,'CLEANING',sum(c.residual_cpu_milli),sum(c.residual_mem_mib),sum(c.residual_disk_bytes),
             NULL,NULL,1 FROM cleanup_intent c JOIN operation o USING(org_id,operation_id)
             WHERE c.box_id>?1 AND c.state!='DONE' AND NOT EXISTS(SELECT 1 FROM instance WHERE box_id=c.box_id) GROUP BY c.box_id)
            SELECT i.*,o.operation_id,o.accepted_attempt_no,coalesce(o.accepted_seq,0) FROM inventory i JOIN operation o
            ON o.rowid=(SELECT rowid FROM operation WHERE box_id=i.box_id AND accepted_attempt_no IS NOT NULL ORDER BY box_version DESC LIMIT 1)
            ORDER BY i.box_id LIMIT ?2")?;
        let rows = stmt.query_map(params![cursor, limit + 1], |r| {
            Ok(InstanceEntry {
                box_id: r.get(0)?,
                org_id: r.get(1)?,
                instance_id: r.get(2)?,
                run_epoch: r.get(3)?,
                state: match r.get::<_, String>(4)?.as_str() {
                    "STARTED" => InstanceState::Started,
                    "STOPPED" => InstanceState::Stopped,
                    "EXITED" => InstanceState::Exited,
                    "STARTING" => InstanceState::Starting,
                    "STOPPING" => InstanceState::Stopping,
                    "CLEANING" => InstanceState::Cleaning,
                    _ => InstanceState::PendingVerify,
                } as i32,
                allocated: Some(resources(r, 5)?),
                spec_cpu_milli: r.get(8)?,
                spec_mem_mib: r.get(9)?,
                cleanup_pending: r.get(10)?,
                last_operation_id: r.get(11)?,
                last_attempt_no: r.get(12)?,
                accepted_seq: r.get(13)?,
            })
        })?;
        page(rows, limit, max, Message::encoded_len, |i| {
            Ok(i.box_id.clone())
        })
    }

    const INFLIGHT: &'static str =
        "SELECT input_bytes,coalesce(o.instance_id,''),o.run_epoch,prior_state,
        reserved_cpu_milli,reserved_mem_mib,reserved_disk_bytes,coalesce(i.auto_stop_idle_ms,0)
        FROM operation o LEFT JOIN instance i USING(box_id)
        WHERE accepted_attempt_no IS NOT NULL AND outcome IS NULL";

    fn work(r: &rusqlite::Row<'_>) -> Result<Work> {
        Ok(Work {
            item: decode(r.get(0)?)?,
            id: r.get(1)?,
            epoch: r.get(2)?,
            before: r.get(3)?,
            resources: resources(r, 4)?,
            idle_ms: r.get(7)?,
        })
    }

    pub fn inflight(&self) -> Result<Vec<Work>> {
        self.conn
            .prepare(Self::INFLIGHT)?
            .query_map([], Self::work)?
            .collect()
    }

    pub fn interrupted(&self, key: Key, attempt: u32) -> Result<Option<Work>> {
        let sql = format!(
            "{} AND o.org_id=? AND operation_id=? AND accepted_attempt_no=?",
            Self::INFLIGHT
        );
        self.conn
            .query_row(&sql, params![key.0, key.1, attempt], Self::work)
            .optional()
    }
    pub fn protect(&self) -> Result<Vec<String>> {
        self.conn
            .prepare("SELECT instance_id FROM instance WHERE state!='CLEANING'")?
            .query_map([], |r| r.get(0))?
            .collect()
    }

    pub fn observations(&self, cleanup: bool) -> Result<Vec<Observed>> {
        let sql = if cleanup {
            // A failed Start never owns disk by itself. A later partial
            // Destroy can move its disk remainder to that oldest intent.
            "SELECT c.org_id,c.operation_id,c.attempt_no,c.box_id,c.instance_id,o.run_epoch,coalesce(i.state,'RESIDUAL'),
             coalesce(i.allocated_cpu_milli,c.residual_cpu_milli),coalesce(i.allocated_mem_mib,c.residual_mem_mib),
             coalesce(i.allocated_disk_bytes,c.residual_disk_bytes),coalesce(i.auto_stop_idle_ms,0),
             CASE WHEN i.state='CLEANING' OR (i.instance_id IS NULL AND c.reason='START_FAILED'
                  AND c.residual_disk_bytes>0) THEN 'DESTROY' ELSE c.reason END,o.hold_id,o.owner_version,o.box_version
             FROM cleanup_intent c JOIN operation o USING(org_id,operation_id) LEFT JOIN instance i ON i.instance_id=c.instance_id
             WHERE c.state!='DONE' AND c.rowid=(SELECT min(x.rowid) FROM cleanup_intent x WHERE x.instance_id=c.instance_id AND x.state!='DONE')
             AND NOT EXISTS(SELECT 1 FROM operation a WHERE a.box_id=c.box_id AND accepted_attempt_no IS NOT NULL AND outcome IS NULL)"
        } else {
            "SELECT i.org_id,o.operation_id,o.accepted_attempt_no,i.box_id,i.instance_id,i.run_epoch,i.state,
             i.allocated_cpu_milli,i.allocated_mem_mib,i.allocated_disk_bytes,i.auto_stop_idle_ms,'',o.hold_id,i.owner_version,i.box_version
             FROM instance i JOIN operation o ON o.instance_id=i.instance_id AND i.run_epoch=o.run_epoch AND o.kind IN ('START','CREATE') AND o.box_id=i.box_id
             AND (o.kind='START' OR o.outcome='SUCCEEDED')
             WHERE NOT EXISTS(SELECT 1 FROM operation a WHERE a.box_id=i.box_id AND accepted_attempt_no IS NOT NULL AND outcome IS NULL)
             AND NOT EXISTS(SELECT 1 FROM cleanup_intent c WHERE c.instance_id=i.instance_id AND c.state!='DONE')"
        };
        self.conn
            .prepare(sql)?
            .query_map([], |r| {
                Ok(Observed {
                    reason: r.get(11)?,
                    work: Work {
                        item: OperationSubmission {
                            org_id: r.get(0)?,
                            operation_id: r.get(1)?,
                            attempt_no: r.get(2)?,
                            box_id: r.get(3)?,
                            hold_id: r.get(12)?,
                            owner_version: r.get(13)?,
                            box_op_seq: r.get(14)?,
                            ..Default::default()
                        },
                        id: r.get(4)?,
                        epoch: r.get(5)?,
                        before: r.get(6)?,
                        resources: resources(r, 7)?,
                        idle_ms: r.get(10)?,
                    },
                })
            })?
            .collect()
    }

    pub fn digests(&self) -> Result<Vec<ReportImageDigestRequest>> {
        self.conn.prepare("SELECT h.runner_id,h.runner_process_id,o.org_id,o.operation_id,o.accepted_attempt_no,r.instance_id,r.run_epoch
           FROM run r JOIN instance i USING(instance_id,run_epoch) JOIN operation o USING(instance_id,run_epoch) CROSS JOIN host_meta h
           WHERE r.image_digest IS NULL AND r.exited_at_ms IS NULL AND i.state='STARTED' AND o.kind IN ('CREATE','START') AND o.box_id=i.box_id AND o.outcome='SUCCEEDED'")?
            .query_map([],|r|Ok(ReportImageDigestRequest{runner_id:r.get(0)?,runner_process_id:r.get(1)?,org_id:r.get(2)?,operation_id:r.get(3)?,
                attempt_no:r.get(4)?,instance_id:r.get(5)?,run_epoch:r.get(6)?,image_digest:String::new()}))?.collect()
    }
    pub fn digest(&mut self, d: ReportImageDigestRequest) -> Result<()> {
        self.conn.execute("UPDATE run SET image_digest=? WHERE instance_id=? AND run_epoch=? AND exited_at_ms IS NULL AND image_digest IS NULL",
            params![d.image_digest,d.instance_id,d.run_epoch])?;
        Ok(())
    }
}

fn page<T>(
    rows: impl Iterator<Item = Result<T>>,
    limit: u32,
    max: usize,
    length: impl Fn(&T) -> usize,
    cursor: impl Fn(&T) -> Result<String>,
) -> Result<(Vec<T>, String)> {
    let mut entries = vec![];
    let mut size = 128;
    let mut next = String::new();
    for row in rows {
        let row = row?;
        if entries.len() == limit as usize {
            return Ok((entries, next));
        }
        let key = cursor(&row)?;
        size += length(&row) + 6;
        if size + key.len() > max {
            if entries.is_empty() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            return Ok((entries, next));
        }
        next = key;
        entries.push(row);
    }
    Ok((entries, String::new()))
}
