//! Verify a complete burst backlog in memory, without contacting a cloud API.
use cp_autoscaler::{Waiting, assess, effective};
use cp_contracts::samples::{queued, quota, unit};
use serde_json::json;
use std::time::Instant;

fn check(count: u32) -> (usize, u128, u128) {
    let start = Instant::now();
    let rows: Vec<_> = (0..count)
        .map(|i| Waiting {
            operation: queued(i, 0),
            pod: "api".into(),
            deadline_ms: 1000,
        })
        .collect();
    let mut grant = quota();
    grant.used = 0;
    grant.granted = count.into();
    grant.org_limit = Some(count.into());
    grant.queued_count = count.into();
    grant.queue_granted = count.into();
    grant.max_queued_per_org = count.into();
    let scan = Instant::now();
    let demand = effective(10, "us-east5", &rows, &[grant]).expect("complete queue");
    let result = assess(10, "us-east5", &[], &demand, unit()).expect("capacity");
    assert!(result.complete);
    assert_eq!(result.missing_hosts, count);
    assert_eq!(demand.count, count as usize);
    (
        demand.count,
        (scan - start).as_micros(),
        scan.elapsed().as_micros(),
    )
}

fn main() {
    let (rows, build, scan) = check(1_000_000);
    println!(
        "{}",
        json!({"queued":rows,"build_us":build,"scan_us":scan,"scope":"one in-memory backlog and fixed clock, no cloud allocation"})
    );
}

#[test]
fn accounts_for_each_unique_operation() {
    assert_eq!(check(100).0, 100);
}
