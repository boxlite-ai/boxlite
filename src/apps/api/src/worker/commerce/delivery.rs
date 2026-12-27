use super::{HTTP_BUDGET, Worker, timeout};
use crate::store::usage::Batch;
use cp_commerce::ClosedPeriod;
use cp_common::error::Kind;
use std::{collections::VecDeque, time::Duration};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_REQUESTS: usize = 32;

// Static v1 keys, timestamps, event key and decimal values fit in 512 bytes.
// Each byte of identifier text needs at most six bytes as a JSON escape.
fn size(period: &ClosedPeriod) -> usize {
    let a = &period.allocation;
    512 + 6 * (a.organization_id.len() + a.box_id.len() + a.region.len())
}

impl Worker {
    pub(super) async fn deliver(&self) -> Result<bool, sqlx::Error> {
        let batch = self.usage.claim().await?;
        if batch.ids.is_empty() {
            return Ok(false);
        }
        // Expiry makes an interrupted send recoverable by a different Pod.
        match timeout(Duration::from_secs(40), self.publish(batch)).await {
            Ok(result) => result?,
            Err(_) => tracing::warn!("usage batch timed out, preserving unacknowledged claims"),
        }
        Ok(true)
    }

    pub(super) async fn publish(&self, batch: Batch) -> Result<(), sqlx::Error> {
        let mut groups = VecDeque::new();
        let (mut start, mut bytes) = (0, 16);
        for (i, period) in batch.periods.iter().enumerate() {
            if bytes + size(period) > MAX_BYTES && i > start {
                groups.push_back(start..i);
                start = i;
                bytes = 16;
            }
            bytes += size(period);
        }
        groups.push_back(start..batch.ids.len());
        let mut requests = 0;
        while let Some(range) = groups.pop_front() {
            let periods = &batch.periods[range.clone()];
            let mut accepted = false;
            if requests < MAX_REQUESTS && size(&periods[0]) + 16 <= MAX_BYTES {
                requests += 1;
                match timeout(HTTP_BUDGET, self.client.publish_usage(periods)).await {
                    Ok(Ok(())) => accepted = true,
                    Ok(Err(e)) if e.kind() == Kind::Permanent && range.len() > 1 => {
                        // A malformed entry can reject the entire HTTP batch.
                        // Bisect explicit rejections only. An uncertain write
                        // must wait for a fresh claim of the original records.
                        let mid = range.start + range.len() / 2;
                        groups.push_back(range.start..mid);
                        groups.push_back(mid..range.end);
                        continue;
                    }
                    _ => {}
                }
            }
            let ids = &batch.ids[range];
            let changed = self.usage.finish(&batch.claim, ids, accepted).await?;
            if !accepted || changed != ids.len() as u64 {
                tracing::warn!(
                    rows = ids.len(),
                    changed,
                    accepted,
                    "usage delivery deferred or superseded"
                );
            }
        }
        Ok(())
    }
}
