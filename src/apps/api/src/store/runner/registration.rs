use super::RunnerStore;
use crate::{ApiError, INVALID, ResultOf, VerifiedRunner};
use cp_contracts::{
    dispatch::{CapacityPosition, ControlState, RegisterRunnerRequest, RegisterRunnerResponse},
    redis::Key,
    types::MAX_LUA,
};
use std::net::SocketAddr;
use uuid::Uuid;

impl RunnerStore {
    /// Encode only verified identity and protocol data. Keep the proof out of Redis.
    fn registration_fields(
        &self,
        req: &RegisterRunnerRequest,
        verified: &VerifiedRunner,
    ) -> ResultOf<String> {
        let r = &req.runner_id;
        let p = &req.runner_process_id;
        let addr: SocketAddr = req.rpc_addr.parse().map_err(|_| INVALID)?;
        let physical = req.physical.ok_or(INVALID)?;
        let control = verified.control;
        if verified.project_id.trim().is_empty()
            || verified.data_disk_ref.trim().is_empty()
            || !cp_contracts::config::in_region(&verified.zone, &self.cache.region)
            || verified.vm_instance_id.starts_with('0')
            || !verified.vm_instance_id.bytes().all(|c| c.is_ascii_digit())
            || verified.vm_instance_id.parse::<u64>().is_err()
            || *r != verified.runner_id(&self.cache.env)
            || !(1..=MAX_LUA).contains(&control.control_version)
            || control.retiring && !control.draining
            || verified
                .drain_plan_id
                .as_ref()
                .is_some_and(|p| p.trim().is_empty() || !control.draining)
        {
            return Err(ApiError::new(403, "runner_forbidden"));
        }
        if Uuid::parse_str(p).is_err()
            || req.protocol_version != "dispatch-v1"
            || req.runtime_version.is_empty()
            || req.disk_identity.is_empty()
            || req.identity_proof.is_empty()
            || !addr.ip().is_loopback()
            || addr.port() == 0
            || !(1..=MAX_LUA).contains(&req.stream_epoch)
            || req.acked_seq > req.event_seq
            || req.event_seq > MAX_LUA
            || !(1..=MAX_LUA).contains(&physical.cpu_milli)
            || !(1..=MAX_LUA).contains(&physical.mem_mib)
            || physical.disk_bytes > MAX_LUA
        {
            return Err(INVALID);
        }
        // Redis hashes keep decimal integers as strings, including large VM IDs.
        Ok(serde_json::json!({
            "runner_id": r, "runner_process_id": p,
            "project_id": verified.project_id, "zone": verified.zone,
            "vm_instance_id": verified.vm_instance_id, "data_disk_ref": verified.data_disk_ref,
            "region_id": self.cache.region, "tag": "default",
            "rpc_addr": addr.to_string(), "disk_identity": req.disk_identity,
            "stream_epoch": req.stream_epoch.to_string(),
            "runtime_version": req.runtime_version, "rpc_version": req.protocol_version,
            "physical_cpu_milli": physical.cpu_milli.to_string(),
            "physical_mem_mib": physical.mem_mib.to_string(),
            "physical_disk_bytes": physical.disk_bytes.to_string(),
            "capabilities": serde_json::to_string(&req.capabilities).map_err(|_| INVALID)?,
            "control_rev": control.control_version.to_string(),
            "draining": if control.draining { "1" } else { "0" },
            "retiring": if control.retiring { "1" } else { "0" },
        })
        .to_string())
    }

    pub async fn register(
        &self,
        req: RegisterRunnerRequest,
        verified: VerifiedRunner,
    ) -> ResultOf<RegisterRunnerResponse> {
        let fields = self.registration_fields(&req, &verified)?;
        let r = &req.runner_id;
        let reg = self.cache.key(Key::Registration(r))?;
        let policy = self.catalog.initial_version(&self.cache).await;
        let result: Option<(u64, u64, bool, bool)> = self
            .cache
            .eval(
                concat!(
                    include_str!("../../backend/core.lua"),
                    "\n",
                    include_str!("../register.lua")
                ),
                &[
                    reg.clone(),
                    self.cache.key(Key::Ledger(r))?,
                    format!("{reg}:processes"),
                    self.cache.key(Key::Uncovered(r))?,
                ],
                &[
                    &fields,
                    &self.cache.epoch.to_string(),
                    &req.event_seq.to_string(),
                    &req.acked_seq.to_string(),
                    &crate::now().to_string(),
                    &policy.map(|v| v.to_string()).unwrap_or_default(),
                    verified.drain_plan_id.as_deref().unwrap_or_default(),
                ],
            )
            .await?;
        let Some((acked_seq, control_version, draining, retiring)) = result else {
            return Err(ApiError::new(409, "invalid_runner_incarnation"));
        };
        let _: i64 = self
            .cache
            .eval(
                "return redis.call('sadd',KEYS[1],ARGV[1])",
                &[self.cache.key(Key::Directory(&self.cache.region))?],
                &[r],
            )
            .await?;
        // Warm replicas discover new IDs through the stream. A retry by
        // this process preserves its ledger and can publish the missing ID.
        self.publish(r).await?;
        Ok(RegisterRunnerResponse {
            runner_id: req.runner_id,
            runner_process_id: req.runner_process_id,
            ledger_epoch: self.cache.epoch,
            region_id: self.cache.region.clone(),
            position: Some(CapacityPosition {
                stream_epoch: req.stream_epoch,
                acked_seq,
            }),
            control: Some(ControlState {
                control_version,
                draining,
                retiring,
            }),
        })
    }

    pub async fn set_draining(&self, change: &crate::DrainChange) -> ResultOf<u64> {
        let id = &change.runner_id;
        if change.plan_id.trim().is_empty() || !(1..MAX_LUA).contains(&change.control_rev) {
            return Err(INVALID);
        }
        let version: u64 = self
            .cache
            .eval(
                include_str!("../control.lua"),
                &[
                    self.cache.key(Key::Registration(id))?,
                    self.cache.key(Key::Ledger(id))?,
                ],
                &[
                    id,
                    &change.runner_process_id,
                    &self.cache.region,
                    &self.cache.epoch.to_string(),
                    &change.plan_id,
                    &change.control_rev.to_string(),
                    if change.draining { "1" } else { "0" },
                ],
            )
            .await?;
        if version == 0 {
            return Err(ApiError::new(409, "runner_control_changed"));
        }
        self.notify(id).await;
        Ok(version)
    }
}
