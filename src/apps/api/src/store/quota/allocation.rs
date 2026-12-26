//! Changing or redistributing a grant is off the admission path. Close all
//! slices, count existing obligations, then atomically publish a single plan.
use super::{Denial, Entitlement, Key, Operation, Quota, ResultOf, bucket};
use crate::{ApiError, now, store::operation::BUCKETS};
use cp_contracts::{redis::Fields, types::MAX_LUA};
use tokio::task::JoinSet;

pub(super) const SLICES: usize = BUCKETS.len();
pub(super) const SLOT: &str = concat!(include_str!("evidence.lua"), "\n", include_str!("slot.lua"));
type Counts = [u64; SLICES];

pub(super) fn slice_index(slice: &str) -> ResultOf<usize> {
    BUCKETS
        .iter()
        .position(|&name| name == slice)
        .ok_or_else(unavailable)
}

#[derive(Clone, Copy, Default)]
pub(super) struct Slot {
    pub occupied: u64,
    pub revision: u64,
    pub repair: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Refresh {
    Authorization,
    Slice,
}

pub(super) fn unavailable() -> ApiError {
    Denial::Unavailable.error()
}

fn distribute(limit: Option<u64>, used: Counts, preferred: usize, requested: u16) -> Counts {
    let Some(limit) = limit else {
        return [MAX_LUA; SLICES];
    };
    let occupied = used.iter().sum::<u64>();
    // During a downgrade, releasing one Box cannot authorize another
    // until the entire organization is below the new ceiling.
    if occupied > limit {
        return [0; SLICES];
    }
    let free = limit - occupied;
    let mut grants = used.map(|count| count + free / SLICES as u64);
    let mut order: [usize; SLICES] = std::array::from_fn(|i| (preferred + i) % SLICES);
    order.sort_by_key(|&i| requested & (1 << i) == 0);
    for i in order.into_iter().take((free % SLICES as u64) as usize) {
        grants[i] += 1;
    }
    grants
}

impl Quota {
    pub(super) fn slices(&self, org: &str) -> ResultOf<Vec<String>> {
        BUCKETS
            .into_iter()
            .map(|slice| self.cache.key(Key::Quota(slice, org)))
            .collect()
    }

    // A full organization does not need a write on every subsequent denial.
    // Only use this read to refuse work. A positive answer never grants access.
    async fn full(&self, slices: &[String], grant: &Entitlement) -> ResultOf<bool> {
        let Some(limit) = grant.org_limit else {
            return Ok(false);
        };
        let rows = self
            .cache
            .batch::<Fields>(
                slices
                    .iter()
                    .map(|key| redis::cmd("HGETALL").arg(key).clone())
                    .collect(),
            )
            .await?;
        let mut total = 0;
        for row in rows {
            let number = |k: &str| {
                row.get(k)
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|n| *n <= MAX_LUA)
            };
            if number("quota_version") != Some(grant.quota_version) || number("frozen") == Some(1) {
                return Ok(false);
            }
            let (Some(used), Some(held)) = (number("used"), number("held")) else {
                return Ok(false);
            };
            total += used + held;
        }
        Ok(total >= limit)
    }

    async fn slots(
        &self,
        org: &str,
        keys: &[String],
        version: u64,
        round: u64,
        grants: Option<Counts>,
    ) -> ResultOf<Option<[Slot; SLICES]>> {
        let mut tasks = JoinSet::new();
        for (i, key) in keys.iter().enumerate() {
            let cache = self.cache.clone();
            let quota = key.clone();
            let slice = BUCKETS[i];
            let queue = cache.key(Key::QueueLimit(slice, org))?;
            let checks = super::checks(&cache, slice)?;
            tasks.spawn(async move {
                let phase = if grants.is_some() {
                    "install"
                } else {
                    "freeze"
                };
                let answer: Vec<u64> = cache
                    .eval(
                        SLOT,
                        &[
                            quota.clone(),
                            format!("{quota}:held"),
                            format!("{quota}:used"),
                            queue,
                            format!("{quota}:pending"),
                            checks,
                        ],
                        &[
                            phase,
                            &version.to_string(),
                            &round.to_string(),
                            &grants.map_or(0, |g| g[i]).to_string(),
                        ],
                    )
                    .await?;
                if answer.is_empty() {
                    return Ok(None);
                }
                let [occupied, revision, repair] = answer.as_slice() else {
                    return Err(unavailable());
                };
                Ok(Some((
                    i,
                    Slot {
                        occupied: *occupied,
                        revision: *revision,
                        repair: *repair != 0,
                    },
                )))
            });
        }
        let mut result = [Slot::default(); SLICES];
        while let Some(task) = tasks.join_next().await {
            let Some((i, slot)) = task.map_err(|_| unavailable())?? else {
                return Ok(None);
            };
            result[i] = slot;
        }
        Ok(Some(result))
    }

