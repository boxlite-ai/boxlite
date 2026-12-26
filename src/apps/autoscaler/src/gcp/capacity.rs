mod inventory;
mod sparse;

use super::*;
use chrono::{DateTime, Utc};
use cp_contracts::types::Resources;
use futures_util::{StreamExt, TryStreamExt, stream};

// A service producer has no VM interfaces in the consumer VPC. Only accept
// the single private services connection used by the ultra database.
pub(super) fn isolated_peerings(network: &Value) -> bool {
    let Some(peers) = network.get("peerings") else {
        return true;
    };
    let Some(peers) = peers.as_array() else {
        return false;
    };
    let [peer] = peers.as_slice() else {
        return peers.is_empty();
    };
    let tenant = peer["network"]
        .as_str()
        .and_then(|s| s.strip_prefix("https://www.googleapis.com/compute/v1/projects/"))
        .and_then(|s| s.strip_prefix('x').or_else(|| s.strip_prefix('t')))
        .and_then(|s| s.strip_suffix("p-tp/global/networks/servicenetworking"));
    peer["name"] == "servicenetworking-googleapis-com"
        && tenant.is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        && peer["state"] == "ACTIVE"
        && peer["stackType"] == "IPV4_ONLY"
        && peer["exchangeSubnetRoutes"] == true
        && [
            "importCustomRoutes",
            "exportCustomRoutes",
            "importSubnetRoutesWithPublicIp",
            "exportSubnetRoutesWithPublicIp",
        ]
        .iter()
        .all(|key| peer[*key] == false)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub machine: String,
    pub zone: String,
    pub physical: Resources,
    pub cost: u64,
    pub charges: BTreeMap<String, u64>,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Budget {
    pub candidates: Vec<Candidate>,
    pub remaining: BTreeMap<String, u64>,
    pub sampled_ms: u64,
}

impl Budget {
    /// Inventory can move ahead of both a cached quota read and a delayed
    /// monitoring sample. Reserve visible hosts only across this lag boundary.
    /// The caller charges hourly cost separately for every live instance.
    pub fn deduct_lag(&mut self, vm: &Vm, c: &Candidate) {
        for (key, amount) in &c.charges {
            let delayed = matches!(key.as_str(), "vpc" | "cpu" | "gib") || key.contains('/');
            let horizon = self
                .sampled_ms
                .saturating_sub(if delayed { 300_000 } else { 0 });
            if key != "cost"
                && vm.creation_ms.is_none_or(|t| t >= horizon)
                && let Some(left) = self.remaining.get_mut(key)
            {
                *left = left.saturating_sub(*amount);
            }
        }
    }

    pub fn refresh_due(&self, now_ms: u64, peak: bool, quota_error: bool) -> bool {
        quota_error
            || now_ms < self.sampled_ms
            || now_ms - self.sampled_ms >= if peak { 60_000 } else { 300_000 }
    }

    pub fn bottleneck<'a>(&self, c: &'a Candidate) -> Option<(&'a str, u64)> {
        c.charges
            .iter()
            .filter_map(|(k, v)| {
                self.remaining
                    .get(k)
                    .copied()
                    .unwrap_or_default()
                    .checked_div(*v)
                    .map(|n| (k.as_str(), n))
            })
            .min_by_key(|(_, n)| *n)
    }

    pub fn limit(&self, c: &Candidate) -> u32 {
        self.bottleneck(c).map_or(0, |(_, n)| n.min(5000) as u32)
    }

    /// Reserve every applicable dimension together. This includes earlier
    /// batches that are still absent from quota usage samples.
    pub fn reserve(&mut self, c: &Candidate, count: u32) -> Result<()> {
        if let Some((key, limit)) = self.bottleneck(c) {
            if limit < u64::from(count) {
                return Err(format!("insufficient {key}: {limit} hosts available").into());
            }
        } else {
            return Err("missing candidate charges".into());
        }
        for (key, units) in &c.charges {
            if *units > 0 {
                *self.remaining.get_mut(key).ok_or("unknown budget")? -= units * u64::from(count);
            }
        }
        Ok(())
    }
}

fn quota(resource: &Value, key: &str, floor: Option<u64>) -> Result<u64> {
    compute_quota(resource, key, floor)?.ok_or_else(|| format!("missing {key} quota").into())
}

