use super::{
    Cache,
    quota::{Denial, Quota, Refresh, Settlement},
};
use crate::{
    Action, ApiError, CONFLICT, INVALID, ResultOf, UNAVAILABLE, UNKNOWN, middleware::ScheduleStep,
    now,
};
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
    // Persist the receipt before PG. Unknown variants fail closed on old Pods.
    RecordingCapacity(u64),
    // The public Create reply is durable. Keep the host hold and Runner journal.
    AwaitingCapacity(u64),
    Confirming,
    VerifyingState,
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
    /// Target lifecycle sequence number. Redis may hold an in-flight operation
    /// serialized under the previous field name.
    #[serde(alias = "version")]
    pub box_op_seq: u64,
    pub instance: String,
    pub epoch: u64,
    pub body: Value,
    pub status: u16,
    pub result_version: u64,
    pub keyed: bool,
    pub quota_hold_id: Option<String>,
    pub denial: Option<Denial>,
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
            Phase::Uncertain | Phase::RecordingCapacity(_) => "uncertain",
            Phase::Cancelling => "cancelling",
            Phase::Quarantined => "quarantined",
            Phase::Confirming | Phase::AwaitingCapacity(_) => "confirming",
            Phase::Done => "done",
            Phase::Following
            | Phase::Cleaning
            | Phase::VerifyingRemoval
            | Phase::VerifyingState => return Err(INVALID),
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
            quota_hold_id: self.quota_hold_id.clone(),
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
        let member = format!("{}:{}:{}", self.id, self.attempt, self.rev);
        if self.action == Action::Create
            && (self.phase == Phase::Waiting || self.quota_hold_id.is_some())
        {
            format!("{member}:create:{}:{}", self.org, self.box_id)
        } else {
            member
        }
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
        cleanup.box_op_seq = self.box_op_seq.checked_add(1).ok_or(UNKNOWN)?;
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
            | Phase::AwaitingCapacity(_)
            | Phase::VerifyingState
            | Phase::Cleaning
            | Phase::VerifyingRemoval
            | Phase::Done => {
                if original.is_none()
                    && let Some(reason) = self.denial
                {
                    return Err(reason.error());
                }
                match original.map_or(self.status, |r| r.status) {
                    200 | 201 | 204 => Ok(original.map_or(&self.body, |r| &r.body).clone()),
                    404 => Err(crate::NOT_FOUND),
                    409 => Err(ApiError::new(409, "stale_box_op_seq")),
                    429 => Err(QUEUE_FULL),
                    503 if original.is_some() || self.result_version > 0 => {
                        Err(ApiError::new(503, "startup_failed"))
                    }
                    503 if self.body["code"] == UNAVAILABLE.code => Err(UNAVAILABLE),
                    503 => Err(NO_CAPACITY),
                    _ => Err(ApiError::new(502, "runner_operation_failed")),
                }
            }
            Phase::Uncertain => Err(UNKNOWN),
            _ if self.deadline <= now() => Err(UNKNOWN),
            _ => Err(CONFLICT),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OperationStore {
    #[cfg(test)]
    pub(crate) calls: std::sync::Arc<crate::app::boxes::TestCalls>,
    cache: Cache,
    pub(crate) quota: std::sync::Arc<Quota>,
}

enum Write {
    Saved,
    Replay(Box<Operation>),
    Stale,
    Redistribute { depleted: bool },
    Repair,
}

// A Create and its Box lookup share the same hex prefix. Both use the
// two-digit decimal slice that the Autoscaler scans.
pub(super) fn bucket(id: &str) -> ResultOf<&'static str> {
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

pub(super) fn checks(cache: &Cache, bucket: &str) -> ResultOf<String> {
    Ok(format!(
        "{}:checks",
        cache.key(Key::Queue(bucket, "sched"))?
    ))
}

impl OperationStore {
    #[cfg(test)]
    pub(crate) fn test_quota(&self) -> &Quota {
        &self.quota
    }

    pub fn new(cache: Cache, quota: std::sync::Arc<Quota>) -> Self {
        Self {
            cache,
            quota,
            #[cfg(test)]
            calls: Default::default(),
        }
    }

    pub async fn release(&self, op: &Operation) -> ResultOf<()> {
        self.quota.release(op).await
    }

