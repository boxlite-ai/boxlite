use super::RunnerStore;
use crate::{ApiError, INVALID, ResultOf, VerifiedRunner};
use cp_contracts::{
    dispatch::{CapacityPosition, ControlState, RegisterRunnerRequest, RegisterRunnerResponse},
    redis::{HashRecord, Key, native::RunnerInfo},
    types::{MAX_LUA, Resources},
};
use std::net::SocketAddr;

pub(crate) enum ControlCheck<'a> {
    Retire(&'a super::Snapshot),
    Request {
        row: &'a super::Snapshot,
        until_ms: u64,
    },
}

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
        if req.protocol_version != "dispatch-v1"
            || req.runtime_version.is_empty()
            || req.disk_identity.is_empty()
            || req.identity_proof.is_empty()
            || !self.accepts(addr)
            || !(1..=MAX_LUA).contains(&req.boot_seq)
            || !(1..=MAX_LUA).contains(&req.stream_epoch)
            || req.acked_seq > req.event_seq
            || req.event_seq > MAX_LUA
            || !(1..=MAX_LUA).contains(&physical.cpu_milli)
            || !(1..=MAX_LUA).contains(&physical.mem_mib)
            || !(1..=MAX_LUA).contains(&physical.disk_bytes)
        {
            return Err(INVALID);
        }
        let info = RunnerInfo {
            runner_id: r.clone(),
            runner_process_id: p.clone(),
            project_id: verified.project_id.clone(),
            zone: verified.zone.clone(),
            vm_instance_id: verified.vm_instance_id.clone(),
            data_disk_ref: verified.data_disk_ref.clone(),
            region_id: self.cache.region.clone(),
            tag: "default".into(),
            rpc_addr: addr.to_string(),
            runtime_version: req.runtime_version.clone(),
            rpc_version: req.protocol_version.clone(),
            physical: Resources {
                cpu_milli: physical.cpu_milli,
                memory_mib: physical.mem_mib,
                disk_bytes: physical.disk_bytes,
            },
            capabilities: req.capabilities.clone(),
            control_rev: control.control_version,
            draining: control.draining,
            boot_seq: req.boot_seq,
            binary_digest: req.binary_digest.clone(),
            image_digest: req.image_digest.clone(),
            supported_wire_formats: req.supported_wire_formats.clone(),
            route_until_ms: 0,
        };
        info.check_identity(&verified.project_id, &self.cache.region)
            .map_err(|_| INVALID)?;
        if !info.matches_binary(&verified.binary_digest) {
            return Err(ApiError::new(403, "runner_forbidden"));
        }
        let mut fields = info.fields().map_err(|_| INVALID)?;
        // Only a fresh verification or new process can reset a timed-out route.
        fields.remove("route_until_ms");
        fields.insert("disk_identity".into(), req.disk_identity.clone());
        fields.insert("stream_epoch".into(), req.stream_epoch.to_string());
        fields.insert("retiring".into(), u8::from(control.retiring).to_string());
        serde_json::to_string(&fields).map_err(|_| INVALID)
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
        self.publish(&[r]).await?;
        Ok(RegisterRunnerResponse {
            runner_id: req.runner_id,
            runner_process_id: req.runner_process_id,
            curated_image_refs: Vec::new(),
            ledger_epoch: self.cache.epoch,
            region_id: self.cache.region.clone(),
            position: Some(CapacityPosition {
                ledger_epoch: self.cache.epoch,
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
        self.control(change, None).await
    }

    pub async fn control(
        &self,
        change: &crate::DrainChange,
        check: Option<ControlCheck<'_>>,
    ) -> ResultOf<u64> {
        let id = &change.runner_id;
        if change.plan_id.trim().is_empty() || !(1..MAX_LUA).contains(&change.control_rev) {
            return Err(INVALID);
        }
        let mut keys = vec![
            self.cache.key(Key::Registration(id))?,
            self.cache.key(Key::Ledger(id))?,
        ];
        let mut args = vec![
            id.clone(),
            change.runner_process_id.clone(),
            self.cache.region.clone(),
            self.cache.epoch.to_string(),
            change.plan_id.clone(),
            change.control_rev.to_string(),
            u8::from(change.draining).to_string(),
        ];
        if let Some(ControlCheck::Retire(row) | ControlCheck::Request { row, .. }) = &check {
            keys.push(self.cache.key(Key::Snapshot(id))?);
            for fields in [&row.registration, &row.ledger, &row.sample] {
                args.push(serde_json::to_string(fields).map_err(|_| INVALID)?);
            }
        }
        if let Some(ControlCheck::Request { until_ms, .. }) = &check {
            args.push(until_ms.to_string());
        }
        let version: u64 = self
            .cache
            .eval(
                include_str!("../control.lua"),
                &keys,
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
            )
            .await?;
        if version == 0 {
            return Err(ApiError::new(409, "runner_control_changed"));
        }
        let unchanged = matches!(check,
            Some(ControlCheck::Retire(row) | ControlCheck::Request { row, .. })
                if row.host.control.control_version == version);
        if !unchanged {
            self.notify(id).await;
        }
        Ok(version)
    }
}