// An absent Compute metric can be served by Cloud Quotas. A malformed
// Compute reading must still fail closed.
fn compute_quota(resource: &Value, key: &str, floor: Option<u64>) -> Result<Option<u64>> {
    let Some(entry) = array(&resource["quotas"])?.iter().find(|q| {
        q["metric"]
            .as_str()
            .is_some_and(|m| m.replace('-', "_") == key)
    }) else {
        return Ok(None);
    };
    let read = |v: &Value| {
        v.as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .ok_or("invalid quota sample")
    };
    Ok(Some(
        (read(&entry["limit"])?.floor()
            - read(&entry["usage"])?
                .ceil()
                .max(floor.unwrap_or_default() as f64))
        .max(0.) as u64,
    ))
}

// N1/E2 and M4/M4N each draw from one shared CPU quota.
pub(super) fn cpu_family(machine: &str) -> Result<&str> {
    let family = machine.split_once('-').ok_or("missing VM family")?.0;
    Ok(match family {
        "n1" | "e2" => "shared",
        "m4n" => "m4",
        "" | "shared" => return Err("invalid VM family".into()),
        name => name,
    })
}

fn dimension<'a>(
    infos: &'a [Value],
    metric: &str,
    location: &str,
    family: Option<&str>,
) -> Result<(&'a str, u64)> {
    for page in infos {
        for info in array(&page["quotaInfos"])? {
            let Some(id) = info["metric"].as_str() else {
                continue;
            };
            let suffix = id
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .replace('-', "_")
                .to_ascii_lowercase();
            // Storage pool quotas have similar display names but cannot
            // fund individual disks. Match only stable metric identifiers.
            let canonical = match metric {
                "hdb_total_iops" => "hyperdisk_balanced_total_provisioned_iops",
                "hdb_total_throughput" => "hyperdisk_balanced_total_provisioned_throughput",
                "hdb_total_gb" => "hyperdisk_balanced_total_storage",
                other => other,
            };
            if !id.starts_with("compute.googleapis.com/")
                || (suffix != metric && suffix != canonical)
            {
                continue;
            }
            // Cloud Quotas returns more specific overrides before defaults.
            for entry in array(&info["dimensionsInfos"])? {
                if !array(&entry["applicableLocations"])?
                    .iter()
                    .any(|s| s == location)
                {
                    continue;
                }
                if entry["dimensions"].as_object().is_some_and(|dims| {
                    dims.iter().any(|(k, v)| match k.as_str() {
                        "zone" | "region" => v != location,
                        "vm_family" => !v
                            .as_str()
                            .zip(family)
                            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)),
                        _ => true,
                    })
                }) {
                    continue;
                }
                return Ok((id, number(&entry["details"]["value"])?));
            }
        }
    }
    Err(format!("missing {metric} limit in {location}").into())
}

impl Cloud {
    async fn sample(&self, filter: String, now_ms: u64, max_age: u64) -> Result<Option<u64>> {
        let timestamp = |ms: u64| -> Result<String> {
            Ok(DateTime::<Utc>::from_timestamp_millis(ms.try_into()?)
                .ok_or("invalid clock")?
                .to_rfc3339())
        };
        let path = format!("v3/projects/{}/timeSeries", self.config.project);
        let pages = self
            .transport
            .pages(
                Service::Monitoring,
                &path,
                &[
                    ("filter", &filter),
                    (
                        "interval.startTime",
                        &timestamp(now_ms.saturating_sub(max_age))?,
                    ),
                    ("interval.endTime", &timestamp(now_ms)?),
                ],
            )
            .await?;
        let mut observed = None;
        for page in pages {
            // Monitoring can return only the unit before the first point.
            if page.as_object().is_some_and(|p| p.is_empty())
                || page == serde_json::json!({"unit": "1"})
            {
                continue;
            }
            for series in array(&page["timeSeries"])? {
                let point = array(&series["points"])?
                    .first()
                    .ok_or("empty quota series")?;
                let stamp = DateTime::parse_from_rfc3339(
                    point["interval"]["endTime"]
                        .as_str()
                        .ok_or("unstamped quota")?,
                )?
                .timestamp_millis();
                let age = now_ms
                    .checked_sub(stamp.try_into()?)
                    .ok_or("future quota")?;
                if age > max_age || observed.is_some() {
                    return Err("stale or ambiguous quota data".into());
                }
                observed = Some(number(&point["value"]["int64Value"])?);
            }
        }
        Ok(observed)
    }

