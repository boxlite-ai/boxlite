use super::*;
use serde_json::json;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Vm {
    pub project: String,
    pub id: String,
    pub zone: String,
    pub name: String,
    pub plan_id: String,
    pub machine: String,
    pub status: String,
    #[serde(default)]
    pub creation_ms: Option<u64>,
    pub labels: BTreeMap<String, String>,
    pub disks: Vec<Disk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) program: Option<cp_gce::BootProgram>,
    fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Disk {
    pub name: String,
    pub device: String,
    pub auto_delete: bool,
}

impl Vm {
    pub fn labeled(&self) -> bool {
        self.labels.get("boxlite-host") == Some(&self.id)
    }

    pub(super) fn parse(c: &Config, v: &Value) -> Result<Self> {
        let field = |key: &str| {
            v[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("incomplete VM identity")
        };
        let id = field("id")?;
        let zone = last(&v["zone"])?;
        let instance = field("name")?;
        let labels = &v["labels"];
        let plan = labels["boxlite-plan"]
            .as_str()
            .ok_or("missing Runner plan")?;
        if c.environment == "ultra" {
            if labels["boxlite-channel"] != c.channel() {
                return Err("ultra VM belongs to a different release channel".into());
            }
            let [nic] = array(&v["networkInterfaces"])?.as_slice() else {
                return Err("unexpected ultra interface count".into());
            };
            let [account] = array(&v["serviceAccounts"])?.as_slice() else {
                return Err("unexpected ultra identity count".into());
            };
            if !nic["network"].as_str().is_some_and(|n| {
                n.ends_with(&format!("projects/{}/global/networks/ultra", c.project))
            }) || !nic["subnetwork"].as_str().is_some_and(|n| {
                n.ends_with(&format!(
                    "projects/{}/regions/{}/subnetworks/ultra",
                    c.project, c.region
                ))
            }) || account["email"]
                != format!("ultra-runner@{}.iam.gserviceaccount.com", c.project)
                || ["accessConfigs", "ipv6AccessConfigs"].iter().any(|k| {
                    nic.get(k)
                        .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
                })
            {
                return Err("ultra VM not on the private network or wrong service account".into());
            }
        }
        if !identity(id)
            || !c.zone(zone)
            || !name(instance)
            || !name(plan)
            || !instance.starts_with(&vm_prefix(&c.environment, plan))
            || labels["boxlite-pool"] != "next"
            || labels["boxlite-stage"] != c.environment
            || labels["boxlite-role"] != "runner"
            || !field("selfLink")?.ends_with(&format!(
                "projects/{}/zones/{zone}/instances/{instance}",
                c.project
            ))
        {
            return Err("unexpected VM scope or plan".into());
        }
        let mut disks = vec![];
        for d in array(&v["disks"])? {
            let disk = last(&d["source"])?;
            if !d["source"].as_str().is_some_and(|s| {
                s.ends_with(&format!("projects/{}/zones/{zone}/disks/{disk}", c.project))
            }) {
                return Err("cross-project or regional disk".into());
            }
            disks.push(Disk {
                name: disk.into(),
                device: d["deviceName"]
                    .as_str()
                    .ok_or("missing device name")?
                    .into(),
                auto_delete: d["autoDelete"].as_bool().ok_or("unknown disk retention")?,
            });
        }
        if disks.len() != 2
            || disks[0].name == disks[1].name
            || disks[1].device != "data"
            || disks[1].auto_delete
        {
            return Err("invalid attached disks".into());
        }
        Ok(Self {
            project: c.project.clone(),
            id: id.into(),
            zone: zone.into(),
            name: instance.into(),
            plan_id: plan.into(),
            machine: last(&v["machineType"])?.into(),
            status: field("status")?.into(),
            creation_ms: v
                .get("creationTimestamp")
                .map(|stamp| -> Result<u64> {
                    let t = chrono::DateTime::parse_from_rfc3339(
                        stamp.as_str().ok_or("missing creation time")?,
                    )?;
                    Ok(t.timestamp_millis().try_into()?)
                })
                .transpose()?,
            labels: serde_json::from_value(labels.clone())?,
            program: cp_gce::BootProgram::read(&c.environment, v)
                .map_err(|_| "invalid live Runner program metadata")?,
            disks,
            fingerprint: field("labelFingerprint")?.into(),
        })
    }

    fn path(&self) -> String {
        format!("/zones/{}/instances/{}", self.zone, self.name)
    }
}

impl Cloud {
    pub(super) async fn aggregated(&self, kind: &str, filter: &str) -> Result<Vec<Value>> {
        let path = format!(
            "compute/v1/projects/{}/aggregated/{kind}",
            self.config.project
        );
        let pages = self
            .transport
            .pages(
                Service::Compute,
                &path,
                &[("filter", filter), ("returnPartialSuccess", "false")],
            )
            .await?;
        let mut values = vec![];
        for page in pages {
            if page.get("items").is_none() && page["warning"]["code"] == "NO_RESULTS_ON_PAGE" {
                continue;
            }
            for (scope, group) in page["items"].as_object().ok_or("missing GCE list")? {
                if group.get("warning").is_some() {
                    if group["warning"]["code"] == "NO_RESULTS_ON_PAGE" && group.get(kind).is_none()
                    {
                        continue;
                    }
                    return Err("incomplete GCE scope".into());
                }
                for item in array(&group[kind])? {
                    if kind == "instances" && *scope != format!("zones/{}", last(&item["zone"])?) {
                        return Err("zone page mismatch".into());
                    }
                    values.push(item.clone());
                }
            }
        }
        Ok(values)
    }

