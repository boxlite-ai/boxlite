/// Upper bound shared by the ultra mock control plane and its test peers.
/// Individual pool and regional limits may be lower.
pub const ULTRA_MOCK_MAX_INSTANCES: u32 = 4;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PoolConfig {
    pub config_version: u64,
    pub min_instances: u32,
    pub max_instances: u32,
    pub regions: Vec<RegionInfo>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RegionInfo {
    pub region_id: String,
    pub allow_create: bool,
    pub allow_scale_out: bool,
    pub min_instances: u32,
    pub max_instances: u32,
    pub policy_version: u64,

    pub zones: Vec<String>,
    pub machine_types: Vec<String>,
}
use std::collections::{BTreeMap, HashSet};
#[derive(serde::Serialize, serde::Deserialize)]
struct Meta {
    config_version: u64,
    min_instances: u32,
    max_instances: u32,
    region_order: Vec<String>,
}
impl PoolConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        let [r] = self.regions.as_slice() else {
            return Err("expected one region");
        };
        let unique = |xs: &[String]| {
            !xs.is_empty()
                && xs.iter().all(|x| !x.is_empty())
                && xs.iter().collect::<HashSet<_>>().len() == xs.len()
        };
        if !(1..=crate::types::MAX_LUA).contains(&self.config_version)
            || !(1..=crate::types::MAX_LUA).contains(&r.policy_version)
            || r.region_id.is_empty()
            || !r
                .region_id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || r.zones.iter().any(|z| !in_region(z, &r.region_id))
            || r.region_id == "meta"
            || self.min_instances.max(r.min_instances) > self.max_instances.min(r.max_instances)
            || !unique(&r.zones)
            || !unique(&r.machine_types)
        {
            return Err("invalid regional bounds, zones or machines");
        }
        Ok(())
    }
    pub fn fields(&self) -> Result<BTreeMap<String, String>, &'static str> {
        self.validate()?;
        let r = &self.regions[0];
        let meta = Meta {
            config_version: self.config_version,
            min_instances: self.min_instances,
            max_instances: self.max_instances,
            region_order: vec![r.region_id.clone()],
        };
        Ok(BTreeMap::from([
            (
                "meta".into(),
                serde_json::to_string(&meta).map_err(|_| "metadata")?,
            ),
            (
                r.region_id.clone(),
                serde_json::to_string(r).map_err(|_| "region")?,
            ),
        ]))
    }
    pub fn read(fields: &BTreeMap<String, String>) -> Result<Self, &'static str> {
        if fields.len() != 2 {
            return Err("expected metadata and a single region");
        }
        let meta: Meta = serde_json::from_str(fields.get("meta").ok_or("missing metadata")?)
            .map_err(|_| "bad metadata")?;
        let mut regions = vec![];
        for id in meta.region_order {
            let r: RegionInfo = serde_json::from_str(fields.get(&id).ok_or("missing region")?)
                .map_err(|_| "bad region")?;
            if r.region_id != id {
                return Err("wrong region");
            }
            regions.push(r);
        }
        let c = Self {
            config_version: meta.config_version,
            min_instances: meta.min_instances,
            max_instances: meta.max_instances,
            regions,
        };
        c.validate()?;
        Ok(c)
    }
}

pub fn in_region(zone: &str, region: &str) -> bool {
    zone.rsplit_once('-').is_some_and(|(r, suffix)| {
        r == region && suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_lowercase()
    })
}

impl PoolConfig {
    /// A retry may replay the exact revision. A rollback publishes a newer one.
    pub fn accept_after(&self, previous: &Self) -> Result<(), &'static str> {
        self.validate()?;
        previous.validate()?;
        if self.regions[0].region_id != previous.regions[0].region_id
            || (self != previous && self.config_version <= previous.config_version)
            || self.regions[0].policy_version < previous.regions[0].policy_version
        {
            return Err("stale or conflicting regional configuration");
        }
        Ok(())
    }
}