    async fn usage(&self, filter: String, now_ms: u64, floor: Option<u64>) -> Result<u64> {
        // Allocation gauges can repeat unchanged values only once per day.
        // A sparse point is only a lower bound when the live scan succeeded.
        let max_age = if floor.is_some() {
            86_400_000 + 300_000
        } else {
            300_000
        };
        let value = self
            .sample(filter, now_ms, max_age)
            .await?
            .ok_or("unknown quota usage")?;
        Ok(floor.map_or(value, |n| n.max(value)))
    }

    async fn allocation(
        &self,
        infos: &[Value],
        key: &str,
        location: &str,
        now_ms: u64,
        floor: Option<u64>,
    ) -> Result<u64> {
        let (metric, limit) = dimension(infos, key, location, None)?;
        let filter = format!(
            "metric.type = \"serviceruntime.googleapis.com/quota/allocation/usage\" AND resource.type = \"consumer_quota\" AND resource.labels.location = \"{location}\" AND metric.labels.quota_metric = \"{metric}\""
        );
        Ok(limit.saturating_sub(self.usage(filter, now_ms, floor).await?))
    }

    async fn shape(&self, m: &Machine) -> Result<Option<Candidate>> {
        let c = &self.config;
        let s = &c.storage;
        let mt = format!("/zones/{}/machineTypes/{}", m.zone, m.machine);
        let dt = format!("/zones/{}/diskTypes/hyperdisk-balanced", m.zone);
        let (machine, disk) = tokio::try_join!(self.get(&mt), self.get(&dt))?;
        if machine["name"] != m.machine
            || disk["name"] != "hyperdisk-balanced"
            || machine["zone"] != m.zone
        {
            return Err("unverified zonal shape".into());
        }
        if machine["deprecated"].is_object() || disk["deprecated"].is_object() {
            return Ok(None);
        }
        let cpus = number(&machine["guestCpus"])?;
        let memory_mib = number(&machine["memoryMb"])?;
        if cpus == 0 || memory_mib == 0 {
            return Err("empty machine".into());
        }
        let family = cpu_family(&m.machine)?;
        Ok(Some(Candidate {
            machine: m.machine.clone(),
            zone: m.zone.clone(),
            cost: m.cost,
            capabilities: m.capabilities.clone(),
            physical: Resources {
                cpu_milli: cpus.checked_mul(1000).ok_or("CPU overflow")?,
                memory_mib,
                disk_bytes: s.data_gib << 30,
            },
            charges: BTreeMap::from([
                ("vm".into(), 1),
                ("ip".into(), 1),
                ("vpc".into(), 1),
                ("cpu".into(), cpus),
                (format!("cpu/{family}"), cpus),
                ("gib".into(), s.boot_gib + s.data_gib),
                (format!("iops/{}", m.zone), 3000 + s.iops),
                (format!("throughput/{}", m.zone), 140 + s.throughput_mibps),
                ("cost".into(), m.cost),
            ]),
        }))
    }

