//! Registration and heartbeat ownership live here. A process replacement
//! inherits every stop until its owner explicitly releases it.
use super::{Result, ensure};
use cp_contracts::{
    redis::native::{RunnerInfo, RunnerLedger, RunnerSnapshot},
    samples::{State, native_host as host, unit},
    types::Resources,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub struct Beat {
    pub id: String,
    pub name: String,
    pub zone: String,
    pub disk: String,
    pub epoch: u64,
    pub process: String,
    pub binary: String,
    pub version: String,
    pub physical: Resources,
    pub sequence: u64,
    pub applied: u64,
    pub accepting: bool,
}

#[derive(Clone, serde::Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    pub plan: String,
    pub initial_digest: String,
    pub info: RunnerInfo,
    pub snap: RunnerSnapshot,
    pub ledger: RunnerLedger,
    pub owner: Option<String>,
    pub last_resume: Option<String>,
    pub fault: String,
    pub load: Resources,
}

pub type Fleet = BTreeMap<String, Host>;

impl Host {
    pub fn beat(
        b: Beat,
        prior: Option<&Self>,
        project: &str,
        region: &str,
        policy: u64,
        now: u64,
    ) -> Result<Self> {
        let (plan, slot) = b
            .name
            .strip_prefix("ultra-next-")
            .and_then(|s| s.rsplit_once('-'))
            .ok_or("invalid mock name")?;
        ensure(
            uuid::Uuid::parse_str(&b.process).is_ok_and(|id| !id.is_nil())
                && !plan.is_empty()
                && plan
                    .bytes()
                    .all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == b'-')
                && slot.len() == 4
                && slot.bytes().all(|x| x.is_ascii_digit())
                && b.sequence > 0
                && b.physical.cpu_milli > 0
                && b.physical.memory_mib > 0
                && b.physical.disk_bytes > 0,
        )?;
        let (mut info, mut snap, mut ledger) = host(now, State::Ready);
        let owner = prior.and_then(|p| p.owner.clone());
        let last_resume = prior.and_then(|p| p.last_resume.clone());
        let fault = prior.map(|p| p.fault.clone()).unwrap_or_default();
        ensure(fault != "offline")?;
        let load = prior.map(|p| p.load).unwrap_or_default();
        let runner = format!("mock-{}", b.id);
        info.runner_id = runner.clone();
        info.vm_instance_id = b.id;
        info.project_id = project.to_owned();
        info.region_id = region.to_owned();
        info.zone = b.zone;
        info.data_disk_ref = b.disk;
        info.runner_process_id = b.process;
        info.binary_digest = b.binary;
        info.boot_seq = b.epoch;
        info.physical = b.physical;
        info.runtime_version = b.version;
        info.control_rev = prior.map_or(1, |p| p.info.control_rev);
        info.draining = owner.is_some();
        info.capabilities.push("kvm".into());
        info.check_identity(project, region)?;
        ensure(b.applied <= info.control_rev)?;
        if let Some(p) = prior {
            info.check_successor(&p.info)?;
            ensure(
                b.name == p.name
                    && (info.boot_seq != p.info.boot_seq || b.sequence > p.snap.heartbeat_seq),
            )?;
        }
        let applied =
            b.applied == info.control_rev && b.accepting != info.draining && fault != "no_ack";
        snap.applied_control_rev = Some(if applied { b.applied } else { 0 });
        snap.accepting_create = applied && b.accepting && fault != "isolated";
        snap.accepting_start = snap.accepting_create;
        snap.runner_id = runner.clone();
        snap.region_id = region.to_owned();
        snap.runner_process_id = info.runner_process_id.clone();
        snap.physical = b.physical;
        snap.usage = load;
        snap.heartbeat_seq = b.sequence;
        snap.snapshot_seq = b.sequence;
        ledger.runner_id = runner;
        ledger.region_id = region.to_owned();
        ledger.runner_process_id = info.runner_process_id.clone();
        ledger.applied_snapshot_seq = 0;
        if let Some(p) = prior.filter(|p| p.info.runner_process_id == info.runner_process_id) {
            info.physical = p.info.physical;
            // Only restore() clears both deadlines. A new, acknowledged beat
            // from that exact process may re-establish the route once.
            if p.snap.heartbeat_valid_until_ms == 0 && p.snap.snapshot_valid_until_ms == 0 {
                ensure(
                    applied
                        && b.physical == p.info.physical
                        && p.snap.physical == p.info.physical
                        && p.owner.is_some() == p.info.draining
                        && p.snap.runner_process_id == p.info.runner_process_id
                        && p.ledger.runner_process_id == p.info.runner_process_id
                        && b.sequence > p.snap.snapshot_seq,
                )?;
            } else {
                info.route_until_ms = p.info.route_until_ms;
            }
            ledger.applied_snapshot_seq = p.ledger.applied_snapshot_seq;
            ledger.revision = p.ledger.revision;
        }
        ledger.policy_version = policy;
        if fault == "reserved" {
            ledger.held = unit();
            ledger.held_estimate = unit();
        }
        snap.pending_exec_events = u32::from(fault == "pending");
        if applied {
            ensure(info.adopt(&snap, &mut ledger, now, &mut BTreeMap::new()))?;
        }
        let initial_digest =
            prior.map_or_else(|| info.binary_digest.clone(), |p| p.initial_digest.clone());
        Ok(Self {
            plan: plan.into(),
            name: b.name,
            initial_digest,
            info,
            snap,
            ledger,
            owner,
            last_resume,
            fault,
            load,
        })
    }

    pub fn current(&self, now: u64) -> bool {
        self.fault != "offline" && self.info.sample_matches(&self.snap, &self.ledger, now)
    }

    pub fn admitting(&self, now: u64) -> bool {
        self.current(now)
            && self.fault != "isolated"
            && self.snap.accepting_start
            && self.info.can_create(&self.snap, &self.ledger, now)
    }

    pub fn version(&self) -> Value {
        let r = &self.info;
        json!({"runner_id":r.runner_id, "runner_process_id":r.runner_process_id,"vm_instance_id":r.vm_instance_id,
        "data_disk_ref":r.data_disk_ref,"control_rev":r.control_rev.to_string(),
        "boot_seq":r.boot_seq.to_string(),"binary_digest":r.binary_digest})
    }

    pub fn fence(&mut self, owner: &str, stop: bool) {
        self.info.control_rev += 1;
        self.info.draining = stop;
        self.owner = stop.then(|| owner.to_owned());
        self.last_resume = (!stop).then(|| owner.to_owned());
    }

    pub fn set_load(&mut self, v: &Value) -> Result<()> {
        let usage = |key: &str, n: u64| -> Result<u64> {
            let ratio = v[key]
                .as_u64()
                .filter(|r| *r <= 100)
                .ok_or("invalid percentage")?;
            Ok(u64::try_from(u128::from(n) * u128::from(ratio) / 100)?)
        };
        let p = self.info.physical;
        self.load = Resources {
            cpu_milli: usage("cpu", p.cpu_milli)?,
            memory_mib: usage("memory", p.memory_mib)?,
            disk_bytes: usage("disk", p.disk_bytes)?,
        };
        Ok(())
    }
}

