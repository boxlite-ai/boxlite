use super::{DENIED, Identity, Pool, RegisterRunnerRequest, ResultOf, name};
use cp_contracts::runner::valid_binary_digest;
use serde_json::Value;
use std::net::{Ipv4Addr, SocketAddrV4};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Instance {
    pub runner_id: String,
    pub private_ip: Ipv4Addr,
    pub boot_disk: String,
    pub image_digest: String,
    pub zone: String,
    pub name: String,
    pub id: String,
    pub plan: String,
    pub disk: String,
    pub disk_bytes: u64,
    pub machine: String,
    pub runtime: String,
}

fn one<'a>(vm: &'a Value, field: &str) -> ResultOf<&'a Value> {
    let [value] = vm[field].as_array().ok_or(DENIED)?.as_slice() else {
        return Err(DENIED);
    };
    Ok(value)
}

fn item<'a>(vm: &'a Value, key: &str) -> ResultOf<&'a str> {
    let mut matches = vm["metadata"]["items"]
        .as_array()
        .ok_or(DENIED)?
        .iter()
        .filter(|v| v["key"] == key);
    let value = matches.next().ok_or(DENIED)?["value"]
        .as_str()
        .ok_or(DENIED)?;
    if matches.next().is_some() {
        return Err(DENIED);
    }
    Ok(value)
}

fn disk(d: &Value, zone: &str) -> ResultOf<String> {
    let short = d["source"]
        .as_str()
        .and_then(|s| s.strip_prefix(&format!("{zone}/disks/")))
        .ok_or(DENIED)?;
    if !name(short) {
        return Err(DENIED);
    }
    Ok(short.to_owned())
}

impl Instance {
    pub(super) fn check(pool: &Pool, vm: Identity, body: Value) -> ResultOf<Self> {
        let project = format!(
            "https://www.googleapis.com/compute/v1/projects/{}",
            pool.project
        );
        let zone = format!("{project}/zones/{}", vm.zone);
        let labels = &body["labels"];
        let plan = labels["boxlite-plan"].as_str().ok_or(DENIED)?;
        let prefix = if pool.env == "ultra" {
            "ultra-next-"
        } else {
            "next-"
        };
        let number = vm
            .instance_name
            .strip_prefix(&format!("{prefix}{plan}-"))
            .ok_or(DENIED)?;
        if !name(plan)
            || number.len() != 4
            || !number.bytes().all(|v| v.is_ascii_digit())
            || body["status"] != "RUNNING"
            || body["id"] != vm.instance_id
            || body["name"] != vm.instance_name
            || body["zone"] != zone
            || body["selfLink"] != format!("{zone}/instances/{}", vm.instance_name)
            || labels["boxlite-stage"] != pool.env
            || labels["boxlite-pool"] != "next"
            || labels["boxlite-role"] != "runner"
            || pool.env == "ultra" && labels["boxlite-channel"] != "release"
            || labels
                .get("boxlite-host")
                .is_some_and(|host| host != &vm.instance_id)
            || one(&body, "serviceAccounts")?["email"] != pool.account()
        {
            return Err(DENIED);
        }
        let nic = one(&body, "networkInterfaces")?;
        let private_ip = nic["networkIP"]
            .as_str()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .ok_or(DENIED)?;
        if !private_ip.is_private()
            || nic["network"] != format!("{project}/global/networks/{}", pool.scope())
            || nic["subnetwork"]
                != format!(
                    "{project}/regions/{}/subnetworks/{}",
                    pool.region,
                    pool.scope()
                )
            || ["accessConfigs", "ipv6AccessConfigs"].iter().any(|k| {
                nic.get(k)
                    .is_some_and(|a| !a.as_array().is_some_and(Vec::is_empty))
            })
        {
            return Err(DENIED);
        }
        let [boot, data] = body["disks"].as_array().ok_or(DENIED)?.as_slice() else {
            return Err(DENIED);
        };
        let data_name = disk(data, &zone)?;
        let disk_bytes = data["diskSizeGb"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .and_then(|n| n.checked_mul(1 << 30))
            .ok_or(DENIED)?;
        let boot_disk = disk(boot, &zone)?;
        let image_digest = item(&body, "boxlite-image-digest")?;
        let runtime = item(&body, "boxlite-native-sha256")?;
        if boot_disk == data_name
            || disk_bytes == 0
            || boot["boot"] != true
            || data
                .get("boot")
                .is_some_and(|boot| boot.as_bool() != Some(false))
            || data["deviceName"] != "data"
            || data["autoDelete"] != false
            || item(&body, "boxlite-environment")? != pool.env
            || !valid_binary_digest(image_digest)
            || !valid_binary_digest(&format!("sha256:{runtime}"))
        {
            return Err(DENIED);
        }
        let machine = body["machineType"]
            .as_str()
            .and_then(|s| s.strip_prefix(&format!("{zone}/machineTypes/")))
            .filter(|s| name(s))
            .ok_or(DENIED)?;
        Ok(Self {
            runner_id: super::runner_id(&pool.env, &pool.project, &vm.zone, &vm.instance_id),
            boot_disk,
            image_digest: image_digest.into(),
            private_ip,
            zone: vm.zone,
            name: vm.instance_name,
            id: vm.instance_id,
            plan: plan.into(),
            disk: data_name,
            disk_bytes,
            machine: machine.into(),
            runtime: runtime.into(),
        })
    }

    pub(super) fn bind_registration(
        self,
        pool: &Pool,
        r: &RegisterRunnerRequest,
    ) -> ResultOf<Self> {
        let addr = r.rpc_addr.parse::<SocketAddrV4>().map_err(|_| DENIED)?;
        if addr != SocketAddrV4::new(self.private_ip, pool.runner_port)
            || self.image_digest != r.image_digest
            || !Uuid::parse_str(&r.disk_identity)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == r.disk_identity)
        {
            return Err(DENIED);
        }
        Ok(self)
    }
}