    pub async fn capacity(&self, now_ms: u64) -> Result<Budget> {
        let c = &self.config;
        let region_path = format!("/regions/{}", c.region);
        let subnet_path = format!("{region_path}/subnetworks/{}", c.subnet);
        let info_path = format!(
            "v1/projects/{}/locations/global/services/compute.googleapis.com/quotaInfos",
            c.project
        );
        let network_path = format!("/global/networks/{}", c.network);
        let (project, region, subnet, network, infos, live) = tokio::try_join!(
            self.get(""),
            self.get(&region_path),
            self.compute(
                Method::GET,
                &subnet_path,
                &[("views", "WITH_UTILIZATION")],
                None
            ),
            self.get(&network_path),
            self.quota_infos(&info_path),
            self.live_inventory()
        )?;
        if last(&subnet["network"])? != c.network
            || region["name"] != c.region
            || subnet["name"] != c.subnet
            || network["name"] != c.network
        {
            return Err("unexpected network or region".into());
        }
        let ips = array(&subnet["utilizationDetails"]["ipv4Utilizations"])?
            .iter()
            .find(|range| range["rangeName"].as_str().unwrap_or_default().is_empty())
            .ok_or("missing primary range")?;
        let network_id = number(&network["id"])?;
        let vpc_filter = |kind: &str| {
            format!(
                "metric.type = \"compute.googleapis.com/quota/instances_per_vpc_network/{kind}\" AND resource.labels.network_id = \"{network_id}\""
            )
        };
        let floor = |key: &str| live.as_ref().map(|summary| summary.used(key));
        let (vpc_limit, vpc_use, cpu, gib) = tokio::try_join!(
            self.sample(vpc_filter("limit"), now_ms, 300_000),
            self.sample(vpc_filter("usage"), now_ms, 300_000),
            async {
                match compute_quota(&project, "CPUS_ALL_REGIONS", floor("cpu"))? {
                    Some(left) => Ok(left),
                    None => {
                        self.allocation(&infos, "cpus_all_regions", "global", now_ms, floor("cpu"))
                            .await
                    }
                }
            },
            async {
                match compute_quota(&region, "HDB_TOTAL_GB", floor("gib"))? {
                    Some(left) => Ok(left),
                    None => {
                        self.allocation(&infos, "hdb_total_gb", &c.region, now_ms, floor("gib"))
                            .await
                    }
                }
            }
        )?;
        let (limit, used) = if let Some(snapshot) = &live {
            // A project scan cannot see all interfaces of a Shared VPC.
            if project["xpnProjectStatus"] == "HOST" || !isolated_peerings(&network) {
                return Err("ultra requires an isolated network".into());
            }
            let fallback = sparse::vpc_limit(&infos, network_id)?;
            let limit = vpc_limit
                .into_iter()
                .chain(fallback)
                .min()
                .ok_or("unknown network limit")?;
            let nics = snapshot.used("vpc");
            (limit, vpc_use.map_or(nics, |n| n.max(nics)))
        } else {
            (
                vpc_limit.ok_or("unknown network limit")?,
                vpc_use.ok_or("unknown network usage")?,
            )
        };
        let mut remaining = BTreeMap::from([
            ("vm".to_string(), quota(&region, "INSTANCES", floor("vm"))?),
            ("cpu".into(), cpu),
            ("gib".into(), gib),
            ("ip".into(), number(&ips["totalFreeIp"])?),
            ("vpc".into(), limit.saturating_sub(used)),
            ("cost".into(), c.hourly_budget_micros),
        ]);
        let candidates = stream::iter(&c.machines)
            .map(|m| self.shape(m))
            .buffered(8)
            .try_collect::<Vec<_>>()
            .await?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        for candidate in &candidates {
            let family = cpu_family(&candidate.machine)?;
            let key = format!("cpu/{family}");
            if let std::collections::btree_map::Entry::Vacant(entry) = remaining.entry(key.clone())
            {
                // Legacy regional quotas such as N2_CPUS have no vm_family
                // dimension. Never manufacture a dimensional allowance for them.
                let regional = match family {
                    "shared" => Some("CPUS".to_owned()),
                    "n2" | "n2d" | "c2" | "c2d" | "c3" | "m1" | "m2" | "m3" | "t2a" | "t2d"
                    | "a2" => Some(format!("{}_CPUS", family.to_ascii_uppercase())),
                    _ => None,
                };
                if let Some(metric) = regional {
                    entry.insert(quota(&region, &metric, floor(&key))?);
                } else {
                    let (_, limit) =
                        dimension(&infos, "cpus_per_vm_family", &c.region, Some(family))?;
                    let filter = format!(
                        "metric.type = \"compute.googleapis.com/quota/cpus_per_vm_family/usage\" AND resource.labels.location = \"{}\" AND metric.labels.vm_family = \"{}\"",
                        c.region,
                        family.to_ascii_uppercase()
                    );
                    entry.insert(
                        limit.saturating_sub(self.usage(filter, now_ms, floor(&key)).await?),
                    );
                }
            }
            for kind in ["iops", "throughput"] {
                let key = format!("{kind}/{}", candidate.zone);
                if remaining.contains_key(&key) {
                    continue;
                }
                let left = self
                    .allocation(
                        &infos,
                        &format!("hdb_total_{kind}"),
                        &candidate.zone,
                        now_ms,
                        floor(&key),
                    )
                    .await?;
                remaining.insert(key, left);
            }
        }
        if live.is_some() {
            self.require_idle_project().await?;
        }
        for (k, safety) in &c.safety {
            let amount = remaining
                .get_mut(k)
                .ok_or("unknown quota safety dimension")?;
            *amount = amount.saturating_sub(*safety);
        }
        Ok(Budget {
            candidates,
            remaining,
            sampled_ms: now_ms,
        })
    }
}
