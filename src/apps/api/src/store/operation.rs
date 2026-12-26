use super::Cache;
use crate::{Action, ApiError, CONFLICT, INVALID, ResultOf, UNAVAILABLE, UNKNOWN, now};
use cp_contracts::{
    redis::{HashRecord, Key},
    scheduling::CreateOperation,
    types::Resources,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const BUCKETS: [&str; 16] = [
    "00", "01", "02", "03", "04", "05", "06", "07", "08", "09", "10", "11", "12", "13", "14", "15",
];
pub(crate) const QUEUE_FULL: ApiError = ApiError::new(429, "queue_full");
pub(crate) const NO_CAPACITY: ApiError = ApiError::new(503, "no_capacity");

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Waiting,
    Following,
    Binding,
    Dispatched,
    Uncertain,
    Cancelling,
    Quarantined,
    Confirming,
    Cleaning,
    VerifyingRemoval,
    Done,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Target {
    pub runner: String,
    pub process: String,
    pub stream: u64,
    pub ledger: u64,
    /// Contiguous journal prefix proven before dispatch could be authorized.
    pub acked_before: u64,
    pub revision: u64,
    pub heartbeat: u64,
    pub policy_version: u64,
    pub control_rev: u64,
    pub hold: String,
    pub token: String,
}

/// The primary owns the client reply. The enclosing operation retains the
/// distinct candidate's identity until its journal and capacity are settled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Recovery {
    pub hash: String,
    pub box_id: String,
    pub result_id: String,
    pub body: Value,
    pub status: u16,
    pub destroy_version: Option<u64>,
    pub alerted: bool,
}

/// Durable recovery information contains public Box metadata only. In
/// particular, the runtime payload and bearer/idempotency headers stay local.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Operation {
    pub org: String,
    pub id: String,
    pub hash: String,
    pub pod: String,
    pub box_id: String,
    pub action: Action,
    pub rev: u64,
    pub phase: Phase,
    pub deadline: u64,
    /// Fixed at admission. Re-selecting a host cannot extend the queue budget.
    pub queue_deadline: u64,
    pub round_id: u64,
    pub attempt: u32,
    pub target: Option<Target>,
    pub amount: Resources,
    pub required_caps: Vec<String>,
    pub creation: String,
    pub owner: u64,
    pub runner: String,
    pub version: u64,
    pub instance: String,
    pub epoch: u64,
    pub body: Value,
    pub status: u16,
    pub result_version: u64,
    pub keyed: bool,
    pub recovery: Option<Recovery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_alerted_at: Option<u64>,
}

impl Operation {
    /// The Autoscaler reads this projection from the same hash as the
    /// recovery record. Only queued Create operations have a waiting Pod.
    fn create_fields(&self, slice: &str, region: &str, at: u64) -> ResultOf<String> {
        if self.action != Action::Create {
            return Ok(String::new());
        }
        let waiting = self.phase == Phase::Waiting;
        let target = self.target.as_ref();
        let phase = match self.phase {
            Phase::Waiting => "queued",
            Phase::Binding => "bound",
            Phase::Dispatched => "authorized",
            Phase::Uncertain => "uncertain",
            Phase::Cancelling => "cancelling",
            Phase::Quarantined => "quarantined",
            Phase::Confirming => "confirming",
            Phase::Done => "done",
            Phase::Following | Phase::Cleaning | Phase::VerifyingRemoval => return Err(INVALID),
        };
        let create = CreateOperation {
            operation_id: self.id.clone(),
            box_id: self.box_id.clone(),
            request_hash: self.hash.clone(),
            org_id: self.org.clone(),
            slice_id: slice.into(),
            requested: self.amount,
            required_caps: self.required_caps.clone(),
            mode: "auto".into(),
            allowed_regions: vec![region.into()],
            preferred_region: None,
            ordered_tags: vec!["default".into()],
            phase: phase.into(),
            op_rev: self.rev,
            pod_uid: waiting.then(|| self.pod.clone()),
            enqueued_ms: waiting.then_some(at),
            deadline_ms: waiting.then_some(self.queue_deadline),
            round_id: self.round_id,
            attempt_no: self.attempt,
            quota_hold_id: None,
            target_region_id: target.map(|_| region.into()),
            runner_id: target.map(|t| t.runner.clone()),
            hold_id: target.map(|t| t.hold.clone()),
        };
        serde_json::to_string(&create.fields().map_err(|_| INVALID)?).map_err(|_| INVALID)
    }

