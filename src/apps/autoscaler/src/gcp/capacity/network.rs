//! A VPC scan cannot account for a Shared VPC host. For private service
//! access, authenticate the sole peering against Google's connection list
//! instead of guessing which project names Google might allocate.
use super::*;

const COMPUTE: &str = "https://www.googleapis.com/compute/v1/";
const SERVICE: &str = "services/servicenetworking.googleapis.com";

pub(super) fn private_routes(peer: &Value) -> bool {
    peer["name"] == "servicenetworking-googleapis-com"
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

fn producer(peer: &Value, consumer: &str) -> Result<()> {
    let tenant = peer["network"]
        .as_str()
        .and_then(|s| s.strip_prefix(COMPUTE))
        .and_then(|s| s.strip_prefix("projects/"))
        .and_then(|s| s.strip_suffix("/global/networks/servicenetworking"))
        .filter(|s| name(s) && s.as_bytes()[0].is_ascii_lowercase());
    if !private_routes(peer) || tenant.is_none_or(|t| t == consumer) {
        return Err("unexpected private service peer".into());
    }
    Ok(())
}

impl Cloud {
    pub(super) async fn verify_isolation(
        &self,
        project: &Value,
        network: &Value,
        subnet: &Value,
    ) -> Result<()> {
        let c = &self.config;
        if c.is_mock_pool() {
            return if project["xpnProjectStatus"] != "HOST" && isolated_peerings(network) {
                Ok(())
            } else {
                Err("ultra requires an isolated network".into())
            };
        }
        let consumer = format!("projects/{}/global/networks/{}", c.project, c.network);
        let link = format!("{COMPUTE}{consumer}");
        if project["name"] != c.project
            || project["xpnProjectStatus"] != "UNSPECIFIED_XPN_PROJECT_STATUS"
            || network["selfLink"] != link
            || number(&network["id"])? == 0
            || subnet["network"] != link
        {
            return Err("unverified private network scope".into());
        }
        if let Some(peers) = network.get("peerings") {
            match array(peers)?.as_slice() {
                [] => {}
                [peer] => {
                    producer(peer, &c.project)?;
                    self.verify_connection(peer, &consumer, &link).await?;
                }
                _ => return Err("unexpected additional peering".into()),
            }
        }
        // Names can be reused. Reject a replacement or routing change during
        // the inventory scan even if the mutation is no longer in flight.
        let after = self.get(&format!("/global/networks/{}", c.network)).await?;
        if ["name", "id", "selfLink", "peerings"]
            .iter()
            .any(|k| after[*k] != network[*k])
        {
            return Err("network changed during quota collection".into());
        }
        Ok(())
    }

    async fn verify_connection(&self, peer: &Value, consumer: &str, link: &str) -> Result<()> {
        let c = &self.config;
        let range = format!("{}-services", c.network);
        let addr_path = format!("/global/addresses/{range}");
        let project_path = format!("v1/projects/{}", c.project);
        let query = [("network", consumer)];
        let (project, connections, addr) = tokio::try_join!(
            self.transport.json(
                Service::ResourceManager,
                Method::GET,
                &project_path,
                &[],
                None
            ),
            self.transport.pages(
                Service::Networking,
                "v1/services/servicenetworking.googleapis.com/connections",
                &query,
            ),
            self.get(&addr_path),
        )?;
        let number_id = project["projectNumber"]
            .as_str()
            .filter(|s| identity(s))
            .ok_or("missing service consumer number")?;
        if project["projectId"] != c.project || project["lifecycleState"] != "ACTIVE" {
            return Err("unverified service consumer".into());
        }
        let [page] = connections.as_slice() else {
            return Err("unexpected connection pagination".into());
        };
        let [conn] = array(&page["connections"])?.as_slice() else {
            return Err("ambiguous service connection".into());
        };
        // Service Networking canonicalizes the consumer path to a project
        // number, whereas Compute self links use the project ID.
        let numeric = format!("projects/{number_id}/global/networks/{}", c.network);
        if (conn["network"] != numeric && conn["network"] != consumer)
            || conn["service"] != SERVICE
            || conn["peering"] != peer["name"]
            || conn["reservedPeeringRanges"] != serde_json::json!([range])
            || addr["name"] != range
            || number(&addr["id"])? == 0
            || addr["addressType"] != "INTERNAL"
            || addr["purpose"] != "VPC_PEERING"
            || !matches!(addr["status"].as_str(), Some("RESERVED" | "IN_USE"))
            || addr["network"] != link
        {
            return Err("private service connection or range mismatch".into());
        }
        Ok(())
    }
}