    fn key(&self, id: &str) -> ResultOf<String> {
        self.cache.key(Key::Operation(bucket(id)?, id))
    }

    pub async fn find(&self, id: &str) -> ResultOf<Option<Operation>> {
        let raw: Option<String> = self
            .cache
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
        let rows = self.cache.batch::<Option<String>>(commands).await?;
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
        let id: Option<String> = self.cache.read(redis::cmd("GET").arg(key)).await?;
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
        #[cfg(test)]
        self.calls
            .schedule
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let phase = if target.is_some() {
            Phase::Binding
        } else {
            Phase::Waiting
        };
        if op.action == Action::Start {
            self.quota
                .check_balance(&op.org)
                .await
                .map_err(Denial::error)?;
        }
        ScheduleStep::Quota
            .trace(std::pin::pin!(self.persist(op, phase, target)))
            .await
    }

    pub async fn save(&self, op: &mut Operation, phase: Phase) -> ResultOf<()> {
        self.persist(op, phase, None).await.map(|_| ())
    }

    async fn persist(
        &self,
        op: &mut Operation,
        phase: Phase,
        target: Option<Target>,
    ) -> ResultOf<Option<Operation>> {
        let admission = op.action == Action::Create
            && (phase == Phase::Waiting || (phase == Phase::Binding && op.quota_hold_id.is_none()));
        // Recheck replay and revision after every competing publication. Only
        // admission needs an entitlement. Recovery must work during an outage.
        let mut stale = None;
        // A refresh is preparation for another CAS. Use the last published
        // grant before reporting that we could not verify admission.
        for remaining in (0..=4).rev() {
            let grant = if admission {
                Some(self.quota.authorize(op, stale.take()).await)
            } else {
                None
            };
            let reply = ScheduleStep::Quota.child("api.quota_transition").finish(
                self.transition(op, phase, target.as_ref(), grant.as_ref())
                    .await,
            )?;
            match reply {
                Write::Saved => {
                    #[cfg(test)]
                    if admission && op.quota_hold_id.is_some() {
                        self.calls
                            .hold
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    return Ok(None);
                }
                Write::Replay(original) => return Ok(Some(*original)),
                Write::Repair | Write::Stale if remaining == 0 => break,
                Write::Repair => ScheduleStep::Quota
                    .child("api.quota_repair")
                    .finish(self.quota.repair_slice(&op.org, bucket(&op.id)?).await)?,
                Write::Stale | Write::Redistribute { .. } => {
                    let grant = grant.ok_or(UNKNOWN)?.map_err(Denial::error)?;
                    let refresh = match reply {
                        Write::Redistribute { depleted } => ScheduleStep::Quota
                            .child("api.quota_allocate")
                            .finish(self.quota.allocate(op, &grant, depleted, remaining).await)?,
                        _ => Refresh::Authorization,
                    };
                    if refresh == Refresh::Authorization {
                        stale = Some(grant.quota_version);
                    }
                }
            }
        }
        Err(Denial::Unavailable.error())
    }

    /// Compare the owner and revision on every transition, including leave,
    /// timeout and takeover. Creating the recovery index precedes any host I/O.
    async fn transition(
        &self,
        op: &mut Operation,
        phase: Phase,
        target: Option<&Target>,
        grant: Option<&Result<crate::commerce::Entitlement, Denial>>,
    ) -> ResultOf<Write> {
        let keyed = op.keyed && op.rev == 0 && matches!(phase, Phase::Waiting | Phase::Binding);
        let mut next = op.clone();
        next.rev += 1;
        next.phase = phase;
        // Keep the last binding available for recovery until Redis confirms
        // the next candidate or the return to the queue.
        if let Some(target) = target {
            next.attempt = op.attempt.checked_add(1).ok_or(CONFLICT)?;
            next.target = Some(target.clone());
        } else if phase == Phase::Waiting {
            next.target = None;
            if op.rev != 0 && op.phase != Phase::Waiting {
                next.round_id = op.round_id.checked_add(1).ok_or(CONFLICT)?;
            }
        }
        let charge = Settlement::for_transition(op, &mut next);
        let bucket = bucket(&op.id)?;
        let quota = self.cache.key(Key::Quota(bucket, &op.org))?;
        let permission = match grant {
            Some(Ok(value)) => value.quota_version.to_string(),
            Some(Err(reason)) => reason.error().code.to_owned(),
            None => String::new(),
        };
        let expires = grant
            .and_then(|g| g.as_ref().ok())
            .map_or(0, |v| v.expires_at_ms);
        let key = self.key(&op.id)?;
        let mapping = if op.action == Action::Create {
            format!("{}:creating", self.key(&op.box_id)?)
        } else {
            key.clone()
        };
        let at = now();
        let due = match phase {
            Phase::Waiting => op.waiting_until(),
            Phase::Binding | Phase::Dispatched | Phase::RecordingCapacity(_) => op.deadline,
            Phase::Uncertain => at + 200,
            // The worker continues straight to ConfirmResult. Reserve this
            // new revision atomically, with the usual crash recovery bound.
            Phase::Confirming if matches!(op.phase, Phase::AwaitingCapacity(_)) => {
                at + super::CHECK_LEASE_MS
            }
            _ => at,
        };
        use super::create_batch::Group;
        let group = match (op.action, &phase) {
            (Action::Create, Phase::Binding | Phase::Waiting) if grant.is_some() => {
                Some(Group::Admission(bucket))
            }
            (Action::Create, Phase::Dispatched) => Some(Group::Dispatch(bucket)),
            _ => None,
        };
        let code: String = self
            .cache
            .transition(
                group,
                [
                    key,
                    checks(&self.cache, bucket)?,
                    mapping,
                    self.cache.key(Key::Queue(bucket, &op.pod))?,
                    self.cache.key(Key::QueueLimit(bucket, &op.org))?,
                    format!("{quota}:held"),
                    format!("{quota}:used"),
                    format!("{quota}:pending"),
                    quota,
                ],
                [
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
                    if matches!(
                        phase,
                        Phase::Dispatched | Phase::Binding | Phase::RecordingCapacity(_)
                    ) {
                        "live"
                    } else {
                        "any"
                    },
                    &next.check_id(),
                    &next.create_fields(bucket, &self.cache.region, at)?,
                    charge.code(),
                    &op.box_id,
                    &permission,
                    &expires.to_string(),
                ],
            )
            .await?;
        match code.as_str() {
            "saved" => {
                *op = next;
                Ok(Write::Saved)
            }
            "quota_refresh" => Ok(Write::Redistribute { depleted: false }),
            "quota_stale" => Ok(Write::Stale),
            "quota_depleted" => Ok(Write::Redistribute { depleted: true }),
            "quota_repair" => Ok(Write::Repair),
            "resource_exhausted" => Err(Denial::Exhausted.error()),
            "insufficient_balance" => Err(Denial::Balance.error()),
            "commerce_unavailable" => Err(Denial::Unavailable.error()),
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
                Ok(Write::Saved)
            }
            "conflict" => Err(CONFLICT),
            _ if keyed => {
                let stored: Operation = serde_json::from_str(&code).map_err(|_| UNKNOWN)?;
                if stored.id != op.id {
                    return Err(UNKNOWN);
                }
                Ok(Write::Replay(Box::new(stored)))
            }
            _ => Err(UNKNOWN),
        }
    }

    // A valid but stationary ACK is not a failed worker. Shorten the
    // claim only for this exact revision and only during the request budget.
    // XX prevents a late worker from resurrecting a superseded due item.
    pub async fn recheck_capacity(&self, op: &Operation) -> ResultOf<()> {
        let at = now().saturating_add(25);
        if at < op.deadline && matches!(op.phase, Phase::AwaitingCapacity(_)) {
            let _: i32 = self
                .cache
                .eval(
                    "return redis.call('zadd', KEYS[1], 'XX', 'LT', ARGV[1], ARGV[2])",
                    &[checks(&self.cache, bucket(&op.id)?)?],
                    &[&at.to_string(), &op.check_id()],
                )
                .await?;
        }
        Ok(())
    }

    pub async fn due(&self, bucket: &str, limit: usize) -> ResultOf<Vec<String>> {
        self.cache.due(&checks(&self.cache, bucket)?, limit).await
    }
}