    pub async fn allocate(
        &self,
        op: &Operation,
        grant: &Entitlement,
        depleted: bool,
        remaining: u8,
    ) -> ResultOf<Refresh> {
        let keys = self.slices(&op.org)?;
        if depleted && self.full(&keys, grant).await? {
            return Err(Denial::Exhausted.error());
        }
        // The final read can still establish exhaustion without starting
        // a distribution that the caller has no chance to consume.
        if remaining == 0 {
            return Err(unavailable());
        }
        if now() >= grant.expires_at_ms {
            return Ok(Refresh::Authorization);
        }
        let control = [format!("{}:authorization", keys[0])];
        let version = grant.quota_version.to_string();
        let script = include_str!("authorization.lua");
        let preferred = slice_index(bucket(&op.id)?)?;
        let request = (1u16 << preferred).to_string();
        let round: String = self
            .cache
            .eval(script, &control, &["begin", &version, &request])
            .await?;
        if round.is_empty() {
            return Ok(Refresh::Authorization);
        }
        let epoch = round.parse::<u64>().map_err(|_| unavailable())?;
        let Some(mut slots) = self
            .slots(&op.org, &keys, grant.quota_version, epoch, None)
            .await?
        else {
            return Ok(Refresh::Authorization);
        };
        if slots.iter().any(|s| s.repair)
            && !self.rebuild(&op.org, &keys, &mut slots, &round).await?
        {
            return Ok(Refresh::Slice);
        }
        let counts = slots.map(|s| s.occupied);
        // One spare grant always goes to this slice. For a larger
        // remainder, prefer peers that joined the same round. A published
        // plan wins even if that temporary mask is already gone.
        let remainder = grant
            .org_limit
            .unwrap_or(0)
            .saturating_sub(counts.iter().sum())
            % SLICES as u64;
        let requested = if remainder > 1 {
            self.cache
                .read::<Option<u16>>(redis::cmd("HGET").arg(&control[0]).arg("requested"))
                .await?
                .unwrap_or_default()
        } else {
            0
        };
        let proposed = distribute(grant.org_limit, counts, preferred, requested);
        let payload = serde_json::to_string(&proposed).map_err(|_| unavailable())?;
        let agreed: String = self
            .cache
            .eval(script, &control, &["publish", &version, &round, &payload])
            .await?;
        if agreed.is_empty() {
            return Ok(Refresh::Authorization);
        }
        let grants: Counts = serde_json::from_str(&agreed).map_err(|_| unavailable())?;
        if grants.iter().any(|&n| n > MAX_LUA)
            || grant
                .org_limit
                .is_some_and(|n| grants.iter().sum::<u64>() > n)
        {
            return Err(unavailable());
        }
        if self
            .slots(&op.org, &keys, grant.quota_version, epoch, Some(grants))
            .await?
            .is_none()
        {
            return Ok(Refresh::Authorization);
        }
        let ready: String = self
            .cache
            .eval(script, &control, &["finish", &version, &round])
            .await?;
        Ok(if ready == "ok" {
            Refresh::Slice
        } else {
            Refresh::Authorization
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_remainder_serves_the_slices_that_requested_a_grant() {
        let requested = 1 | (1 << 4) | (1 << 8) | (1 << 12);
        let grants = distribute(Some(4), [0; SLICES], 8, requested);
        assert_eq!(grants, [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);

        // Demand only affects order, even if all sixteen slices request more.
        let reduced = distribute(Some(3), grants, 8, u16::MAX);
        assert_eq!(reduced, [0; SLICES]);
    }

    #[test]
    fn a_last_grant_moves_to_the_request_without_forgetting_an_occupied_slice() {
        let mut used = [0; SLICES];
        used[5] = 19;
        let grants = distribute(Some(20), used, 11, 0);
        assert_eq!(grants[5], 19);
        assert_eq!(grants[11], 1);
        assert_eq!(grants.iter().sum::<u64>(), 20);
        assert_eq!(distribute(Some(18), used, 11, 0), [0; SLICES]);
        assert_eq!(distribute(Some(19), used, 11, 0), used);
        assert_eq!(distribute(None, used, 11, 0), [MAX_LUA; SLICES]);
    }
}
