//! Synthetic single-region inputs shared by the isolated examples.
use crate::{config::*, runner::*, scheduling::*, types::Resources};
pub const RUNNER: &str = "00000000-0000-4000-8000-000000000007";
pub const ORG: &str = "00000000-0000-4000-8000-000000000042";
pub fn pool() -> PoolConfig {
    PoolConfig {
        config_version: 1,
        min_instances: 1,
        max_instances: 10,
        regions: vec![RegionInfo {
            region_id: "us-east5".into(),
            allow_create: true,
            allow_scale_out: true,
            min_instances: 1,
            max_instances: 10,
            policy_version: 1,
            zones: vec!["us-east5-a".into()],
            machine_types: vec!["test-machine".into()],
        }],
    }
}
pub fn unit() -> Resources {
    Resources {
        cpu_milli: 1000,
        memory_mib: 512,
        disk_bytes: 1024,
    }
}
#[derive(Clone, Copy, Debug)]
pub enum State {
    Ready,
    Expired,
    Draining,
    Full,
}
pub fn host(now: u64, state: State) -> (RunnerInfo, RunnerSnapshot, RunnerLedger) {
    let region_id = String::from("us-east5");
    let runner_id = RUNNER.to_owned();
    let draining = matches!(state, State::Draining);
    let valid = if matches!(state, State::Expired) {
        now
    } else {
        now.saturating_add(15000)
    };
    let physical = Resources {
        cpu_milli: 8000,
        memory_mib: 4096,
        disk_bytes: 8192,
    };
    let zero = Resources::default();
    let info = RunnerInfo {
        runner_id: runner_id.clone(),
        project_id: "local".into(),
        vm_instance_id: "7".into(),
        region_id: region_id.clone(),
        zone: "us-east5-a".into(),
        tag: "default".into(),
        physical,
        data_disk_ref: "local".into(),
        process_id: "test".into(),
        host_epoch: 1,
        control_rev: 1,
        draining,
        rpc_addr: "127.0.0.1:0".into(),
        route_until_ms: valid,
        runtime_version: "mock".into(),
        rpc_version: "1".into(),
        supported_wire_formats: vec!["prost-v1".into()],
        capabilities: vec!["isolation".into(), "resource_limits".into()],
        image_digest: "test".into(),
    };
    let s = RunnerSnapshot {
        runner_id: runner_id.clone(),
        region_id: region_id.clone(),
        host_epoch: 1,
        ledger_epoch: 1,
        stream_epoch: 1,
        sampled_through: 0,
        heartbeat_seq: 1,
        heartbeat_at_ms: now,
        heartbeat_valid_until_ms: valid,
        snapshot_seq: 1,
        snapshot_at_ms: now,
        snapshot_valid_until_ms: valid,
        health: "ready".into(),
        applied_control_rev: Some(1),
        accepting_create: !draining,
        accepting_start: !draining,
        physical,
        host_overhead: zero,
        reserved: zero,
        allocated: zero,
        usage: if matches!(state, State::Full) {
            physical
        } else {
            zero
        },
        pending_start: zero,
        pending_write_bytes: 0,
        event_seq: 0,
        acked_seq: 0,
        pending_exec_events: 0,
        orphan_candidates: None,
    };
    let ledger = RunnerLedger {
        runner_id,
        region_id,
        host_epoch: 1,
        ledger_epoch: 1,
        stream_epoch: 1,
        applied_through: 0,
        allocated: zero,
        revision: 1,
        applied_snapshot_seq: 1,
        sampled_through: 0,
        policy_version: 1,
        held: zero,
        held_estimate: zero,
    };
    (info, s, ledger)
}
pub fn queued(i: u32, now: u64) -> CreateOperation {
    CreateOperation {
        operation_id: format!("op{i}"),
        box_id: format!("bx{i:010}"),
        request_hash: "test".into(),
        org_id: ORG.into(),
        slice_id: "07".into(),
        requested: unit(),
        required_caps: vec!["isolation".into()],
        mode: "auto".into(),
        allowed_regions: vec!["us-east5".into()],
        preferred_region: None,
        ordered_tags: vec!["default".into()],
        phase: "queued".into(),
        op_rev: 1,
        pod_uid: Some("api".into()),
        enqueued_ms: Some(now),
        deadline_ms: now.checked_add(1000),
        round_id: 1,
        attempt_no: 0,
        quota_hold_id: None,
        target_region_id: None,
        runner_id: None,
        hold_id: None,
    }
}
pub fn quota() -> OrganizationQuota {
    OrganizationQuota {
        org_id: ORG.into(),
        slice_id: "07".into(),
        quota_version: 1,
        org_limit: Some(100),
        granted: 15,
        held: 0,
        used: 10,
        limit_version: 1,
        max_queued_per_org: 100,
        queue_granted: 100,
        queued_count: 10,
    }
}