    pub fn waiting_until(&self) -> u64 {
        if self.action == Action::Create {
            self.queue_deadline
        } else {
            self.deadline
        }
    }

    pub fn check_id(&self) -> String {
        format!("{}:{}:{}", self.id, self.attempt, self.rev)
    }

    pub fn target(&self) -> ResultOf<&Target> {
        self.target.as_ref().ok_or(UNKNOWN)
    }

    /// Keep the public operation and its failure immutable. Every peer
    /// derives the same private Destroy for just this instance and run.
    pub fn cleanup(&self, deadline: u64) -> ResultOf<Self> {
        if self.action != Action::Delete
            || self.instance.is_empty()
            || self.runner != self.target()?.runner
            || self.creation.is_empty()
        {
            return Err(UNKNOWN);
        }
        let mut cleanup = self.clone();
        cleanup.id = format!("{}-cleanup", self.id);
        cleanup.version = self.version.checked_add(1).ok_or(UNKNOWN)?;
        cleanup.phase = Phase::Cleaning;
        cleanup.attempt = 1;
        cleanup.deadline = deadline;
        cleanup.result_version = 0;
        cleanup.status = 0;
        cleanup.body = Value::Null;
        Ok(cleanup)
    }

    pub fn cleaning(&self) -> bool {
        matches!(self.phase, Phase::Cleaning | Phase::VerifyingRemoval)
    }

    // A 503 alone cannot distinguish an unsent intent from a capacity rejection.
    pub fn reject_unavailable(&mut self) {
        self.status = UNAVAILABLE.status;
        self.body = serde_json::json!({"code": UNAVAILABLE.code});
    }

