//! Project inventory for ultra pools. No project-wide
//! credentials or inventory are persisted; only quota totals leave this module.
use super::*;

#[derive(Default)]
pub(super) struct Inventory {
    totals: BTreeMap<String, u64>,
}

impl Inventory {
    pub(super) fn used(&self, key: &str) -> u64 {
        self.totals.get(key).copied().unwrap_or_default()
    }

    fn add(&mut self, key: &str, amount: u64) -> Result<()> {
        let value = self.totals.entry(key.to_owned()).or_default();
        *value = value.checked_add(amount).ok_or("quota total overflow")?;
        Ok(())
    }

    fn disk(&mut self, c: &Config, disk: &Value) -> Result<()> {
        let kind = last(&disk["type"])?;
        if kind != "hyperdisk-balanced" {
            return Ok(());
        }
        let zone = last(&disk["zone"])?;
        if !c.zone(zone) {
            return Ok(());
        }
        for (key, field) in [
            ("gib".into(), "sizeGb"),
            (format!("iops/{zone}"), "provisionedIops"),
            (format!("throughput/{zone}"), "provisionedThroughput"),
        ] {
            let amount = number(&disk[field])?;
            if amount == 0 {
                return Err("missing Hyperdisk provisioning".into());
            }
            self.add(&key, amount)?;
        }
        Ok(())
    }
}

// Removing NEG membership changes routing, not VM, reservation, IP or disk
// allocation. Only identify this operation on its own zonal resource.
fn endpoint_detach(project: &str, op: &Value) -> bool {
    let (Some(zone), Some(target)) = (op["zone"].as_str(), op["targetLink"].as_str()) else {
        return false;
    };
    let prefix = format!("https://www.googleapis.com/compute/v1/projects/{project}/zones/");
    op["operationType"] == "DetachNetworkEndpoints"
        && op["status"] == "RUNNING"
        && zone.strip_prefix(&prefix).is_some_and(name)
        && target
            .strip_prefix(zone)
            .and_then(|path| path.strip_prefix("/networkEndpointGroups/"))
            .is_some_and(name)
}

impl Cloud {
    // Empty zones are explicit NO_RESULTS_ON_PAGE scopes. Retain only the
    // fields required to compute totals across pages and zones.
    async fn resources(&self, kind: &str, fields: &[&str]) -> Result<Vec<Value>> {
        let path = format!(
            "compute/v1/projects/{}/aggregated/{kind}",
            self.config.project
        );
        let pages = self
            .transport
            .pages(
                Service::Compute,
                &path,
                &[("returnPartialSuccess", "false")],
            )
            .await?;
        let mut records = vec![];
        let mut seen = HashSet::new();
        for page in pages {
            if page.get("items").is_none() && page["warning"]["code"] == "NO_RESULTS_ON_PAGE" {
                continue;
            }
            let groups = page["items"]
                .as_object()
                .filter(|v| !v.is_empty())
                .ok_or("missing inventory scopes")?;
            for (scope, group) in groups {
                if group.get("warning").is_some() {
                    if group["warning"]["code"] == "NO_RESULTS_ON_PAGE" && group.get(kind).is_none()
                    {
                        continue;
                    }
                    return Err("incomplete quota inventory".into());
                }
                for item in array(&group[kind])? {
                    let location = if item.get("region").is_some() {
                        format!("regions/{}", last(&item["region"])?)
                    } else {
                        format!("zones/{}", last(&item["zone"])?)
                    };
                    if *scope != location || !seen.insert(number(&item["id"])?) {
                        return Err("ambiguous quota inventory".into());
                    }
                    records.push(Value::Object(
                        fields
                            .iter()
                            .map(|k| (k.to_string(), item[*k].clone()))
                            .collect(),
                    ));
                }
            }
        }
        Ok(records)
    }

    pub(super) async fn require_idle_project(&self) -> Result<()> {
        // A pending bulk operation need not expose its total shape. Wait for
        // a settled inventory rather than treating it as one instance.
        if self
            .aggregated("operations", "status != DONE")
            .await?
            .iter()
            .any(|op| {
                self.config.environment != "ultra" || !endpoint_detach(&self.config.project, op)
            })
        {
            return Err("project has unresolved compute operations".into());
        }
        Ok(())
    }

    pub(super) async fn live_inventory(&self) -> Result<Option<Inventory>> {
        let c = &self.config;
        if c.environment != "ultra" {
            return Ok(None);
        }
        let ((), instances, reservations, disks) = tokio::try_join!(
            self.require_idle_project(),
            self.resources("instances", &["zone", "machineType", "networkInterfaces"]),
            self.resources("reservations", &["zone", "specificReservation"]),
            self.resources(
                "disks",
                &[
                    "zone",
                    "region",
                    "type",
                    "sizeGb",
                    "provisionedIops",
                    "provisionedThroughput"
                ]
            ),
        )?;
        let mut counts = BTreeMap::new();
        let mut usage = Inventory::default();
        let network = format!("projects/{}/global/networks/{}", c.project, c.network);
        for vm in &instances {
            let zone = last(&vm["zone"])?;
            let machine = last(&vm["machineType"])?;
            if c.zone(zone) {
                usage.add("vm", 1)?;
            }
            let interfaces = array(&vm["networkInterfaces"])?;
            if interfaces.is_empty() {
                return Err("missing quota inventory NICs".into());
            }
            for nic in interfaces {
                let path = nic["network"].as_str().ok_or("missing network identity")?;
                if !path.contains("/global/networks/") {
                    return Err("incomplete network identity".into());
                }
                if path.ends_with(&network) {
                    usage.add("vpc", 1)?;
                }
            }
            // Include stopped and provisioning hosts. Their state can change
            // before the next monitoring point.
            *counts.entry((zone, machine)).or_insert(0_u64) += 1;
        }
        for reservation in &reservations {
            let zone = last(&reservation["zone"])?;
            let specific = &reservation["specificReservation"];
            let machine = last(&specific["instanceProperties"]["machineType"])?;
            let count = number(&specific["count"])?;
            // Conservatively charge even consumed reservations. A count read
            // concurrently with a VM deletion cannot establish its release.
            let total = counts.entry((zone, machine)).or_default();
            *total = total.checked_add(count).ok_or("reservation overflow")?;
        }
        for disk in &disks {
            usage.disk(c, disk)?;
        }
        let counts = counts.into_iter().collect::<Vec<_>>();
        let shapes = stream::iter(0..counts.len())
            .map(|index| {
                let ((zone, machine), count) = counts[index];
                async move {
                    let data = self
                        .get(&format!("/zones/{zone}/machineTypes/{machine}"))
                        .await?;
                    let cpus = number(&data["guestCpus"])?;
                    if cpus == 0 || data["name"] != machine || data["zone"] != zone {
                        return Result::Err("unverified inventory shape".into());
                    }
                    Ok((
                        zone,
                        machine,
                        cpus.checked_mul(count).ok_or("quota CPU overflow")?,
                    ))
                }
            })
            .buffer_unordered(8)
            .try_collect::<Vec<_>>()
            .await?;
        for (zone, machine, cpus) in shapes {
            usage.add("cpu", cpus)?;
            if c.zone(zone) {
                usage.add(&format!("cpu/{}", cpu_family(machine)?), cpus)?;
            }
        }
        Ok(Some(usage))
    }
}
