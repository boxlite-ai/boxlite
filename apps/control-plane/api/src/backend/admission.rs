//! Local prototype's two cluster slots. A write error never authorizes redispatch.
use crate::ApiError;
use cp_contracts::{
    redis::{Fields, HashRecord, Key},
    rpc::{CapacityAck, CapacityBatch, CapacityKind, Item, ReservationRef},
    scheduling::{CreateOperation, ResourceReservation, queue_deadline},
};
use cp_valkey::Valkey;
use serde_json::{Value, json};

const UNKNOWN: ApiError = ApiError::new(422, "idempotency_outcome_unknown");
const INVALID: ApiError = ApiError::new(400, "invalid_reservation");
const SLICE: &str = "07";
const ORG: &str = concat!(include_str!("core.lua"), include_str!("org.lua"));
const HOST: &str = concat!(include_str!("core.lua"), include_str!("host.lua"));
const CAPACITY: &str = concat!(include_str!("core.lua"), include_str!("capacity.lua"));
type Result<T> = std::result::Result<T, ApiError>;

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

async fn run(cache: &Valkey, script: &str, keys: &[Key<'_>], args: &[String]) -> Result<String> {
    let names = keys
        .iter()
        .map(|key| key.name("local").map_err(|_| INVALID))
        .collect::<Result<Vec<_>>>()?;
    let keys = names.iter().map(String::as_str).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let response = cache
        .eval(script, &keys, &args)
        .await
        .map_err(|_| UNKNOWN)?;
    redis::from_redis_value(&response).map_err(|_| UNKNOWN)
}

fn binding(item: &Item) -> Result<&ReservationRef> {
    let r = item.reservation.as_ref().ok_or(INVALID)?;
    if item.request_hash.is_empty()
        || r.org_id.is_empty()
        || r.operation_id.is_empty()
        || r.attempt_no == 0
        || r.hold_id.is_empty()
        || r.box_id.is_empty()
        || r.region_id.is_empty()
        || r.runner_id.is_empty()
        || r.startup_estimate.is_none()
        || !r
            .requested
            .is_some_and(|v| v.cpu_milli > 0 && v.memory_mib > 0)
    {
        return Err(INVALID);
    }
    Ok(r)
}

fn operation(item: &Item) -> Result<CreateOperation> {
    let r = binding(item)?;
    Ok(CreateOperation {
        operation_id: r.operation_id.clone(),
        box_id: r.box_id.clone(),
        request_hash: item.request_hash.clone(),
        org_id: r.org_id.clone(),
        slice_id: SLICE.into(),
        requested: r.requested.ok_or(INVALID)?,
        required_caps: item.required_caps.clone(),
        mode: "auto".into(),
        allowed_regions: vec![r.region_id.clone()],
        preferred_region: None,
        ordered_tags: vec!["default".into()],
        phase: "bound".into(),
        op_rev: 1,
        pod_uid: None,
        enqueued_ms: None,
        deadline_ms: None,
        round_id: 1,
        attempt_no: r.attempt_no,
        quota_hold_id: Some(r.operation_id.clone()),
        target_region_id: Some(r.region_id.clone()),
        runner_id: Some(r.runner_id.clone()),
        hold_id: Some(r.hold_id.clone()),
    })
}

fn hold(r: &ReservationRef) -> Result<Fields> {
    ResourceReservation {
        org_id: r.org_id.clone(),
        operation_id: r.operation_id.clone(),
        box_id: r.box_id.clone(),
        attempt_no: r.attempt_no,
        hold_id: r.hold_id.clone(),
        region_id: r.region_id.clone(),
        runner_id: r.runner_id.clone(),
        host_epoch: r.host_epoch,
        ledger_epoch: r.ledger_epoch,
        stream_epoch: r.stream_epoch,
        accepted_seq: None,
        policy_version: r.policy_version,
        requested: r.requested.ok_or(INVALID)?,
        startup_estimate: r.startup_estimate.ok_or(INVALID)?,
        state: "held".into(),
    }
    .fields()
    .map_err(|_| INVALID)
}

async fn organization(
    cache: &Valkey,
    op: &CreateOperation,
    action: &str,
    keyed: bool,
    body: &str,
    pod: &str,
) -> Result<Option<Value>> {
    let org = &op.org_id;
    let keys = [
        Key::Operation(SLICE, &op.operation_id),
        Key::Quota(SLICE, org),
        Key::QueueLimit(SLICE, org),
        Key::Queue(SLICE, pod),
    ];
    let fields = op.fields().map_err(|_| INVALID)?;
    let reply = run(
        cache,
        ORG,
        &keys,
        &[
            action.into(),
            json!(fields).to_string(),
            u8::from(keyed).to_string(),
            body.into(),
            pod.into(),
            now().to_string(),
        ],
    )
    .await?;
    match reply.as_str() {
        "ok" => Ok(None),
        "mismatch" => Err(ApiError::new(409, "idempotency_request_mismatch")),
        "busy" => Err(ApiError::new(409, "idempotency_in_progress")),
        "quota" | "full" => Err(ApiError::new(429, "resource_exhausted")),
        "failed" => Err(ApiError::new(503, "startup_failed")),
        "timeout" => Err(ApiError::new(408, "queue_timeout")),
        "cancelled" => Err(ApiError::new(409, "queue_cancelled")),
        _ => reply
            .strip_prefix("replay:")
            .ok_or(UNKNOWN)
            .and_then(|s| serde_json::from_str(s).map(Some).map_err(|_| UNKNOWN)),
    }
}

pub async fn reserve(cache: &Valkey, item: &Item, keyed: bool) -> Result<Option<Value>> {
    reserve_candidates(cache, std::slice::from_ref(item), keyed)
        .await
        .map(|(_, v)| v)
}

/// One target at a time. A candidate may change only after the previous host
/// has durably marked the old hold closed before send authorization.
pub async fn reserve_candidates(
    cache: &Valkey,
    items: &[Item],
    keyed: bool,
) -> Result<(usize, Option<Value>)> {
    let first = items.first().ok_or(INVALID)?;
    let mut op = operation(first)?;
    let original = binding(first)?;
    for (index, item) in items.iter().enumerate() {
        let r = binding(item)?;
        if r.operation_id != original.operation_id
            || r.box_id != original.box_id
            || r.org_id != original.org_id
            || item.request_hash != first.request_hash
            || item.required_caps != first.required_caps
            || r.region_id != original.region_id
            || r.requested != original.requested
            || original
                .attempt_no
                .checked_add(u32::try_from(index).map_err(|_| INVALID)?)
                != Some(r.attempt_no)
        {
            return Err(INVALID);
        }
        hold(r)?;
        Key::Hold(&r.runner_id, &r.operation_id, r.attempt_no)
            .name("local")
            .map_err(|_| INVALID)?;
    }
    if let Some(previous) = organization(cache, &op, "reserve", keyed, "", "api").await? {
        return Ok((0, Some(previous)));
    }
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            let mut next = operation(item)?;
            next.op_rev = op.op_rev + 1;
            organization(
                cache,
                &next,
                "rebind",
                false,
                op.hold_id.as_deref().ok_or(INVALID)?,
                "api",
            )
            .await?;
            op = next;
        }
        match authorize(cache, item, &op, hold(binding(item)?)?).await {
            Ok(()) => return Ok((index, None)),
            Err(e) if e.code == "host_unavailable" => continue,
            Err(e) => return Err(e),
        }
    }
    organization(cache, &op, "release", false, "", "api").await?;
    Err(ApiError::new(503, "host_unavailable"))
}

