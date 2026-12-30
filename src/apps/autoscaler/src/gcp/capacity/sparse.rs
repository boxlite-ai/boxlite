//! Cloud Quotas exposes an allocation limit even before a private VPC
//! publishes its first Monitoring series. Resolve its exact ID or fixed default.
use super::*;

pub(super) fn vpc_limit(infos: &[Value], network_id: u64) -> Result<Option<u64>> {
    let mut default = None;
    let mut specific = None;
    for info in infos
        .iter()
        .filter_map(|page| page["quotaInfos"].as_array())
        .flatten()
    {
        if info["metric"] != "compute.googleapis.com/instances_per_vpc_network" {
            continue;
        }
        if info["dimensions"] != serde_json::json!(["network_id"]) {
            return Err("unexpected network limit dimensions".into());
        }
        for entry in array(&info["dimensionsInfos"])? {
            if !array(&entry["applicableLocations"])?
                .iter()
                .any(|v| v == "global")
            {
                continue;
            }
            let bound = match entry.get("dimensions") {
                None if info["isFixed"] == true => &mut default,
                Some(Value::Object(d)) if d.is_empty() && info["isFixed"] == true => &mut default,
                Some(Value::Object(d)) if d.len() == 1 && d.contains_key("network_id") => {
                    if number(&d["network_id"])? != network_id {
                        continue;
                    }
                    &mut specific
                }
                _ => return Err("unverified VPC quota selector".into()),
            };
            if bound.replace(number(&entry["details"]["value"])?).is_some() {
                return Err("ambiguous VPC limit".into());
            }
        }
    }
    Ok(specific.or(default))
}

impl Cloud {
    pub(super) async fn quota_infos(&self, path: &str) -> Result<Vec<Value>> {
        if self.config.environment != "ultra" {
            return self.transport.pages(Service::Quotas, path, &[]).await;
        }
        // A full list can require dozens of sequential pages. Query the
        // relevant limits concurrently within the freshness deadline.
        let ids = [
            "INSTANCES-per-VPC-Network",
            "CPUS-ALL-REGIONS-per-project",
            "CPUS-PER-VM-FAMILY-per-project-region",
            "HDB-TOTAL-GB-per-project-region",
            "HDB-TOTAL-IOPS-per-project-zone",
            "HDB-TOTAL-THROUGHPUT-per-project-zone",
        ];
        let infos = stream::iter(0..ids.len())
            .map(|index| async move {
                let id = ids[index];
                let data = self
                    .transport
                    .json(
                        Service::Quotas,
                        Method::GET,
                        &format!("{path}/{id}"),
                        &[],
                        None,
                    )
                    .await?;
                if data["quotaId"] != id {
                    return Result::Err("quota identity mismatch".into());
                }
                Ok(data)
            })
            .buffered(ids.len())
            .try_collect::<Vec<_>>()
            .await?;
        Ok(vec![serde_json::json!({"quotaInfos": infos})])
    }
}