#[cfg(test)]
mod restored_heartbeat {
    use super::*;

    fn beat(sequence: u64) -> Beat {
        let (r, _, _) = host(1, State::Ready);
        Beat {
            id: r.vm_instance_id,
            name: "ultra-next-test-0001".into(),
            zone: r.zone,
            disk: r.data_disk_ref,
            epoch: r.boot_seq,
            process: r.runner_process_id,
            binary: r.binary_digest,
            version: "mock-v1".into(),
            physical: r.physical,
            sequence,
            applied: 1,
            accepting: true,
        }
    }

    fn registered() -> Host {
        Host::beat(beat(7), None, "local", "us-east5", 1, 1).unwrap()
    }

    fn restored() -> Host {
        let mut h = registered();
        h.snap.heartbeat_valid_until_ms = 0;
        h.snap.snapshot_valid_until_ms = 0;
        h
    }

    fn after_expiry(h: &Host, b: Beat) -> Result<Host> {
        Host::beat(
            b,
            Some(h),
            "local",
            "us-east5",
            1,
            h.info.route_until_ms + 1,
        )
    }

    #[test]
    fn only_a_new_acknowledged_beat_can_restore_the_route_once() {
        let old = restored();
        let now = old.info.route_until_ms + 1;
        assert!(!old.current(now));
        let new = after_expiry(&old, beat(8)).unwrap();
        assert_eq!(new.version(), old.version());
        assert_eq!(new.ledger.revision, old.ledger.revision + 1);
        assert_eq!(new.ledger.applied_snapshot_seq, 8);
        assert_eq!(new.info.route_until_ms, new.snap.heartbeat_valid_until_ms);
        assert!(new.info.route_until_ms > now && new.admitting(now));
        assert!(after_expiry(&new, beat(9)).is_err());
    }

    #[test]
    fn restored_route_never_releases_an_owned_stop() {
        let mut old = restored();
        old.fence("release:test", true);
        assert!(after_expiry(&old, beat(8)).is_err());
        let new = after_expiry(
            &old,
            Beat {
                applied: 2,
                accepting: false,
                ..beat(8)
            },
        )
        .unwrap();
        let now = old.info.route_until_ms + 1;
        assert_eq!(new.owner, old.owner);
        assert!(new.info.draining && new.current(now));
        assert!(!new.admitting(now));
    }

    #[test]
    fn reject_stale_counters_and_changed_hardware() {
        let old = restored();
        assert!(after_expiry(&old, beat(7)).is_err());
        let mut stale = old.clone();
        stale.snap.snapshot_seq = 8;
        assert!(after_expiry(&stale, beat(8)).is_err());
        stale = old.clone();
        stale.ledger.applied_snapshot_seq = 8;
        assert!(after_expiry(&stale, beat(8)).is_err());
        let mut changed = beat(8);
        changed.disk.push_str("-other");
        assert!(after_expiry(&old, changed).is_err());
        let mut changed = beat(8);
        changed.physical.cpu_milli += 1;
        assert!(after_expiry(&old, changed).is_err());
    }

    #[test]
    fn expired_route_requires_both_checkpoint_markers() {
        let old = registered();
        assert!(after_expiry(&old, beat(8)).is_err());
        let mut partial = old.clone();
        partial.snap.heartbeat_valid_until_ms = 0;
        assert!(after_expiry(&partial, beat(8)).is_err());
        let mut partial = old;
        partial.snap.snapshot_valid_until_ms = 0;
        assert!(after_expiry(&partial, beat(8)).is_err());
    }
}
