use super::*;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Receipt {
    pub operation_id: String,
    pub operation_group_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Failure {
    Stock,
    Quota,
    Rejected,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    /// Native enrollment waits for a successful insert, not just VM labels.
    #[serde(skip)]
    pub(crate) confirmed: BTreeMap<String, String>,
    pub receipt: Option<Receipt>,
    pub delivered: Vec<Vm>,
    pub failed: u32,
    pub unknown: u32,
    pub failures: Vec<Failure>,
}

impl Report {
    /// Labels are not sufficient evidence that this insert created the VM.
    pub fn confirmed_insert(&self, vm: &Vm) -> bool {
        self.confirmed.get(&vm.name) == Some(&vm.id)
    }
}

fn reason(op: &Value) -> Result<Failure> {
    let code = op["error"]["errors"][0]["code"]
        .as_str()
        .ok_or("missing GCE failure code")?;
    Ok(
        if code.contains("RESOURCE_POOL_EXHAUSTED") || code.contains("STOCKOUT") {
            Failure::Stock
        } else if code.contains("QUOTA")
            || code.contains("IP_SPACE_EXHAUSTED")
            || code.contains("IP_RANGE_EXHAUSTED")
        {
            Failure::Quota
        } else if code.contains("PERMISSION")
            || code.contains("FORBIDDEN")
            || code.contains("INVALID")
            || code.contains("AUTH")
        {
            Failure::Rejected
        } else {
            Failure::Other
        },
    )
}

impl Batch {
    fn receipt(&self, operation: &Value) -> Result<Receipt> {
        if operation["clientOperationId"] != self.request_id
            || operation["operationType"] != "bulkInsert"
            || last(&operation["region"])? != self.region
        {
            return Err("bulk receipt scope mismatch".into());
        }
        Ok(Receipt {
            operation_id: operation["name"]
                .as_str()
                .filter(|s| {
                    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                .ok_or("missing operation name")?
                .to_string(),
            operation_group_id: operation["operationGroupId"]
                .as_str()
                .filter(|s| name(s))
                .ok_or("missing operation group")?
                .to_string(),
        })
    }

    pub(super) fn report(
        &self,
        inventory: &[Vm],
        receipt: Option<Receipt>,
        operations: &[Value],
    ) -> Result<Report> {
        let mut delivered = vec![];
        let mut names = BTreeMap::new();
        let program = self.boot_program();
        for vm in inventory.iter().filter(|v| v.plan_id == self.plan_id) {
            if vm.project != self.project
                || vm.program != program
                || vm.machine != self.candidate.machine
                || !self.zones().any(|zone| zone == vm.zone)
                || names.insert(vm.name.as_str(), vm).is_some()
            {
                return Err("unexpected instance for Runner plan".into());
            }
            delivered.push(vm.clone());
        }
        let mut failed = BTreeMap::new();
        let mut successful = BTreeMap::new();
        if let Some(saved) = &receipt {
            for op in operations {
                if op["operationGroupId"] != saved.operation_group_id {
                    return Err("cross-group result".into());
                }
                if op["operationType"] != "insert" || op["status"] != "DONE" {
                    continue;
                }
                let target = last(&op["targetLink"])?;
                if !target.starts_with(&vm_prefix(
                    self.body["instanceProperties"]["labels"]["boxlite-stage"]
                        .as_str()
                        .ok_or("missing batch stage")?,
                    &self.plan_id,
                )) || !op["targetLink"].as_str().is_some_and(|uri| {
                    self.zones().any(|zone| {
                        uri.ends_with(&format!(
                            "projects/{}/zones/{zone}/instances/{target}",
                            self.project
                        )) && names.get(target).is_none_or(|vm| vm.zone == zone)
                    })
                }) {
                    return Err("operation target does not match plan".into());
                }
                if op.get("error").is_some() {
                    let cause = reason(op)?;
                    if failed
                        .insert(target, cause)
                        .is_some_and(|prev| prev != cause)
                    {
                        return Err("conflicting insert failures".into());
                    }
                } else {
                    let id = op["targetId"]
                        .as_str()
                        .filter(|s| identity(s))
                        .ok_or("missing operation target ID")?;
                    if names.get(target).is_some_and(|observed| observed.id != id)
                        || successful.insert(target, id).is_some_and(|prev| prev != id)
                    {
                        return Err("GCE operation and actual instance disagree".into());
                    }
                }
            }
        }
        // A success not visible in the inventory may still be starting.
        // A name appearing in both sets is never evidence of released quota.
        failed
            .retain(|target, _| !names.contains_key(*target) && !successful.contains_key(*target));
        let known = names.len()
            + successful
                .keys()
                .filter(|target| !names.contains_key(**target))
                .count()
            + failed.len();
        if known > self.count as usize {
            return Err("more results than requested".into());
        }
        let unknown = self.count - delivered.len() as u32 - failed.len() as u32;
        let confirmed = successful
            .into_iter()
            .filter_map(|(name, id)| {
                names
                    .get(name)
                    .filter(|vm| vm.id == id && vm.status == "RUNNING")
                    .map(|_| (name.to_owned(), id.to_owned()))
            })
            .collect();
        Ok(Report {
            confirmed,
            receipt,
            delivered,
            failed: failed.len() as u32,
            unknown,
            failures: failed.into_values().collect(),
        })
    }
}

impl Cloud {
    fn check_batch(&self, batch: &Batch) -> Result<()> {
        let c = &self.config;
        batch.validate_zones(c)?;
        let labels = &batch.body["instanceProperties"]["labels"];
        if batch.project != c.project
            || batch.region != c.region
            || batch.pool_id != c.pool_id
            || batch.body["namePattern"]
                != format!("{}####", vm_prefix(&c.environment, &batch.plan_id))
            || batch.tag.starts_with("mock-") != c.is_mock_pool()
            || c.environment == "ultra" && labels["boxlite-channel"] != c.channel()
            || labels["boxlite-plan"] != batch.plan_id
            || labels["boxlite-stage"] != c.environment
            || labels["boxlite-pool"] != "next"
            || labels["boxlite-role"] != "runner"
            || uuid::Uuid::parse_str(&batch.request_id)?.is_nil()
        {
            return Err("unexpected Runner batch".into());
        }
        batch.check_native(c)
    }

    /// Call only after a durable transition of a newly prepared plan.
    pub async fn submit(&self, batch: &Batch) -> Result<Receipt> {
        self.check_batch(batch)?;
        // Older persisted batches used preferences alone. Keep them
        // readable for reconciliation, but never submit an unpinned batch.
        if batch.body["locationPolicy"]
            != release::location_policy(&batch.candidate.zone, &batch.fallback_zones)
        {
            return Err("batch is not pinned to its allocated zone".into());
        }
        if self.config.environment == "ultra" {
            let template = format!(
                "projects/{}/global/instanceTemplates/{}",
                self.config.project, self.config.template
            );
            let properties = &batch.body["instanceProperties"];
            if batch.body["sourceInstanceTemplate"] != template
                || number(&batch.body["count"])? != u64::from(batch.count)
                || properties["machineType"] != batch.candidate.machine
                || ["networkInterfaces", "serviceAccounts", "tags"]
                    .iter()
                    .any(|key| properties.get(key).is_some())
                || self.config.is_mock_pool() && batch.count != 1
            {
                return Err("ultra request overrides protected deployment inputs".into());
            }
        }
        if batch.config_version != self.config.config_version {
            return Err("stale unsent plan".into());
        }
        let path = format!("/regions/{}/instances/bulkInsert", batch.region);
        let result = self
            .compute(
                Method::POST,
                &path,
                &[("requestId", &batch.request_id)],
                Some(&batch.body),
            )
            .await?;
        batch.receipt(&result)
    }

    /// Read-only even when GCE no longer retains an operation. Absence is
    /// insufficient to release capacity or mint another request ID.
    pub async fn reconcile(
        &self,
        batch: &Batch,
        saved: Option<&Receipt>,
        inventory: &[Vm],
    ) -> Result<Report> {
        self.check_batch(batch)?;
        let receipt = if let Some(saved) = saved {
            let root = self
                .get(&format!(
                    "/regions/{}/operations/{}",
                    batch.region, saved.operation_id
                ))
                .await?;
            if batch.receipt(&root)? != *saved {
                return Err("operation changed".into());
            }
            saved.clone()
        } else {
            let roots = self
                .aggregated(
                    "operations",
                    &format!("clientOperationId = \"{}\"", batch.request_id),
                )
                .await?;
            let mut matches = roots
                .iter()
                .filter(|op| op["operationType"] == "bulkInsert");
            let Some(first) = matches.next() else {
                return batch.report(inventory, None, &[]);
            };
            let receipt = batch.receipt(first)?;
            for op in matches {
                if batch.receipt(op)? != receipt {
                    return Err("multiple operations for request ID".into());
                }
            }
            receipt
        };
        let children = self
            .aggregated(
                "operations",
                &format!("operationGroupId = \"{}\"", receipt.operation_group_id),
            )
            .await?;
        batch.report(inventory, Some(receipt), &children)
    }
}
