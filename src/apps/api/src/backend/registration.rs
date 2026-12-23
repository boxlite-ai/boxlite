//! The caller verifies the proof, cloud instance, attached disk, deployment plan
//! and process incarnation before supplying a grant. Never trust a peer's ID.
use crate::ApiError;
use cp_contracts::{
    redis::{HashRecord, Key},
    rpc::{CapacityAck, RegisterReply, RegisterRunner},
    runner::RunnerInfo,
};
use cp_valkey::{Effect, Valkey};
use sha2::{Digest, Sha256};

const REJECT: ApiError = ApiError::new(403, "invalid_runner_registration");
const UNKNOWN: ApiError = ApiError::new(503, "registration_pending");
const REGISTER: &str = concat!(include_str!("core.lua"), include_str!("register.lua"));

/// API-owned decisions from the authenticated deployment and recovery records.
/// A new process requires an independently verified, strictly newer host epoch.
pub struct Grant {
    pub info: RunnerInfo,
    pub ledger_epoch: u64,
    pub stream_epoch: u64,
}

/// Prototype UUIDv8. Use an unambiguous tuple of immutable VM identity fields.
pub fn runner_id(environment: &str, project: &str, zone: &str, instance: &str) -> String {
    let mut hash = Sha256::new();
    for field in [environment, project, zone, instance] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Only a verifier can provide the trusted registration. This path never stores the proof.
/// On ambiguous failure retry the same grant. Admission still requires an aligned sample and ledger.
pub async fn register(
    cache: &Valkey,
    env: &str,
    request: &RegisterRunner,
    verify: impl FnOnce(&RegisterRunner) -> Result<Grant, ApiError>,
) -> Result<RegisterReply, ApiError> {
    let grant = verify(request)?;
    let host = grant.info;
    let address = host
        .rpc_addr
        .parse::<std::net::SocketAddr>()
        .map_err(|_| REJECT)?;
    let now = chrono::Utc::now().timestamp_millis() as u64;
    if [
        env,
        &host.project_id,
        &host.vm_instance_id,
        &host.zone,
        &host.region_id,
        &host.data_disk_ref,
        &host.process_id,
        &host.image_digest,
        &host.runtime_version,
        &host.rpc_version,
    ]
    .contains(&"")
        || request.identity_proof.is_empty()
        || request.process_id != host.process_id
        || host.runner_id != runner_id(env, &host.project_id, &host.zone, &host.vm_instance_id)
        || request.rpc_addr != host.rpc_addr
        || address.port() == 0
        || address.ip().is_unspecified()
        || request.physical != Some(host.physical)
        || host.physical.cpu_milli == 0
        || host.physical.memory_mib == 0
        || request.runtime_version != host.runtime_version
        || request.rpc_version != host.rpc_version
        || request.image_digest != host.image_digest
        || !host.matches_binary(&request.binary_digest)
        || request.supported_wire_formats != host.supported_wire_formats
        || request.capabilities != host.capabilities
        || !host.supported_wire_formats.iter().any(|v| v == "prost-v1")
        || host.tag != "default"
        || host.route_until_ms <= now
        || request.stream_epoch != grant.stream_epoch
        || [
            grant.ledger_epoch,
            grant.stream_epoch,
            host.host_epoch,
            host.control_rev,
        ]
        .contains(&0)
        || request.acked_seq > request.event_seq
        || request.event_seq > cp_contracts::types::MAX_LUA
    {
        return Err(REJECT);
    }
    let reg = Key::Registration(&host.runner_id)
        .name(env)
        .map_err(|_| REJECT)?;
    let ledger = Key::Ledger(&host.runner_id).name(env).map_err(|_| REJECT)?;
    let directory = Key::Directory(&host.region_id)
        .name(env)
        .map_err(|_| REJECT)?;
    let fields = serde_json::to_string(&host.fields().map_err(|_| REJECT)?).map_err(|_| REJECT)?;
    let value = cache
        .eval(
            REGISTER,
            &[&reg, &ledger],
            &[
                &fields,
                &grant.ledger_epoch.to_string(),
                &grant.stream_epoch.to_string(),
                &request.acked_seq.to_string(),
                &request.event_seq.to_string(),
            ],
        )
        .await
        .map_err(|_| UNKNOWN)?;
    let (rev, draining, progress): (u64, bool, Option<u64>) =
        redis::from_redis_value(&value).map_err(|_| REJECT)?;
    let mut result = cache
        .pipeline(
            vec![
                redis::cmd("SADD")
                    .arg(directory)
                    .arg(&host.runner_id)
                    .clone(),
            ],
            Effect::Write,
        )
        .await
        .map_err(|_| UNKNOWN)?;
    result
        .pop()
        .ok_or(UNKNOWN)?
        .extract_error()
        .map_err(|_| UNKNOWN)?;
    Ok(RegisterReply {
        capacity_ack: progress.map(|applied_through| CapacityAck {
            runner_id: host.runner_id.clone(),
            host_epoch: host.host_epoch,
            ledger_epoch: grant.ledger_epoch,
            stream_epoch: grant.stream_epoch,
            applied_through,
        }),
        runner_id: host.runner_id,
        region_id: host.region_id,
        host_epoch: host.host_epoch,
        ledger_epoch: grant.ledger_epoch,
        control_rev: rev,
        draining,
    })
}
