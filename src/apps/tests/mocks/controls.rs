//! Private test peers for the controller's drain and CD's release clients.
//! No real VM deletion or disk settlement is authorized by synthetic reports.
use super::{Api, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn key(v: &Value) -> Result<&str> {
    Ok(v.as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing identity")?)
}

impl Api {
    pub fn drain(&mut self, action: &str, target: &Value, now: u64) -> Result<Value> {
        let h = self
            .fleet
            .get_mut(key(&target["vm_instance_id"])?)
            .ok_or("unknown host")?;
        let owner = format!("drain:{}", key(&target["plan_id"])?);
        let rev = target["control_rev"].as_u64().ok_or("no revision")?;
        let r = &h.info;
        ensure(
            target["runner_id"] == r.runner_id
                && target["project_id"] == r.project_id
                && target["name"] == h.name
                && target["zone"] == r.zone
                && target["process_id"] == r.process_id
                && target["host_epoch"] == r.host_epoch
                && target["data_disk_ref"] == r.data_disk_ref,
        )?;
        // Ownership is checked before changing the revision. Admission still
        // requires a subsequent heartbeat acknowledging the new revision.
        let clear = h.current(now) && h.fault.is_empty();
        match action {
            "stop" if h.owner.as_ref() != Some(&owner) => {
                ensure(h.owner.is_none() && h.admitting(now) && r.control_rev == rev)?;
                h.fence(&owner, true);
            }
            "inspect" if h.owner.is_none() && h.last_resume.as_ref() == Some(&owner) => (),
            "resume" if h.owner.is_none() && h.last_resume.as_ref() == Some(&owner) => (),
            "resume" => {
                ensure(
                    h.owner.as_ref() == Some(&owner)
                        && h.current(now)
                        && h.fault.is_empty()
                        && r.control_rev == rev,
                )?;
                h.fence(&owner, false)
            }
            "stop" | "inspect" | "retire" => ensure(h.owner.as_ref() == Some(&owner))?,
            _ => return Err("unsupported drain operation".into()),
        }
        let inventory = json!({
            "reservations":u32::from(h.fault=="reserved"),"authorized_attempts":0,"pg_owners":0,
            "local_boxes":0,"active_sessions":0,"retained_data":0,"pending_cleanup":0,
            "pending_results":h.snap.pending_exec_events,"accepted_operations":0,
            "usage_persisted":false,"inventory_complete":false,"runner_retired":false,
            "ledger_epoch":h.snap.ledger_epoch,"stream_epoch":h.snap.stream_epoch,
            "event_seq":h.snap.event_seq,"snapshot_seq":h.snap.snapshot_seq,
        });
        Ok(
            json!({"target":target,"action":action,"control_rev":h.info.control_rev,
           "fence_owner":target["plan_id"],"reservations_closed":h.owner.is_some(),
           "prior_dispatches_checked":clear,"other_stops_cleared":clear,"migration_settled":clear,
           "runner_accepting":h.admitting(now),"inventory":inventory,
           "disks_reconciled":false,"credentials_revoked":false,"mock":true}),
        )
    }

    pub fn release(&mut self, action: &str, v: &Value, now: u64) -> Result<Value> {
        ensure(v["env"] == self.env && v["region"] == self.region && v["project"] == self.project)?;
        let owner = format!("release:{}", key(&v["release_id"])?);
        let mut result = json!({"release_id":v["release_id"], "verified":true, "mock":true});
        match action {
            "inventory" => {
                let plans=self.fleet.iter().map(|(id,h)| (id,json!({"plan_id":h.plan,"vm_instance_id":id,
                    "verified":true,"retiring":h.owner.as_ref().is_some_and(|o|o.starts_with("drain:")),
                    "binary_digest":h.initial_digest}))).collect::<BTreeMap<_,_>>();
                result["instances"] = json!(plans);
            }
            "capacity" => {
                let ids = v["ids"].as_array().ok_or("no targets")?;
                let available = self
                    .fleet
                    .iter()
                    .filter(|(id, h)| h.admitting(now) && !ids.iter().any(|i| i == *id))
                    .count();
                result["sufficient"] = json!(
                    self.queued == 0
                        && available >= self.minimum as usize
                        && ids
                            .iter()
                            .all(|i| i.as_str().is_some_and(|id| self.fleet.contains_key(id)))
                );
            }
            "probe" | "stop" | "resume" => {
                let hosts = v["hosts"]
                    .as_object()
                    .filter(|m| !m.is_empty())
                    .ok_or("missing hosts")?;
                let stopped = match action {
                    "probe" => v["stopped"].as_bool().ok_or("missing admission")?,
                    "stop" => false,
                    _ => true,
                };
                // Validate the entire batch before mutating any fence.
                for (id, record) in hosts {
                    let h = self.fleet.get(id).ok_or("unknown host")?;
                    ensure(h.version() == *record && h.current(now) && h.fault.is_empty())?;
                    if stopped {
                        ensure(
                            h.owner.as_ref() == Some(&owner)
                                && h.info.drained_sample(&h.snap, &h.ledger, now),
                        )?;
                    } else {
                        ensure(h.owner.is_none() && h.admitting(now))?;
                    }
                }
                if action == "probe" {
                    result["hosts"] = v["hosts"].clone();
                    result["reconciled"] = json!(true);
                    result["operations_settled"] = json!(true);
                    result["release_owns_stop"] = json!(stopped);
                    result["accepting"] = json!(!stopped);
                } else {
                    let mut revisions = BTreeMap::new();
                    for id in hosts.keys() {
                        let h = self.fleet.get_mut(id).ok_or("unknown host")?;
                        h.fence(&owner, action == "stop");
                        revisions.insert(id, h.info.control_rev);
                    }
                    result["control_revs"] = json!(revisions);
                    result["request_id"] = v["request_id"].clone();
                    result["reservations_closed"] = json!(action == "stop");
                }
                result["other_stops_cleared"] = json!(true);
            }
            "verify-image" => {
                let a = &v["artifact"];
                ensure(
                    key(&a["tag"])?.starts_with("mock-")
                        && self.manifests.contains(key(&a["sha256"])?)
                        && self.digests.contains(key(&a["runner"]["binary_digest"])?),
                )?;
                result["artifact"] = a.clone();
                result["qualified"] = json!(true);
            }
            _ => return Err("unsupported release operation".into()),
        }
        Ok(result)
    }
}