    pub fn replay(&self, org: &str, hash: &str) -> ResultOf<Value> {
        let original = self.recovery.as_ref();
        if self.org != org || original.map_or(&self.hash, |r| &r.hash) != hash {
            return Err(ApiError::new(409, "idempotency_request_mismatch"));
        }
        match self.phase {
            Phase::Quarantined
            | Phase::Confirming
            | Phase::Cleaning
            | Phase::VerifyingRemoval
            | Phase::Done => match original.map_or(self.status, |r| r.status) {
                200 | 201 | 204 => Ok(original.map_or(&self.body, |r| &r.body).clone()),
                404 => Err(crate::NOT_FOUND),
                409 => Err(ApiError::new(409, "stale_box_version")),
                429 => Err(QUEUE_FULL),
                503 if original.is_some() || self.result_version > 0 => {
                    Err(ApiError::new(503, "startup_failed"))
                }
                503 if self.body["code"] == UNAVAILABLE.code => Err(UNAVAILABLE),
                503 => Err(NO_CAPACITY),
                _ => Err(ApiError::new(502, "runner_operation_failed")),
            },
            Phase::Uncertain => Err(UNKNOWN),
            _ if self.deadline <= now() => Err(UNKNOWN),
            _ => Err(CONFLICT),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OperationStore(pub Cache);

// A Create and its Box lookup share the same hex prefix. Both use the
// two-digit decimal slice that the Autoscaler scans.
fn bucket(id: &str) -> ResultOf<&'static str> {
    let &prefix = id.as_bytes().first().ok_or(INVALID)?;
    let index = match prefix {
        b'0'..=b'9' => prefix - b'0',
        b'a'..=b'f' => prefix - b'a' + 10,
        _ => return Err(INVALID),
    };
    Ok(BUCKETS[usize::from(index)])
}

#[test]
fn operation_buckets_match_the_autoscaler_slice_names() {
    for (index, prefix) in "0123456789abcdef".chars().enumerate() {
        let id = format!("{prefix}123456789ab");
        assert_eq!(bucket(&id).unwrap(), format!("{index:02}"));
    }
    for id in ["", "g0", "A0", "é0"] {
        assert!(bucket(id).is_err());
    }
}

impl OperationStore {
    fn checks(&self, bucket: &str) -> ResultOf<String> {
        Ok(format!(
            "{}:checks",
            self.0.key(Key::Queue(bucket, "sched"))?
        ))
    }
    fn key(&self, id: &str) -> ResultOf<String> {
        self.0.key(Key::Operation(bucket(id)?, id))
    }

    pub async fn find(&self, id: &str) -> ResultOf<Option<Operation>> {
        let raw: Option<String> = self
            .0
            .read(redis::cmd("HGET").arg(self.key(id)?).arg("data"))
            .await?;
        raw.map(|s| serde_json::from_str(&s).map_err(|_| UNKNOWN))
            .transpose()
    }

    /// A missing or unreadable wait record cannot authorize a reservation.
    /// Keep per-operation failures separate from a failed pipeline.
    pub async fn waiters<'a>(
        &self,
        ids: impl Iterator<Item = &'a str>,
    ) -> ResultOf<Vec<ResultOf<Operation>>> {
        let commands = ids
            .map(|id| Ok(redis::cmd("HGET").arg(self.key(id)?).arg("data").clone()))
            .collect::<ResultOf<Vec<_>>>()?;
        let rows = self.0.batch::<Option<String>>(commands).await?;
        Ok(rows
            .into_iter()
            .map(|row| serde_json::from_str(&row.ok_or(UNKNOWN)?).map_err(|_| UNKNOWN))
            .collect())
    }

    pub async fn creating(&self, org: &str, box_id: &str) -> ResultOf<Option<Operation>> {
        if bucket(box_id).is_err() {
            return Ok(None);
        }
        let key = format!("{}:creating", self.key(box_id)?);
        let id: Option<String> = self.0.read(redis::cmd("GET").arg(key)).await?;
        let Some(id) = id else { return Ok(None) };
        Ok(self
            .find(&id)
            .await?
            .filter(|op| op.org == org && op.box_id == box_id))
    }

    /// The first candidate or queue admission checks replay in the same script.
    /// A rejected candidate can be replaced without consuming a queue position.
    pub async fn schedule(
        &self,
        op: &mut Operation,
        target: Option<Target>,
    ) -> ResultOf<Option<Operation>> {
        let phase = if target.is_some() {
            Phase::Binding
        } else {
            Phase::Waiting
        };
        self.transition(op, phase, target).await
    }

    pub async fn save(&self, op: &mut Operation, phase: Phase) -> ResultOf<()> {
        self.transition(op, phase, None).await.map(|_| ())
    }

    /// Compare the owner and revision on every transition, including leave,
    /// timeout and takeover. Creating the recovery index precedes any host I/O.
    async fn transition(
        &self,
        op: &mut Operation,
        phase: Phase,
        target: Option<Target>,
    ) -> ResultOf<Option<Operation>> {
        let keyed = op.keyed && op.rev == 0 && matches!(phase, Phase::Waiting | Phase::Binding);
        let mut next = op.clone();
        next.rev += 1;
        next.phase = phase;
        // Keep the last binding available for recovery until Redis confirms
        // the next candidate or the return to the queue.
        if let Some(target) = target {
            next.attempt = op.attempt.checked_add(1).ok_or(CONFLICT)?;
            next.target = Some(target);
        } else if phase == Phase::Waiting {
            next.target = None;
            if op.rev != 0 && op.phase != Phase::Waiting {
                next.round_id = op.round_id.checked_add(1).ok_or(CONFLICT)?;
            }
        }
        let bucket = bucket(&op.id)?;
        let key = self.key(&op.id)?;
        let mapping = if op.action == Action::Create {
            format!("{}:creating", self.key(&op.box_id)?)
        } else {
            key.clone()
        };
        let at = now();
        let due = match phase {
            Phase::Waiting => op.waiting_until(),
            Phase::Binding | Phase::Dispatched => op.deadline,
            Phase::Uncertain => at + 200,
            _ => at,
        };
        let code: String = self
            .0
            .eval(
                concat!(
                    include_str!("../backend/core.lua"),
                    "\n",
                    include_str!("operation.lua")
                ),
                &[
                    key,
                    self.checks(bucket)?,
                    mapping,
                    self.0.key(Key::Queue(bucket, &op.pod))?,
                    self.0.key(Key::QueueLimit(bucket, &op.org))?,
                ],
                &[
                    &op.rev.to_string(),
                    &op.pod,
                    &op.id,
                    &serde_json::to_string(&next).map_err(|_| INVALID)?,
                    &due.to_string(),
                    if phase == Phase::Done {
                        "done"
                    } else if phase == Phase::Waiting && op.action == Action::Create {
                        "wait"
                    } else {
                        "active"
                    },
                    &at.to_string(),
                    &op.deadline.to_string(),
                    if keyed { "replay" } else { "unique" },
                    if matches!(phase, Phase::Dispatched | Phase::Binding) {
                        "live"
                    } else {
                        "any"
                    },
                    &next.check_id(),
                    &next.create_fields(bucket, &self.0.region, at)?,
                ],
            )
            .await?;
        match code.as_str() {
            "saved" => {
                *op = next;
                Ok(None)
            }
            "full" => Err(QUEUE_FULL),
            "expired" | "missing_grant" => Err(NO_CAPACITY),
            "unknown" => Err(UNKNOWN),
            "conflict"
                if op.action == Action::Create
                    && op.rev > 0
                    && op.phase == Phase::Waiting
                    && phase == Phase::Binding
                    && now() >= op.queue_deadline =>
            {
                // A peer may have expired this waiter during promotion. The
                // cancellation path verifies the exact revision and outcome.
                Err(NO_CAPACITY)
            }
            "conflict" if op.phase == Phase::Waiting && phase == Phase::Cancelling => {
                // The owner and a reconciler can observe the same timeout.
                // Accept only the exact cancellation or its immediate result.
                let current = self.find(&op.id).await?.ok_or(CONFLICT)?;
                if current.phase == Phase::Done {
                    next.phase = Phase::Done;
                    next.rev += 1;
                    if op.keyed && op.action == Action::Create {
                        // The peer also checked the primary for an expired reply.
                        next.recovery = current.recovery.clone();
                    }
                }
                if next != current {
                    return Err(CONFLICT);
                }
                *op = current;
                Ok(None)
            }
            "conflict" => Err(CONFLICT),
            _ if keyed => {
                let stored: Operation = serde_json::from_str(&code).map_err(|_| UNKNOWN)?;
                if stored.id != op.id {
                    return Err(UNKNOWN);
                }
                Ok(Some(stored))
            }
            _ => Err(UNKNOWN),
        }
    }

    /// Moving the next check forward bounds competing workers after a Pod
    /// disappears. A worker crash leaves the item discoverable on the next pass.
    pub async fn due(&self, bucket: &str, limit: usize) -> ResultOf<Vec<String>> {
        self.0
            .eval(
                "local ids=redis.call('zrangebyscore',KEYS[1],'-inf',ARGV[1],'LIMIT',0,ARGV[3])
             for _,id in ipairs(ids) do redis.call('zadd',KEYS[1],ARGV[2],id) end
             return ids",
                &[self.checks(bucket)?],
                &[
                    &now().to_string(),
                    &(now() + 1500).to_string(),
                    &limit.min(32).to_string(),
                ],
            )
            .await
    }
}