async fn authorize(
    cache: &Valkey,
    item: &Item,
    op: &CreateOperation,
    fields: Fields,
) -> Result<()> {
    let r = binding(item)?;
    let runner = &r.runner_id;
    let keys = [
        Key::Registration(runner),
        Key::Snapshot(runner),
        Key::Ledger(runner),
        Key::Hold(runner, &r.operation_id, r.attempt_no),
    ];
    let reply = run(
        cache,
        HOST,
        &keys,
        &[
            json!(fields).to_string(),
            item.control_rev.to_string(),
            now().to_string(),
            json!(item.required_caps).to_string(),
        ],
    )
    .await?;
    match reply.as_str() {
        "ok" => {
            organization(cache, op, "authorize", false, "", "api").await?;
            Ok(())
        }
        "unavailable" => Err(ApiError::new(503, "host_unavailable")),
        _ => Err(UNKNOWN),
    }
}

/// No host is reserved while the originating pod owns a queue position.
pub async fn enqueue(
    cache: &Valkey,
    mut op: CreateOperation,
    keyed: bool,
    pod: &str,
    remaining_ms: u64,
    reserve_ms: u64,
) -> Result<Option<Value>> {
    if op.slice_id != SLICE
        || op.hold_id.is_some()
        || op.quota_hold_id.is_some()
        || op.runner_id.is_some()
        || op.target_region_id.is_some()
        || op.attempt_no != 0
    {
        return Err(INVALID);
    }
    let start = now();
    op.phase = "queued".into();
    op.op_rev = 1;
    op.enqueued_ms = Some(start);
    // Let the script replay a previous result even when the new budget is zero.
    let budget = queue_deadline(start, remaining_ms, reserve_ms).unwrap_or(start);
    op.deadline_ms = Some(op.deadline_ms.unwrap_or(budget).min(budget));
    op.pod_uid = Some(pod.into());
    organization(cache, &op, "enqueue", keyed, "", pod).await
}

