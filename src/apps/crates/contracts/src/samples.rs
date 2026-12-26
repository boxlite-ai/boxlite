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
        binary_digest: format!("sha256:{}", "ab".repeat(32)),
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

/// Synthetic records for native dispatch consumers. The producer assigns
/// the process once and uses it for all three independent hashes.
pub fn native_host(
    now: u64,
    state: State,
) -> (
    crate::redis::native::RunnerInfo,
    crate::redis::native::RunnerSnapshot,
    crate::redis::native::RunnerLedger,
) {
    use crate::redis::native::*;
    let (r, s, l) = host(now, state);
    let process = "00000000-0000-4000-8000-000000000008".to_string();
    (
        RunnerInfo {
            runner_id: r.runner_id,
            project_id: r.project_id,
            vm_instance_id: r.vm_instance_id,
            region_id: r.region_id,
            zone: r.zone,
            tag: r.tag,
            physical: r.physical,
            data_disk_ref: r.data_disk_ref,
            runner_process_id: process.clone(),
            boot_seq: 1,
            control_rev: r.control_rev,
            draining: r.draining,
            rpc_addr: r.rpc_addr,
            route_until_ms: r.route_until_ms,
            runtime_version: r.runtime_version,
            rpc_version: "dispatch-v1".into(),
            supported_wire_formats: r.supported_wire_formats,
            capabilities: r.capabilities,
            image_digest: format!("sha256:{}", "cc".repeat(32)),
            binary_digest: r.binary_digest,
        },
        RunnerSnapshot {
            runner_id: s.runner_id,
            region_id: s.region_id,
            runner_process_id: process.clone(),
            ledger_epoch: s.ledger_epoch,
            stream_epoch: s.stream_epoch,
            heartbeat_seq: s.heartbeat_seq,
            heartbeat_at_ms: s.heartbeat_at_ms,
            heartbeat_valid_until_ms: s.heartbeat_valid_until_ms,
            snapshot_seq: s.snapshot_seq,
            snapshot_at_ms: s.snapshot_at_ms,
            snapshot_valid_until_ms: s.snapshot_valid_until_ms,
            health: s.health,
            applied_control_rev: s.applied_control_rev,
            accepting_create: s.accepting_create,
            accepting_start: s.accepting_start,
            physical: s.physical,
            usage: s.usage,
            ..Default::default()
        },
        RunnerLedger {
            runner_id: l.runner_id,
            region_id: l.region_id,
            runner_process_id: process,
            ledger_epoch: l.ledger_epoch,
            stream_epoch: l.stream_epoch,
            revision: l.revision,
            applied_snapshot_seq: l.applied_snapshot_seq,
            policy_version: l.policy_version,
            ..Default::default()
        },
    )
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

/// Two independent creations with interleaved results and an exact duplicate.
/// Use the original bytes in replay tests, including unknown protobuf fields.
pub fn mixed_reports(now_ms: u64) -> Vec<crate::rpc::Event> {
    use crate::rpc::{Event, RunnerResult};
    use prost::Message;
    let build = |i: u32, kind: &str| {
        let op = queued(i, now_ms);
        let result = RunnerResult {
            result_id: format!("result-{i}-{kind}"),
            operation_id: op.operation_id.clone(),
            attempt_no: 1,
            hold_id: format!("hold-{i}"),
            org_id: ORG.into(),
            box_id: op.box_id,
            runner_id: RUNNER.into(),
            host_epoch: 1,
            kind: kind.into(),
            instance_id: (kind == "STARTED").then(|| format!("instance-{i}")),
            run_epoch: (kind == "STARTED").then_some(1),
            error_code: (kind == "FAILED").then(|| "startup_failed".into()),
            occurred_at_ms: now_ms,
            wire_version: 1,
        };
        Event {
            org_id: ORG.into(),
            operation_id: op.operation_id,
            attempt_no: 1,
            status: kind.into(),
            result_bytes: result.encode_to_vec(),
            ..Default::default()
        }
    };
    let started = build(1, "STARTED");
    vec![
        build(1, "ACK"),
        build(2, "ACK"),
        build(2, "FAILED"),
        started.clone(),
        started,
    ]
}

/// A gap, a repaired prefix and a repeated delivery, all in one stream.
pub fn capacity_replay() -> Vec<CapacityBatch> {
    let accept = |i: u32| {
        let op = queued(i, 0);
        CapacityEvent {
            event_seq: u64::from(i),
            operation_id: op.operation_id,
            attempt_no: 1,
            hold_id: format!("hold-{i}"),
            box_id: op.box_id,
            kind: CapacityKind::Accept as i32,
            resources: Some(op.requested),
            org_id: ORG.into(),
            origin_host_epoch: 1,
            origin_ledger_epoch: 1,
        }
    };
    let batch = |events| CapacityBatch {
        runner_id: RUNNER.into(),
        host_epoch: 1,
        ledger_epoch: 1,
        stream_epoch: 1,
        events,
    };
    let prefix = batch(vec![accept(1), accept(2)]);
    vec![batch(vec![accept(2)]), prefix.clone(), prefix]
}
