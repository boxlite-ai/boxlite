//! Rebuild missing counters only while a slice is frozen. An outstanding
//! operation keeps its grant until reconciliation proves its outcome.
use super::{
    Action, Cache, Key, Operation, Phase, Quota, ResultOf,
    allocation::{SLICES, SLOT, Slot, slice_index, unavailable},
    bucket,
};
use crate::store::operation::BUCKETS;
use cp_contracts::redis::Fields;
use uuid::Uuid;

#[derive(Default)]
struct Evidence {
    recovered: Fields,
    holds: Fields,
    owners: Fields,
    waiting: usize,
}

impl Evidence {
    // Scan only a damaged slice and return only this organisation's checks.
    // A concurrent revision can move a member during ZSCAN. Deduplicate by
    // operation, then require the recorded cardinality before reopening.
    async fn recover_pending(&mut self, cache: &Cache, org: &str, slice: &str) -> ResultOf<()> {
        let index = super::checks(cache, slice)?;
        let pattern = format!("*:create:{org}:*");
        let mut cursor = 0u64;
        loop {
            let (next, members): (u64, Vec<String>) = cache
                .eval(
                    "return redis.call('zscan',KEYS[1],ARGV[1],'MATCH',ARGV[2],'COUNT',512)",
                    std::slice::from_ref(&index),
                    &[&cursor.to_string(), &pattern],
                )
                .await?;
            for entry in members.into_iter().step_by(2) {
                let (id, _) = entry.split_once(':').ok_or_else(unavailable)?;
                let (_, box_id) = entry.rsplit_once(':').ok_or_else(unavailable)?;
                if self
                    .recovered
                    .insert(id.into(), box_id.into())
                    .is_some_and(|old| old != box_id)
                {
                    return Err(unavailable());
                }
            }
            if next == 0 {
                return Ok(());
            }
            cursor = next;
        }
    }

    async fn verify_pending(
        &mut self,
        cache: &Cache,
        org: &str,
        slice: &str,
        entries: Fields,
        witness: Option<i64>,
    ) -> ResultOf<()> {
        let count = witness
            .unwrap_or_default()
            .checked_neg()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(unavailable)?;
        if entries.len() > count {
            return Err(unavailable());
        }
        if entries.len() < count {
            tracing::warn!(%slice, "rebuilding missing receipts from operation checks");
            self.recover_pending(cache, org, slice).await?;
            if self.recovered.len() < count
                || entries
                    .iter()
                    .any(|(id, b)| self.recovered.get(id) != Some(b))
            {
                return Err(unavailable());
            }
        }
        self.verify_operations(cache, org, slice, entries).await
    }

    // Bound each pipeline while the slice is closed to new holds.
    async fn verify_operations(
        &mut self,
        cache: &Cache,
        org: &str,
        slice: &str,
        pending: Fields,
    ) -> ResultOf<()> {
        let from_checks = !self.recovered.is_empty();
        let entries = if from_checks {
            &self.recovered
        } else {
            &pending
        };
        let entries = entries.iter().collect::<Vec<_>>();
        let mut deleted = Vec::new();
        for group in entries.chunks(128) {
            let reads = group
                .iter()
                .map(|(id, _)| {
                    let key = cache.key(Key::Operation(slice, id))?;
                    Ok(redis::cmd("HMGET")
                        .arg(key)
                        .arg("data")
                        .arg("deleted")
                        .clone())
                })
                .collect::<ResultOf<_>>()?;
            let records = cache
                .batch::<(Option<String>, Option<String>)>(reads)
                .await?;
            let mut scores = Vec::new();
            let mut deadlines = Vec::new();
            for ((id, box_id), (data, removed)) in group.iter().copied().zip(records) {
                let op: Operation = serde_json::from_str(&data.ok_or_else(unavailable)?)
                    .map_err(|_| unavailable())?;
                if op.action != Action::Create
                    || op.org != org
                    || &op.id != id
                    || &op.box_id != box_id
                    || bucket(id)? != slice
                {
                    return Err(unavailable());
                }
                if from_checks && removed.as_ref() == Some(box_id) {
                    deleted.push(op.id);
                    continue;
                }
                if op.phase == Phase::Waiting && op.quota_hold_id.is_none() && op.target.is_none() {
                    let queue = cache.key(Key::Queue(slice, &op.pod))?;
                    scores.push(redis::cmd("ZSCORE").arg(queue).arg(id).clone());
                    deadlines.push(Some(op.queue_deadline));
                } else if op.phase != Phase::Waiting
                    && op.quota_hold_id.as_ref() == Some(id)
                    && op.target.is_some()
                {
                    // A primary commit may be waiting for settlement.
                    if self.owners.remove(box_id).is_some_and(|saved| saved != *id)
                        || self.holds.insert(op.box_id, op.id).is_some()
                    {
                        return Err(unavailable());
                    }
                } else {
                    return Err(unavailable());
                }
            }
            if !scores.is_empty() && cache.batch::<Option<u64>>(scores).await? != deadlines {
                return Err(unavailable());
            }
            self.waiting += deadlines.len();
        }
        for id in deleted {
            self.recovered.remove(&id);
        }
        if from_checks && self.recovered.is_empty() {
            return Err(unavailable());
        }
        Ok(())
    }
}

impl Quota {
    pub async fn repair_slice(&self, org: &str, slice: &str) -> ResultOf<()> {
        let keys = self.slices(org)?;
        let i = slice_index(slice)?;
        let (round, revision): (String, u64) = self
            .cache
            .eval(SLOT, std::slice::from_ref(&keys[i]), &["repair"])
            .await?;
        let mut slots = [Slot::default(); SLICES];
        slots[i] = Slot {
            repair: true,
            revision,
            occupied: 0,
        };
        // If another writer won, the operation will re-read its own revision.
        self.rebuild(org, &keys, &mut slots, &round).await?;
        Ok(())
    }

