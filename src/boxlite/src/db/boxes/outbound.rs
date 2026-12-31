//! Ordinary policy writes and read-only decoding of older pending attempts.
use super::*;
use crate::runtime::options::OutboundNetworkConfig;
use serde::Deserialize;

#[cfg(test)]
pub(crate) type ReadProbe = Box<dyn FnOnce() + Send>;

#[derive(Debug)]
pub(crate) enum SaveError {
    NotApplied(BoxliteError),
    Unknown(rusqlite::Error),
}

impl SaveError {
    pub(crate) fn error(self) -> BoxliteError {
        match self {
            Self::NotApplied(error) => error,
            Self::Unknown(error) => {
                BoxliteError::Database(format!("outbound policy persistence is uncertain: {error}"))
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    revision: String,
    pending: Option<Attempt>,
    #[serde(default)]
    earlier: Vec<Attempt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    expected: String,
    candidate: Candidate,
    process: Option<Process>,
    #[serde(default)]
    fence: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    revision: String,
    policy: OutboundNetworkConfig,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Process {
    pid: u32,
    started_at: chrono::DateTime<chrono::Utc>,
}

fn valid_token(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl Control {
    fn validate(&self, id: &str) -> BoxliteResult<()> {
        let mut revisions = std::collections::HashSet::new();
        let mut fences = 0;
        let invalid = || BoxliteError::Database(format!("invalid outbound control for {id}"));
        // Old writers could reserve sixteen attempts, one observation and one fence.
        if !valid_token(&self.revision)
            || self.earlier.len() >= 18
            || (!self.earlier.is_empty() && self.pending.is_none())
        {
            return Err(invalid());
        }
        for attempt in self.earlier.iter().chain(&self.pending) {
            let token = &attempt.candidate.revision;
            fences += usize::from(attempt.fence);
            if fences > 1
                || !valid_token(&attempt.expected)
                || !valid_token(token)
                || token == "initial"
                || token == &attempt.expected
                || !revisions.insert(token)
                || !attempt.candidate.policy.valid_legacy()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn writer_exited(&self) -> bool {
        let Some(process) = self.pending.as_ref().and_then(|a| a.process.as_ref()) else {
            return false;
        };
        if !(1..=i32::MAX as u32).contains(&process.pid)
            || self
                .earlier
                .iter()
                .any(|a| a.process.as_ref() != Some(process))
        {
            return false;
        }
        // SAFETY: signal zero probes a positive PID without sending a signal.
        let result = unsafe { libc::kill(process.pid as i32, 0) };
        result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

impl BoxStore {
    fn outbound_connection(&self) -> rusqlite::Result<Connection> {
        let conn = self.db.open_separate(
            OpenFlags::SQLITE_OPEN_READ_WRITE,
            Duration::from_millis(100),
        )?;
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        Ok(conn)
    }

    /// Under lifecycle admission, preserve pending evidence until a cold start proves exit.
    pub(crate) fn prepare_outbound(
        &self,
        id: &str,
        cold_start: bool,
    ) -> BoxliteResult<(BoxState, Option<String>)> {
        let conn = db_err!(self.outbound_connection())?;
        #[cfg(test)]
        if let Some(probe) = self.before_outbound_read.lock().take() {
            probe();
        }
        // The saved override and run must describe the same row as the write condition.
        let (state, raw): (String, Option<String>) = db_err!(
            conn.query_row(
                "SELECT json, json -> '$.outbound_control' FROM box_state WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        )?
        .ok_or_else(|| BoxliteError::NotFound(id.into()))?;
        let state = serde_json::from_str(&state)
            .map_err(|e| BoxliteError::Database(format!("invalid box state for {id}: {e}")))?;
        let Some(ref json) = raw else {
            return Ok((state, None));
        };
        let value: Option<Control> = serde_json::from_str(json).map_err(|e| {
            BoxliteError::Database(format!("invalid outbound control for {id}: {e}"))
        })?;
        let Some(control) = value else {
            return Ok((state, raw));
        };
        control.validate(id)?;
        if control.pending.is_none() {
            return Ok((state, raw));
        }
        if !cold_start || !control.writer_exited() {
            return Err(BoxliteError::InvalidState(format!(
                "unresolved outbound update for {id}"
            )));
        }
        let changed = db_err!(conn.execute(
            "UPDATE box_state SET json=json_remove(json, '$.outbound_control')
             WHERE id=?1 AND (json -> '$.outbound_control') IS ?2",
            params![id, json],
        ))?;
        if changed != 1 {
            return Err(BoxliteError::InvalidState(format!(
                "outbound state changed for {id}"
            )));
        }
        Ok((state, None))
    }

    pub(crate) fn persist_outbound(
        &self,
        id: &str,
        policy: &OutboundNetworkConfig,
        before: &BoxState,
        control: Option<&str>,
    ) -> Result<(), SaveError> {
        // save_policy drops the statement and writer before this independent read.
        match self.save_policy(id, policy, control) {
            Err(SaveError::Unknown(error))
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && before.pid.is_some()
                    && before.outbound_policy.as_ref() != Some(policy)
                    && self
                        .prepare_outbound(id, false)
                        .is_ok_and(|(after, evidence)| {
                            after.status == crate::runtime::types::BoxStatus::Running
                                && after.pid == before.pid
                                && after.started_at == before.started_at
                                && after.outbound_policy == before.outbound_policy
                                && evidence.as_deref() == control
                        }) =>
            {
                Err(SaveError::NotApplied(BoxliteError::Database(
                    error.to_string(),
                )))
            }
            result => result,
        }
    }

    pub(crate) fn save_policy(
        &self,
        id: &str,
        policy: &OutboundNetworkConfig,
        control: Option<&str>,
    ) -> Result<(), SaveError> {
        let before = |error: rusqlite::Error| {
            SaveError::NotApplied(BoxliteError::Database(error.to_string()))
        };
        let body = serde_json::to_string(policy)
            .map_err(|e| SaveError::NotApplied(BoxliteError::Database(e.to_string())))?;
        let conn = self.outbound_connection().map_err(before)?;
        let mut statement = conn.prepare(
            "UPDATE box_state SET json=json_remove(json_set(json, '$.outbound_policy', json(?1)), '$.outbound_control')
             WHERE id=?2 AND (json -> '$.outbound_control') IS ?3
               AND json_extract(json, '$.protected_boot') IS NULL"
        ).map_err(before)?;
        // An execution error can arrive after the implicit commit. Never guess from error text.
        let result = statement.execute(params![body, id, control]);
        #[cfg(test)]
        if self.hide_outbound_result.swap(false, Ordering::SeqCst) {
            return Err(SaveError::Unknown(rusqlite::Error::ExecuteReturnedResults));
        }
        match result.map_err(SaveError::Unknown)? {
            1 => Ok(()),
            _ => Err(SaveError::NotApplied(BoxliteError::InvalidState(format!(
                "outbound state changed for {id}"
            )))),
        }
    }
}
