pub mod native;

/// Redis Cluster CRC16/XMODEM. The first nonempty pair at the first opening brace wins.
pub fn slot(key: &str) -> u16 {
    let key = key
        .split_once('{')
        .and_then(|(_, suffix)| suffix.split_once('}'))
        .map(|(tag, _)| tag)
        .filter(|s| !s.is_empty())
        .unwrap_or(key);
    let mut crc = 0u16;
    for b in key.bytes() {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc % 16384
}
use crate::{
    lifecycle::BoxRoute,
    runner::{RunnerInfo, RunnerLedger, RunnerSnapshot},
    scheduling::{CreateOperation, ResourceReservation},
    types::{MAX_LUA, Resources},
};
use std::collections::BTreeMap;
pub type Fields = BTreeMap<String, String>;
type Result<T> = std::result::Result<T, &'static str>;
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Kind {
    String,
    Hash,
    Set,
    SortedSet,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key<'a> {
    Regions,
    Directory(&'a str),
    Registration(&'a str),
    Snapshot(&'a str),
    Ledger(&'a str),
    Uncovered(&'a str),
    Hold(&'a str, &'a str, u32),
    AutoStop(&'a str),
    Operation(&'a str, &'a str),
    Quota(&'a str, &'a str),
    QueueLimit(&'a str, &'a str),
    Queue(&'a str, &'a str),
    Route(&'a str, &'a str, &'a str),
    Plans,
    Entitlements(&'a str),
    Credential(&'a str),
    CuratedPins(&'a str),
    Execution(&'a str),
    BoxLimits(&'a str),
}
fn part(s: &str) -> Result<&str> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err("invalid key part");
    }
    Ok(s)
}
impl Key<'_> {
    pub fn kind(self) -> Kind {
        match self {
            Self::Credential(_) | Self::BoxLimits(_) => Kind::String,
            Self::Directory(_) => Kind::Set,
            Self::AutoStop(_) | Self::Queue(..) => Kind::SortedSet,
            _ => Kind::Hash,
        }
    }
    /// Unresolved operations, quota counters and ledger never expire automatically.
    pub fn ttl_ms(self, resolved: bool) -> Option<u64> {
        match self {
            Self::Execution(_) => Some(86_400_000),
            Self::Operation(..) if resolved => Some(86_400_000),
            Self::Credential(_) => Some(120_000),
            Self::Plans | Self::Entitlements(_) | Self::BoxLimits(_) => Some(30_000),
            Self::Route(..) => Some(10_000),
            _ => None,
        }
    }
    pub fn name(self, env: &str) -> Result<String> {
        use Key::*;
        let host = |r: &str| Ok::<_, &'static str>(format!("runner:{{{}}}", part(r)?));
        let bucket = |b: &str| Ok::<_, &'static str>(format!("{{o:{}}}", part(b)?));
        let suffix = match self {
            Regions => "regions".into(),
            Directory(r) => format!("region:{}:runners", part(r)?),
            Registration(r) => format!("{}:reg", host(r)?),
            Snapshot(r) => format!("{}:snapshot", host(r)?),
            Ledger(r) => format!("{}:ledger", host(r)?),
            Uncovered(r) => format!("{}:uncovered", host(r)?),
            AutoStop(r) => format!("{}:auto_stop", host(r)?),
            Hold(_, _, 0) => return Err("unbound attempt"),
            Hold(r, x, a) => format!("{}:hold:{}:{a}", host(r)?, part(x)?),
            Operation(b, x) => format!("{}:op:{}", bucket(b)?, part(x)?),
            Queue(b, p) => format!("{}:q:{}", bucket(b)?, part(p)?),
            Quota(b, o) => format!("{}:quota:{}:{b}", bucket(b)?, part(o)?),
            QueueLimit(b, o) => format!("{}:queue_limit:{}:{b}", bucket(b)?, part(o)?),
            Route(o, region, b) => {
                format!("{{b:{}:{}:{}}}:route", part(o)?, part(region)?, part(b)?)
            }
            Plans => "commerce:plans".into(),
            Entitlements(o) => format!("commerce:entitlements:{}", part(o)?),
            Credential(digest) => format!("access:key:{}", part(digest)?),
            CuratedPins(runner) => format!("{}:image_pins", host(runner)?),
            Execution(digest) => format!("exec:{}", part(digest)?),
            BoxLimits(org) => format!("access:limits:{}", part(org)?),
        };
        Ok(format!("bl:v1:{}:{suffix}", part(env)?))
    }
}
trait Field: Sized {
    fn put(&self, key: &str, map: &mut Fields) -> Result<()>;
    fn read(key: &str, map: &Fields) -> Result<Self>;
}
impl Field for String {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        m.insert(k.into(), self.clone());
        Ok(())
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        // Pre-v3 records are readable but never prove the running version.
        if k == "binary_digest" && !m.contains_key(k) {
            return Ok(String::new());
        }
        m.get(k).cloned().ok_or("missing hash field")
    }
}
impl Field for u64 {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        if *self > MAX_LUA {
            return Err("Lua precision");
        }
        self.to_string().put(k, m)
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        String::read(k, m)?
            .parse()
            .ok()
            .filter(|v| *v <= MAX_LUA)
            .ok_or("invalid integer")
    }
}
impl Field for u32 {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        u64::from(*self).put(k, m)
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        u64::read(k, m)?.try_into().map_err(|_| "out of range")
    }
}
impl Field for bool {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        u64::from(*self).put(k, m)
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        match String::read(k, m)?.as_str() {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err("invalid boolean"),
        }
    }
}
impl Field for Vec<String> {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        serde_json::to_string(self).map_err(|_| "array")?.put(k, m)
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        serde_json::from_str(&String::read(k, m)?).map_err(|_| "array")
    }
}
impl<T: Field> Field for Option<T> {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        if let Some(v) = self {
            v.put(k, m)?
        }
        Ok(())
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        m.contains_key(k).then(|| T::read(k, m)).transpose()
    }
}
impl Field for Resources {
    fn put(&self, k: &str, m: &mut Fields) -> Result<()> {
        self.cpu_milli.put(&format!("{k}_cpu_milli"), m)?;
        self.memory_mib.put(&format!("{k}_mem_mib"), m)?;
        self.disk_bytes.put(&format!("{k}_disk_bytes"), m)
    }
    fn read(k: &str, m: &Fields) -> Result<Self> {
        Ok(Self {
            cpu_milli: u64::read(&format!("{k}_cpu_milli"), m)?,
            memory_mib: u64::read(&format!("{k}_mem_mib"), m)?,
            disk_bytes: u64::read(&format!("{k}_disk_bytes"), m)?,
        })
    }
}
fn wire_name(k: &str) -> &str {
    if k == "requested" { "req" } else { k }
}
pub trait HashRecord: Sized {
    fn fields(&self) -> Result<Fields>;
    fn read(map: &Fields) -> Result<Self>;
}
macro_rules! hash_record{
($name:ident {$($field:ident),*} $(,$local:ident:$default:expr)?)=>{
impl HashRecord for $name{
fn fields(&self)->Result<Fields>{let mut map=Fields::new();$(self.$field.put(wire_name(stringify!($field)),&mut map)?;)*Ok(map)}
fn read(map:&Fields)->Result<Self>{Ok(Self{$($field:Field::read(wire_name(stringify!($field)),map)?,)*$($local:$default,)?})}
}
}
}
hash_record!(RunnerInfo {
    runner_id,
    project_id,
    vm_instance_id,
    region_id,
    zone,
    tag,
    physical,
    data_disk_ref,
    process_id,
    host_epoch,
    control_rev,
    draining,
    rpc_addr,
    route_until_ms,
    runtime_version,
    rpc_version,
    supported_wire_formats,
    capabilities,
    image_digest,
    binary_digest
});
hash_record!(RunnerSnapshot {
    runner_id,
    region_id,
    host_epoch,
    ledger_epoch,
    stream_epoch,
    sampled_through,
    heartbeat_seq,
    heartbeat_at_ms,
    heartbeat_valid_until_ms,
    snapshot_seq,
    snapshot_at_ms,
    snapshot_valid_until_ms,
    health,
    applied_control_rev,
    accepting_create,
    accepting_start,
    physical,
    host_overhead,
    reserved,
    allocated,
    usage,
    pending_start,
    pending_write_bytes,
    event_seq,
    acked_seq,
    pending_exec_events,
    orphan_candidates
});
hash_record!(RunnerLedger {
    runner_id,
    region_id,
    host_epoch,
    ledger_epoch,
    stream_epoch,
    applied_through,
    allocated,
    revision,
    applied_snapshot_seq,
    sampled_through,
    policy_version,
    held,
    held_estimate
});
hash_record!(CreateOperation {operation_id,box_id,request_hash,org_id,slice_id,requested,required_caps,mode,allowed_regions,preferred_region,phase,op_rev,pod_uid,enqueued_ms,deadline_ms,round_id,attempt_no,quota_hold_id,target_region_id,runner_id,hold_id},ordered_tags:vec!["default".into()]);
hash_record!(ResourceReservation {
    org_id,
    operation_id,
    box_id,
    attempt_no,
    hold_id,
    region_id,
    runner_id,
    host_epoch,
    ledger_epoch,
    stream_epoch,
    accepted_seq,
    policy_version,
    requested,
    startup_estimate,
    state
});
hash_record!(BoxRoute {
    org_id,
    box_id,
    region_id,
    runner_id,
    owner_version,
    box_op_seq,
    instance_id,
    run_epoch,
    state,
    usage_epoch,
    expires_ms,
    generation
});

/// Read the Commerce snapshot and two counters separately. An absent limit never implies infinity.
impl crate::scheduling::OrganizationQuota {
    pub fn from_hashes(
        org: &str,
        slice: &str,
        now: u64,
        entitlements: &Fields,
        quota: &Fields,
        queue: &Fields,
        max_queued_per_org: u64,
    ) -> Result<Self> {
        let quota_version = u64::read("quota_version", quota)?;
        if quota_version != u64::read("quota_version", entitlements)?
            || now >= u64::read("expires_at_ms", entitlements)?
        {
            return Err("expired or inconsistent quota");
        }
        let org_limit = if bool::read("unlimited", entitlements)? {
            None
        } else {
            Some(u64::read("org_limit", entitlements)?)
        };
        Ok(Self {
            org_id: part(org)?.into(),
            slice_id: part(slice)?.into(),
            quota_version,
            org_limit,
            granted: u64::read("granted", quota)?,
            held: u64::read("held", quota)?,
            used: u64::read("used", quota)?,
            limit_version: u64::read("limit_version", queue)?,
            max_queued_per_org,
            queue_granted: u64::read("queue_granted", queue)?,
            queued_count: u64::read("queued_count", queue)?,
        })
    }
}