    pub(super) async fn rebuild(
        &self,
        org: &str,
        keys: &[String],
        slots: &mut [Slot; SLICES],
        round: &str,
    ) -> ResultOf<bool> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT box_id,operation_id FROM box_lifecycle
             WHERE org_id=$1::text::uuid AND state NOT IN ('FAILED','DESTROYED')",
        )
        .bind(org)
        .fetch_all(self.db.pool())
        .await
        .map_err(|_| unavailable())?;
        let mut evidence: [Evidence; SLICES] = std::array::from_fn(|_| Evidence::default());
        for (box_id, id) in rows {
            let i = slice_index(bucket(&id)?)?;
            evidence[i].owners.insert(box_id, id);
        }
        let missing = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.repair)
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let pending = self.cache.batch::<Fields>(
            missing
                .iter()
                .map(|&i| {
                    redis::cmd("HGETALL")
                        .arg(format!("{}:pending", keys[i]))
                        .clone()
                })
                .collect(),
        );
        let witnesses = self.cache.batch::<Option<i64>>(
            missing
                .iter()
                .map(|&i| {
                    let index = super::checks(&self.cache, BUCKETS[i])?;
                    Ok(redis::cmd("ZSCORE")
                        .arg(index)
                        .arg(format!("{}:pending", keys[i]))
                        .clone())
                })
                .collect::<ResultOf<Vec<_>>>()?,
        );
        let (pending, witnesses) = tokio::try_join!(pending, witnesses)?;
        let mut writes = tokio::task::JoinSet::new();
        for ((i, entries), witness) in missing.into_iter().zip(pending).zip(witnesses) {
            let key = &keys[i];
            let slice = BUCKETS[i];
            let proof = &mut evidence[i];
            let revision = slots[i].revision;
            if let Err(error) = proof
                .verify_pending(&self.cache, org, slice, entries, witness)
                .await
            {
                // A peer can finish repair and dequeue between the index,
                // operation and queue reads, before the final swap checks them.
                if error.code == unavailable().code
                    && self.repair_advanced(key, round, revision).await?
                {
                    return Ok(false);
                }
                tracing::warn!(%slice, "unverified quota operations, retaining reservations");
                return Err(error);
            }
            let limit = self.cache.key(Key::QueueLimit(slice, org))?;
            let checks = super::checks(&self.cache, slice)?;
            slots[i].occupied = (proof.holds.len() + proof.owners.len()) as u64;
            let proof = std::mem::take(proof);
            let cache = self.cache.clone();
            let key = key.clone();
            let round = round.to_owned();
            writes.spawn(async move {
                Self::restore(&cache, &key, limit, checks, &round, revision, &proof).await
            });
        }
        while let Some(write) = writes.join_next().await {
            if !write.map_err(|_| unavailable())?? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // A newer snapshot only invalidates this attempt. The operation script
    // must still validate the grant and deadline on the bounded retry.
    async fn repair_advanced(&self, key: &str, round: &str, revision: u64) -> ResultOf<bool> {
        let start = round.parse::<u64>().map_err(|_| unavailable())?;
        let (Some(epoch), Some(current)) = self
            .cache
            .read::<(Option<u64>, Option<u64>)>(
                redis::cmd("HMGET").arg(key).arg("round").arg("revision"),
            )
            .await?
        else {
            return Ok(false);
        };
        Ok(epoch > start || current > revision)
    }

    // Stage large ownership sets in bounded writes. A lost reply leaves
    // only short-lived scratch keys. The final swap checks the exact revision.
    async fn restore(
        cache: &Cache,
        key: &str,
        limit: String,
        checks: String,
        round: &str,
        revision: u64,
        proof: &Evidence,
    ) -> ResultOf<bool> {
        let scratch = format!("{key}:repair:{}", Uuid::new_v4());
        let held = format!("{scratch}:held");
        let used = format!("{scratch}:used");
        let pending = format!("{scratch}:pending");
        for (name, entries) in [
            (&held, &proof.holds),
            (&used, &proof.owners),
            (&pending, &proof.recovered),
        ] {
            for chunk in entries.iter().collect::<Vec<_>>().chunks(256) {
                let fields = chunk
                    .iter()
                    .flat_map(|(b, id)| [b.as_str(), id.as_str()])
                    .collect::<Vec<_>>();
                cache
                    .eval::<i64>(
                        "redis.call('hset',KEYS[1],unpack(ARGV))
                    return redis.call('expire',KEYS[1],120)",
                        std::slice::from_ref(name),
                        &fields,
                    )
                    .await?;
            }
        }
        let ok: i64 = cache
            .eval(
                concat!(
                    include_str!("evidence.lua"),
                    "\n",
                    include_str!("repair.lua")
                ),
                &[
                    key.to_owned(),
                    format!("{key}:held"),
                    format!("{key}:used"),
                    limit,
                    held,
                    used,
                    format!("{key}:pending"),
                    pending,
                    checks,
                ],
                &[
                    round,
                    &revision.to_string(),
                    &proof.holds.len().to_string(),
                    &proof.owners.len().to_string(),
                    &proof.waiting.to_string(),
                    &proof.recovered.len().to_string(),
                ],
            )
            .await?;
        if ok == -1 {
            return Ok(false);
        }
        if ok != 1 {
            tracing::warn!("quota evidence changed or is incomplete, retaining reservations");
            return Err(unavailable());
        }
        Ok(true)
    }
}
