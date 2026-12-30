//! Read committed state on the Rig's independent connection while the owner is paused.
use super::*;

pub(super) enum Snapshot<'a> {
    Baseline,
    Waiting(&'a Write),
    Done(&'a Write),
}

pub(super) struct Saved {
    record: Fields,
    expiry_range: std::ops::RangeInclusive<u64>,
}

impl Saved {
    pub(super) fn unchanged(&self, other: &Self) -> Test {
        require(
            self.record == other.record
                && self.expiry_range.start() <= other.expiry_range.end()
                && other.expiry_range.start() <= self.expiry_range.end(),
            "terminal result or expiry changed",
        )
    }
}

impl Case<'_> {
    pub(super) fn creating(&self, id: &str) -> Test<String> {
        Ok(format!(
            "{}:creating",
            Key::Operation(SLICE, id).name(&self.rig.cfg.environment)?
        ))
    }

    pub(super) async fn controls(&self, queued: bool) -> Test<(Fields, Fields)> {
        let org = &self.rig.inventory.org;
        let grant = self.rig.fields(Key::Entitlements(org)).await?;
        let quota = self.rig.fields(Key::Quota(SLICE, org)).await?;
        let limit = self.rig.fields(Key::QueueLimit(SLICE, org)).await?;
        require(
            grant["entitlements"] == "active"
                && grant["quota_version"] == "9"
                && grant["expires_at_ms"] == self.expires.to_string()
                && now() < self.expires
                && grant["org_limit"] == "2"
                && grant["unlimited"] == "0",
            "changed or expired entitlement",
        )?;
        require(
            quota["granted"] == "2"
                && quota["quota_version"] == "9"
                && !quota.contains_key("round")
                && !quota.contains_key("frozen"),
            "changed or frozen quota",
        )?;
        require(
            limit["limit_version"] == "3"
                && limit["queue_granted"] == "1"
                && limit["queued_count"] == u64::from(queued).to_string(),
            "queue grant or occupancy",
        )?;
        Ok((quota, limit))
    }

    pub(super) async fn sample(&self, snapshot: Snapshot<'_>) -> Test<Fields> {
        let mut db = self.rig.redis.clone();
        let (waiter, queued, revisions) = match snapshot {
            Snapshot::Baseline => (None, false, 0),
            Snapshot::Waiting(write) => (Some(write), true, 1),
            Snapshot::Done(write) => (Some(write), false, 2),
        };
        let before = self.controls(queued).await?;
        let record: Fields = db.hgetall(&self.record).await?;
        let held: Fields = db.hgetall(format!("{}:held", self.quota)).await?;
        let used: Fields = db.hgetall(format!("{}:used", self.quota)).await?;
        let pending: Fields = db.hgetall(format!("{}:pending", self.quota)).await?;
        require(
            held.is_empty() && before.0["held"] == held.len().to_string(),
            "unexpected hold",
        )?;
        require(
            used == Fields::from([(self.first.box_id.clone(), self.first.operation_id.clone())])
                && before.0["used"] == used.len().to_string(),
            "unexpected ownership",
        )?;
        let mut expected = Fields::new();
        if let Some(write) = waiter.filter(|_| queued) {
            expected.insert(self.id.clone(), write.projection.box_id.clone());
        }
        require(pending == expected, "pending operation mapping")?;
        for (suffix, receipts) in [("used", &used), ("pending", &pending)] {
            let score: Option<i64> = db
                .zscore(&self.checks, format!("{}:{suffix}", self.quota))
                .await?;
            require(
                score == (!receipts.is_empty()).then_some(-(receipts.len() as i64)),
                "receipt index",
            )?;
        }
        require(
            before.0["revision"] == (self.revision + revisions).to_string(),
            "unexpected quota revision",
        )?;

        let queue = Key::Queue(SLICE, &self.pod.to_string()).name(&self.rig.cfg.environment)?;
        let score: Option<u64> = db.zscore(&queue, &self.id).await?;
        require(
            db.zcard::<_, u64>(&queue).await? == u64::from(queued)
                && score == waiter.filter(|_| queued).map(|w| w.due),
            "queue entries",
        )?;
        if let Some(write) = waiter {
            let mapping: Option<String> = db.get(self.creating(&write.projection.box_id)?).await?;
            require(
                mapping == queued.then(|| self.id.clone()),
                "creating mapping",
            )?;
            let data: Value = serde_json::from_str(&record["data"])?;
            let op = CreateOperation::read(&record)?;
            let mut view = write.projection.clone();
            let mut payload = write.data.clone();
            if queued {
                require(record["state"] == "wait", "expected live waiter")?;
            } else {
                view.op_rev += 2;
                view.phase = "done".into();
                view.pod_uid = None;
                view.enqueued_ms = None;
                view.deadline_ms = None;
                payload["phase"] = json!("Done");
                payload["status"] = json!(503);
                payload["rev"] = json!(view.op_rev);
                require(record["state"] == "done", "expected terminal record")?;
            }
            require(
                op == view
                    && data == payload
                    && record["rev"] == view.op_rev.to_string()
                    && record["pod"] == self.pod.to_string(),
                "operation projection or saved result",
            )?;
            let index: Option<u64> = db.zscore(&self.checks, write.check_id()).await?;
            require(index == score, "operation check index")?;
            if queued {
                require(record["check"] == write.check_id(), "wrong waiter check")?;
            } else {
                let terminal = format!("{}:0:{}", self.id, view.op_rev);
                let cancelling = format!("{}:0:{}", self.id, write.projection.op_rev + 1);
                require(
                    db.zscore::<_, _, Option<u64>>(&self.checks, cancelling)
                        .await?
                        .is_none(),
                    "stale cancellation index",
                )?;
                require(
                    record["check"] == terminal
                        && db
                            .zscore::<_, _, Option<u64>>(&self.checks, terminal)
                            .await?
                            .is_none(),
                    "unexpected terminal index",
                )?;
            }
        } else {
            require(record.is_empty(), "unexpected admission record")?;
        }
        require(
            self.rig.ledger().await?["holds"] == "0",
            "unexpected Runner hold",
        )?;
        assert_no_submission(self.rig, &self.id)?;
        require(
            self.rig.runtime.starts.load(Ordering::Relaxed) == 1,
            "unexpected start",
        )?;
        require(
            record == db.hgetall::<_, Fields>(&self.record).await?
                && before == self.controls(queued).await?,
            "state changed during sample",
        )?;
        Ok(record)
    }

    // Closing a host reservation leaves a trace even after the hold count drops to zero.
    pub(super) async fn unbound(&self, binding: &Write) -> Test {
        require(
            self.rig.fields(binding.attempt_key()?).await?.is_empty(),
            "unexpected host attempt",
        )
    }

    pub(super) async fn absent(&self, write: &Write) -> Test {
        self.sample(Snapshot::Baseline).await?;
        let mapping = self.creating(&write.projection.box_id)?;
        let mut db = self.rig.redis.clone();
        require(
            !db.exists::<_, bool>(mapping).await?
                && db
                    .zscore::<_, _, Option<u64>>(&self.checks, write.check_id())
                    .await?
                    .is_none(),
            "unexpected creation mapping or check",
        )
    }

    pub(super) async fn done(&self, waiting: &Write) -> Test<Saved> {
        let mut db = self.rig.redis.clone();
        let record = self.sample(Snapshot::Done(waiting)).await?;
        let start = shard_time(&mut db, &self.record).await?;
        let ttl: i64 = db.pttl(&self.record).await?;
        require(ttl > 0, "terminal record has no expiry")?;
        let end = shard_time(&mut db, &self.record).await?;
        let expiry_range = start + ttl as u64..=end + ttl as u64;
        Ok(Saved {
            record,
            expiry_range,
        })
    }
}