    pub async fn inventory(&self) -> Result<Vec<Vm>> {
        let c = &self.config;
        let filter = format!(
            "(labels.boxlite-stage = \"{}\") AND (labels.boxlite-pool = \"next\") AND (labels.boxlite-role = \"runner\")",
            c.environment
        );
        let mut seen = BTreeMap::new();
        let mut names = HashSet::new();
        for item in self.aggregated("instances", &filter).await? {
            // Discover all zones in the region, including retired launch zones.
            if !c.zone(last(&item["zone"])?) {
                continue;
            }
            let vm = Vm::parse(c, &item)?;
            if let Some(old) = seen.get(&vm.id) {
                if old != &vm {
                    return Err("conflicting inventory pages".into());
                }
                continue;
            }
            if !names.insert((vm.zone.clone(), vm.name.clone())) {
                return Err("instance replaced during scan".into());
            }
            seen.insert(vm.id.clone(), vm);
        }
        Ok(seen.into_values().collect())
    }

    async fn current(&self, vm: &Vm) -> Result<Vm> {
        let actual = Vm::parse(&self.config, &self.get(&vm.path()).await?)?;
        if actual.id != vm.id
            || actual.project != vm.project
            || actual.zone != vm.zone
            || actual.name != vm.name
            || actual.plan_id != vm.plan_id
            || actual.machine != vm.machine
            || actual.disks != vm.disks
            || actual.program != vm.program
            || actual
                .labels
                .get("boxlite-host")
                .is_some_and(|v| v != &vm.id)
        {
            return Err("Runner replaced, relabeled or disks changed".into());
        }
        Ok(actual)
    }

    #[cfg(test)]
    pub(super) async fn label(&self, vm: &Vm) -> Result<()> {
        self.label_guarded(vm, || Ok(())).await
    }

    /// One write per pass. A timeout or 412 is followed by a fresh read,
    /// never an automatic write retry using a stale fingerprint.
    pub async fn label_guarded(
        &self,
        vm: &Vm,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut fresh = self.current(vm).await?;
        if fresh.labeled() {
            return Ok(());
        }
        fresh.labels.insert("boxlite-host".into(), vm.id.clone());
        let body = json!({"labels":fresh.labels,"labelFingerprint":fresh.fingerprint});
        authorize()?;
        let reply = self
            .compute(
                Method::POST,
                &format!("{}/setLabels", vm.path()),
                &[],
                Some(&body),
            )
            .await;
        if self.current(vm).await?.labeled() {
            return Ok(());
        }
        reply?;
        Err("host label not yet visible".into())
    }

    #[cfg(test)]
    pub(super) async fn delete(&self, vm: &Vm, request_id: &str) -> Result<Receipt> {
        self.delete_guarded(vm, request_id, || Ok(())).await
    }