/// Retry a declined binding only after the host has durably closed it and
/// the quota script has recorded a refund. The original Pod keeps its deadline.
/// The supplied budget applies to requests that have never waited before.
pub async fn requeue(
    cache: &Valkey,
    previous: &Item,
    pod: &str,
    release_revision: u64,
    remaining_ms: u64,
    reserve_ms: u64,
) -> Result<()> {
    let mut op = operation(previous)?;
    let r = binding(previous)?;
    let mut closed = hold(r)?;
    closed.insert("state".into(), "closed".into());
    // A missing record, a different generation, or an ambiguous response
    // requires reconciliation. Only a terminal refusal is safe across slots.
    const VERIFY: &str = concat!(
        include_str!("core.lua"),
        r#"
        local record = read(KEYS[1])
        for k,v in pairs(cjson.decode(ARGV[1])) do
            if record[k] ~= v then return 'unknown' end
        end
        if record.accepted_seq then return 'unknown' end
        return 'closed'
        "#
    );
    let proof = run(
        cache,
        VERIFY,
        &[Key::Hold(&r.runner_id, &r.operation_id, r.attempt_no)],
        &[json!(closed).to_string()],
    )
    .await?;
    if proof != "closed" {
        return Err(UNKNOWN);
    }
    op.op_rev = release_revision;
    let start = now();
    op.deadline_ms = Some(queue_deadline(start, remaining_ms, reserve_ms).unwrap_or(start));
    organization(cache, &op, "requeue", false, "", pod).await?;
    Ok(())
}

pub async fn cancel(cache: &Valkey, op: &CreateOperation, pod: &str) -> Result<()> {
    organization(cache, op, "cancel", false, "", pod).await?;
    Ok(())
}

pub async fn dequeue(cache: &Valkey, item: &Item, pod: &str, revision: u64) -> Result<()> {
    let mut op = operation(item)?;
    let fields = hold(binding(item)?)?;
    op.op_rev = revision;
    organization(cache, &op, "take", false, "", pod).await?;
    op.op_rev = revision.checked_add(1).ok_or(UNKNOWN)?;
    let outcome = authorize(cache, item, &op, fields).await;
    if matches!(
        outcome,
        Err(ApiError {
            code: "host_unavailable",
            ..
        })
    ) {
        organization(cache, &op, "release", false, "", "api").await?;
    }
    outcome
}

/// Invoke only after the primary commit was verified. A failed startup must
/// additionally have an accounted release, independent of the FAILED receipt.
pub async fn settle(cache: &Valkey, item: &Item, response: &Value, started: bool) -> Result<()> {
    let op = operation(item)?;
    if !started {
        let r = binding(item)?;
        let done = run(
            cache,
            "return redis.call('HGET',KEYS[1],'released')",
            &[Key::Hold(&r.runner_id, &r.operation_id, r.attempt_no)],
            &[],
        )
        .await?;
        if done != "1" {
            return Err(UNKNOWN);
        }
    }
    organization(
        cache,
        &op,
        if started { "settle" } else { "failed" },
        false,
        &response.to_string(),
        "api",
    )
    .await?;
    Ok(())
}

pub async fn apply(cache: &Valkey, batch: &CapacityBatch) -> Result<CapacityAck> {
    if batch.events.is_empty() || batch.events.len() > 512 {
        return Err(INVALID);
    }
    let mut keys = vec![
        Key::Ledger(&batch.runner_id),
        Key::Uncovered(&batch.runner_id),
    ];
    let mut args=vec![json!({"runner_id":batch.runner_id,"host_epoch":batch.host_epoch.to_string(),
        "ledger_epoch":batch.ledger_epoch.to_string(),"stream_epoch":batch.stream_epoch.to_string()}).to_string()];
    for event in &batch.events {
        let amount = event.resources.ok_or(INVALID)?;
        let kind = match event.kind() {
            CapacityKind::Accept => "accept",
            CapacityKind::Release => "release",
            _ => return Err(INVALID),
        };
        if event.event_seq == 0 || amount == Default::default() {
            return Err(INVALID);
        }
        keys.push(Key::Hold(
            &batch.runner_id,
            &event.operation_id,
            event.attempt_no,
        ));
        args.push(json!({"seq":event.event_seq.to_string(),"org_id":event.org_id,"operation_id":event.operation_id,
            "box_id":event.box_id,"attempt_no":event.attempt_no.to_string(),"hold_id":event.hold_id,"kind":kind,
            "host_epoch":event.origin_host_epoch.to_string(),"ledger_epoch":event.origin_ledger_epoch.to_string(),
            "cpu_milli":amount.cpu_milli.to_string(),"mem_mib":amount.memory_mib.to_string(),"disk_bytes":amount.disk_bytes.to_string()}).to_string());
    }
    let applied_through = run(cache, CAPACITY, &keys, &args)
        .await?
        .parse()
        .map_err(|_| UNKNOWN)?;
    Ok(CapacityAck {
        runner_id: batch.runner_id.clone(),
        host_epoch: batch.host_epoch,
        ledger_epoch: batch.ledger_epoch,
        stream_epoch: batch.stream_epoch,
        applied_through,
    })
}
