//! Reconcile the current Runner-owned physical sample with the API ledger.
//! Adoption never acknowledges an event or replaces logical allocations.
use crate::ApiError;
use cp_contracts::redis::Key;
use cp_valkey::Valkey;

const ALIGN: &str = concat!(include_str!("core.lua"), include_str!("align.lua"));
const UNKNOWN: ApiError = ApiError::new(503, "sample_alignment_unknown");

/// Return the adopted snapshot sequence. Retry after contiguous event replay if
/// the sample leads the ledger. A stale or inconsistent sample blocks dispatch.
pub async fn adopt(cache: &Valkey, runner: &str) -> Result<u64, ApiError> {
    let names = [
        Key::Registration(runner),
        Key::Snapshot(runner),
        Key::Ledger(runner),
        Key::Uncovered(runner),
    ]
    .map(|key| key.name("local"))
    .into_iter()
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| ApiError::new(400, "invalid_runner"))?;
    let keys = names.iter().map(String::as_str).collect::<Vec<_>>();
    let now = chrono::Utc::now().timestamp_millis().to_string();
    let reply = cache
        .eval(ALIGN, &keys, &[runner, &now])
        .await
        .map_err(|_| UNKNOWN)?;
    let result: String = redis::from_redis_value(&reply).map_err(|_| UNKNOWN)?;
    match result.as_str() {
        "events" => Err(ApiError::new(503, "capacity_events_pending")),
        "refresh" => Err(ApiError::new(503, "fresh_snapshot_required")),
        "invalid" => Err(ApiError::new(503, "inconsistent_runner_snapshot")),
        sequence => sequence.parse().map_err(|_| UNKNOWN),
    }
}