    pub async fn delete_guarded(
        &self,
        vm: &Vm,
        request_id: &str,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Receipt> {
        if self.config.is_mock_pool() {
            return Err("synthetic drain evidence cannot authorize VM deletion".into());
        }
        if uuid::Uuid::parse_str(request_id)?.is_nil() {
            return Err("nil deletion request".into());
        }
        let current = self.current(vm).await?;
        if !current.labeled() || current.status != "RUNNING" {
            return Err("cannot verify deletion target".into());
        }
        authorize()?;
        let op = self
            .compute(
                Method::DELETE,
                &vm.path(),
                &[("requestId", request_id)],
                None,
            )
            .await?;
        if op["targetId"] != vm.id
            || op["clientOperationId"] != request_id
            || op["operationType"] != "delete"
        {
            return Err("unconfirmed GCE deletion receipt".into());
        }
        Ok(Receipt {
            operation_id: op["name"]
                .as_str()
                .ok_or("missing delete operation")?
                .into(),
            operation_group_id: String::new(),
        })
    }

    /// A name can be reused. Identify the original incarnation by its numeric
    /// ID and the one delete request that was committed for it. Never send a
    /// mutation from reconciliation, even when the first response was lost.
    pub async fn deleted(
        &self,
        vm: &Vm,
        request_id: &str,
        saved: Option<&str>,
    ) -> Result<Option<String>> {
        let request = uuid::Uuid::parse_str(request_id)?;
        if vm.project != self.config.project
            || !self.config.zone(&vm.zone)
            || !identity(&vm.id)
            || !name(&vm.name)
            || request.is_nil()
            || request.to_string() != request_id
        {
            return Err("invalid deletion scope".into());
        }
        let zone = format!("projects/{}/zones/{}", vm.project, vm.zone);
        let target = format!("{zone}/instances/{}", vm.name);
        let path = format!("compute/v1/{zone}/operations");
        let filter = format!("clientOperationId = \"{request_id}\"");
        let mut found = None;
        for page in self
            .transport
            .pages(Service::Compute, &path, &[("filter", &filter)])
            .await?
        {
            if page["kind"] != "compute#operations" {
                return Err("invalid deletion operation list".into());
            }
            let Some(items) = page.get("items") else {
                continue;
            };
            for op in array(items)? {
                let operation = op["name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("missing deletion operation ID")?;
                if found.is_some()
                    || saved.is_some_and(|s| s != operation)
                    || op["kind"] != "compute#operation"
                    || op["operationType"] != "delete"
                    || op["targetId"] != vm.id
                    || op["clientOperationId"] != request_id
                    || !resource(&op["zone"], &zone)
                    || !resource(&op["targetLink"], &target)
                    || op["status"] != "DONE"
                    || op.get("error").is_some()
                    || op.get("httpErrorStatusCode").is_some()
                    || op.get("httpErrorMessage").is_some()
                {
                    return Err("unverified original deletion operation".into());
                }
                found = Some(operation.to_owned());
            }
        }
        let Some(operation) = found else {
            return Ok(None);
        };
        let path = format!("compute/v1/{zone}/instances");
        // A name filter would miss the original ID under a changed name.
        // A different ID occupying the old name contradicts continuous protection.
        for page in self.transport.pages(Service::Compute, &path, &[]).await? {
            if page["kind"] != "compute#instanceList" {
                return Err("invalid deletion inventory".into());
            }
            let Some(items) = page.get("items") else {
                continue;
            };
            for item in array(items)? {
                let id = item["id"]
                    .as_str()
                    .filter(|id| identity(id))
                    .ok_or("instance identity missing")?;
                let instance = item["name"]
                    .as_str()
                    .filter(|s| name(s))
                    .ok_or("instance name missing")?;
                if id == vm.id || instance == vm.name {
                    return Ok(None);
                }
            }
        }
        // The removed report checks the original disks and credential evidence
        // separately. An empty VM list attests neither outcome.
        Ok(Some(operation))
    }
}

fn resource(value: &Value, path: &str) -> bool {
    value.as_str().is_some_and(|link| {
        link.strip_suffix(path)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    })
}

impl Cloud {
    async fn data_disk(&self, vm: &Vm) -> Result<(String, String, u64)> {
        let current = self.current(vm).await?;
        let disk = &current.disks[1];
        if current.status != "RUNNING" || disk.auto_delete {
            return Err("not a retained data disk".into());
        }
        let path = format!("/zones/{}/disks/{}", current.zone, disk.name);
        let data = self.get(&path).await?;
        let [user] = array(&data["users"])?.as_slice() else {
            return Err("not a single-writer disk".into());
        };
        let binding = format!("projects/{}{}", current.project, current.path());
        if data["status"] != "READY"
            || data["name"] != disk.name
            || last(&data["type"])? != "hyperdisk-balanced"
            || !user.as_str().is_some_and(|s| s.ends_with(&binding))
        {
            return Err("data disk attachment mismatch".into());
        }
        let id = data["id"]
            .as_str()
            .filter(|s| identity(s))
            .ok_or("missing disk identity")?;
        Ok((path, id.into(), number(&data["sizeGb"])?))
    }

    pub async fn size_gib(&self, vm: &Vm) -> Result<u64> {
        Ok(self.data_disk(vm).await?.2)
    }

    /// Acceptance by GCE does not imply free space. Only an updated Runner
    /// sample after filesystem growth can satisfy the original shortfall.
    pub async fn resize_guarded(
        &self,
        vm: &Vm,
        size_gib: u64,
        request_id: &str,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if self.config.is_mock_pool() {
            return Err("synthetic usage cannot authorize disk changes".into());
        }
        if uuid::Uuid::parse_str(request_id)?.is_nil() || !(10..=65536).contains(&size_gib) {
            return Err("invalid disk resize".into());
        }
        let (path, id, current) = self.data_disk(vm).await?;
        if current >= size_gib {
            return Err("disk already at or above target".into());
        }
        authorize()?;
        let result = self
            .compute(
                Method::POST,
                &format!("{path}/resize"),
                &[("requestId", request_id)],
                Some(&json!({"sizeGb":size_gib.to_string()})),
            )
            .await?;
        if result["targetId"] != id
            || result["clientOperationId"] != request_id
            || result.get("error").is_some()
        {
            return Err("resize receipt mismatch".into());
        }
        Ok(())
    }
}
