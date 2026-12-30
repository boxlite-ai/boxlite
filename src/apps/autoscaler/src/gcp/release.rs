use super::*;
use cp_contracts::runner::valid_binary_digest;
use cp_gce::BootProgram;
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Image {
    pub path: String,
    pub id: String,
}

#[derive(Debug, Deserialize)]
struct CandidateManifest {
    #[serde(default, deserialize_with = "pin")]
    mock_environment: Option<String>,
    tag: String,
    sha: String,
    runner_next: Artifact,
}
#[derive(Debug, Deserialize)]
struct Artifact {
    pool: String,
    binary_digest: String,
    package_sha256: String,
    package_uri: String,
    template_version: String,
    system_image: Image,
    data_image: Image,
    // Missing on pre-native releases. Explicit null or a partial set of pins
    // cannot silently select the older bootstrap protocol.
    #[serde(default, deserialize_with = "pin")]
    native_sha256: Option<String>,
    #[serde(default, deserialize_with = "pin")]
    build_sha256: Option<String>,
    #[serde(default, deserialize_with = "pin")]
    image_digest: Option<String>,
    #[serde(default, deserialize_with = "pin")]
    program_source: Option<String>,
}

fn pin<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

const PACKAGE_IMAGE: &str = "ultra-runner-next-pkg1-";

fn check_program_image(project: &str, system: &Image, data: &Image, package: bool) -> Result<()> {
    let reserved = |image: &Image| {
        image
            .path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with(PACKAGE_IMAGE))
    };
    let prefix = format!("projects/{project}/global/images/");
    if reserved(data)
        || reserved(system) != package
        || package
            && (!system
                .path
                .strip_prefix(&prefix)
                .and_then(|name| name.strip_prefix(PACKAGE_IMAGE))
                .is_some_and(|id| hex(id, 20))
                || !data.path.strip_prefix(&prefix).is_some_and(|s| {
                    name(s) && s.starts_with("ultra-") && !s.starts_with("ultra-mock-")
                })
                || !identity(&system.id)
                || !identity(&data.id)
                || system.id == data.id)
    {
        return Err("Runner program and system image disagree".into());
    }
    Ok(())
}

impl Artifact {
    fn native(&self, c: &Config) -> Result<Option<Native>> {
        let program = match self.program_source.as_deref() {
            None => None,
            Some(source @ "package-v1")
                if c.environment == "ultra"
                    && BootProgram::bucket(&self.package_uri) == Some(&c.bucket) =>
            {
                Some(Program {
                    source: source.into(),
                    uri: self.package_uri.clone(),
                    sha256: self.package_sha256.clone(),
                })
            }
            _ => return Err("invalid native Runner program source".into()),
        };
        check_program_image(
            &c.project,
            &self.system_image,
            &self.data_image,
            program.is_some(),
        )?;
        match (&self.native_sha256, &self.build_sha256, &self.image_digest) {
            (None, None, None) if program.is_none() => Ok(None),
            (Some(runtime), Some(build), Some(image))
                if !c.is_mock_pool()
                    && hex(runtime, 64)
                    && hex(build, 64)
                    && valid_binary_digest(image) =>
            {
                Ok(Some(Native {
                    runtime: runtime.clone(),
                    image: image.clone(),
                    program,
                }))
            }
            _ => Err("invalid or incomplete native Runner release".into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Program {
    source: String,
    uri: String,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Native {
    pub runtime: String,
    pub image: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "pin"
    )]
    program: Option<Program>,
}

impl Native {
    fn metadata<'a>(&'a self, env: &'a str, binary: &'a str) -> Vec<(&'static str, &'a str)> {
        let mut items: Vec<(&str, &str)> = vec![
            ("boxlite-native-sha256", &self.runtime),
            ("boxlite-image-digest", &self.image),
            ("boxlite-environment", env),
        ];
        if let Some(p) = &self.program {
            items.extend([
                ("boxlite-native-package-uri", p.uri.as_str()),
                ("boxlite-native-package-sha256", p.sha256.as_str()),
                ("boxlite-native-binary-digest", binary),
            ]);
        }
        items
    }
}

#[derive(Debug)]
pub struct Release {
    config: Config,
    tag: String,
    manifest_sha256: String,
    artifact: Artifact,
    template_id: String,
    overrides: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Batch {
    pub project: String,
    pub region: String,
    pub pool_id: String,
    pub plan_id: String,
    pub request_id: String,
    pub config_version: u64,
    pub template_id: String,
    pub candidate: Candidate,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_zones: Vec<String>,
    pub count: u32,
    pub tag: String,
    pub manifest_sha256: String,
    pub binary_digest: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "pin"
    )]
    pub(crate) native: Option<Native>,
    pub system_image: Image,
    pub data_image: Image,
    pub body: Value,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Cloud {
    pub async fn prepare(&self, tag: &str, sha: &str) -> Result<Release> {
        let c = &self.config;
        if !tag.split('.').all(name) || tag.len() > 128 || !hex(sha, 64) {
            return Err("invalid stable pointer".into());
        }
        let key = format!("releases/{tag}/release-candidate.json");
        let raw = self
            .transport
            .bytes(
                Service::Storage,
                Method::GET,
                &["storage", "v1", "b", &c.bucket, "o", &key],
                &[("alt", "media")],
                None,
            )
            .await?;
        if format!("{:x}", Sha256::digest(&raw)) != sha {
            return Err("candidate manifest bytes changed".into());
        }
        let candidate: CandidateManifest = serde_json::from_slice(&raw)?;
        let a = candidate.runner_next;
        let mock = c.is_mock_pool();
        if mock != tag.starts_with("mock-")
            || candidate.mock_environment.as_deref() != mock.then_some("ultra")
            || [&a.system_image, &a.data_image].iter().any(|image| {
                let component = image.path.rsplit('/').next().unwrap_or_default();
                component.starts_with("ultra-mock-") != mock
                    || mock
                        && !image.path.starts_with(&format!(
                            "projects/{}/global/images/ultra-mock-",
                            c.project
                        ))
            })
            || mock
                != a.package_uri
                    .rsplit('/')
                    .nth(1)
                    .is_some_and(|version| version.starts_with("mock-"))
        {
            return Err("mock artifacts require the isolated ultra mock pool".into());
        }
        if candidate.tag != tag
            || !hex(&candidate.sha, 40)
            || a.pool != "next"
            || a.template_version != c.template_version
            || !hex(&a.package_sha256, 64)
            || !valid_binary_digest(&a.binary_digest)
            || !a
                .package_uri
                .strip_prefix(&format!("gs://{}/releases/", c.bucket))
                .and_then(|tail| tail.strip_suffix("/runner-next.tar.gz"))
                .is_some_and(|version| version.split('.').all(name))
            || mock
                && a.package_uri != format!("gs://{}/releases/{tag}/runner-next.tar.gz", c.bucket)
            || a.system_image.id == a.data_image.id
        {
            return Err("candidate and Runner artifact disagree".into());
        }
        let template_path = format!("/global/instanceTemplates/{}", c.template);
        let (template, (), ()) = tokio::try_join!(
            self.get(&template_path),
            self.check_image(&a.system_image, c.storage.boot_gib),
            self.check_image(&a.data_image, c.storage.data_gib)
        )?;
        let id = template["id"]
            .as_str()
            .filter(|id| identity(id))
            .ok_or("missing template id")?;
        if template["name"] != c.template {
            return Err("unexpected GCE template".into());
        }
        let overrides = properties(c, &template["properties"], &a)?;
        Ok(Release {
            config: c.clone(),
            tag: tag.to_string(),
            manifest_sha256: sha.to_string(),
            artifact: a,
            template_id: id.into(),
            overrides,
        })
    }

    async fn check_image(&self, image: &Image, size: u64) -> Result<()> {
        let parts: Vec<_> = image.path.split('/').collect();
        let ["projects", project, "global", "images", resource] = parts.as_slice() else {
            return Err("expected immutable image path".into());
        };
        if !name(project) || !name(resource) || !identity(&image.id) {
            return Err("invalid image reference".into());
        }
        if self.config.environment == "ultra"
            && (*project != self.config.project || !resource.starts_with("ultra-"))
        {
            return Err("image outside the ultra project or release channel".into());
        }
        let actual = self
            .transport
            .json(
                Service::Compute,
                Method::GET,
                &format!("compute/v1/{}", image.path),
                &[],
                None,
            )
            .await?;
        if actual["id"] != image.id
            || actual["status"] != "READY"
            || number(&actual["diskSizeGb"])? > size
        {
            return Err("image identity, readiness or size mismatch".into());
        }
        Ok(())
    }
}

fn metadata_key(key: &str) -> Result<String> {
    let lower = key.to_ascii_lowercase();
    if [
        "password",
        "token",
        "secret",
        "private-key",
        "ssh-keys",
        "credential",
    ]
    .iter()
    .any(|s| lower.contains(s) && lower != "block-project-ssh-keys")
    {
        return Err("sensitive template metadata cannot be frozen in a plan".into());
    }
    Ok(lower)
}

fn properties(c: &Config, p: &Value, a: &Artifact) -> Result<Value> {
    let [nic] = array(&p["networkInterfaces"])?.as_slice() else {
        return Err("expected single private NIC".into());
    };
    let [account] = array(&p["serviceAccounts"])?.as_slice() else {
        return Err("expected one Runner service account".into());
    };
    let email = format!(
        "{}-runner@{}.iam.gserviceaccount.com",
        crate::namespace(&c.environment),
        c.project
    );
    if p["advancedMachineFeatures"]["enableNestedVirtualization"] != true
        || account["email"] != email
        || nic
            .get("ipv6AccessConfigs")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        || !p["labels"]["boxlite-host"].is_null()
        || nic
            .get("accessConfigs")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        || !nic["network"].as_str().is_some_and(|s| {
            s.ends_with(&format!(
                "projects/{}/global/networks/{}",
                c.project, c.network
            ))
        })
        || !nic["subnetwork"].as_str().is_some_and(|s| {
            s.ends_with(&format!(
                "projects/{}/regions/{}/subnetworks/{}",
                c.project, c.region, c.subnet
            ))
        })
    {
        return Err("template lacks nested virtualization, identity or private network".into());
    }
    let mut items = array(&p["metadata"]["items"])?.clone();
    let mut keys = HashSet::new();
    for item in &items {
        let key = item["key"].as_str().ok_or("template metadata key")?;
        let lower = metadata_key(key)?;
        if !keys.insert(lower.clone())
            || matches!(
                lower.as_str(),
                "boxlite-api"
                    | "boxlite-envoy"
                    | "boxlite-otlp"
                    | "boxlite-environment"
                    | "boxlite-image-digest"
            )
            || lower.starts_with("boxlite-native-")
            || lower.starts_with("boxlite-mock-")
        {
            return Err("duplicate or prebound Runner endpoint".into());
        }
    }
    for (role, url) in [
        ("api", &c.endpoints.api),
        ("envoy", &c.endpoints.envoy),
        ("otlp", &c.endpoints.otlp),
    ] {
        items.push(json!({"key":format!("boxlite-{role}"),"value":url}));
    }
    if c.is_mock_pool() {
        for (key, value) in [
            (
                "boxlite-mock-tag",
                a.package_uri.rsplit('/').nth(1).ok_or("missing mock tag")?,
            ),
            ("boxlite-mock-archive", a.package_sha256.as_str()),
            ("boxlite-mock-binary", a.binary_digest.as_str()),
        ] {
            items.push(json!({"key":key,"value":value}));
        }
    }
    if let Some(native) = a.native(c)? {
        for (key, value) in native.metadata(&c.environment, &a.binary_digest) {
            items.push(json!({"key":key,"value":value}));
        }
    }
    // JSON merge patch replaces arrays wholesale. Preserve attachment,
    // encryption and retention settings from the infrastructure template.
    let mut disks = array(&p["disks"])?.clone();
    if disks.len() != 2 || disks[0]["deviceName"] == disks[1]["deviceName"] {
        return Err("expected independent boot/data disks".into());
    }
    for (i, disk) in disks.iter_mut().enumerate() {
        let boot = i == 0;
        // GCE can omit false in a template GET. Our replacement array must
        // explicitly retain the data disk, regardless of API defaults.
        if !boot
            && (c.is_mock_pool() || a.native_sha256.is_some())
            && disk.get("autoDelete").is_none()
        {
            disk["autoDelete"] = json!(false);
        }
        if disk["boot"].as_bool().unwrap_or(false) != boot
            || !disk["deviceName"].is_string()
            || (!boot && (disk["deviceName"] != "data" || disk["autoDelete"] != false))
            || !disk["autoDelete"].is_boolean()
            || disk.get("source").is_some()
            || disk["initializeParams"].get("sourceSnapshot").is_some()
            || last(&disk["initializeParams"]["diskType"])? != "hyperdisk-balanced"
        {
            return Err("incompatible template disk".into());
        }
        let (image, size, iops, throughput) = if boot {
            (&a.system_image, c.storage.boot_gib, 3000, 140)
        } else {
            (
                &a.data_image,
                c.storage.data_gib,
                c.storage.iops,
                c.storage.throughput_mibps,
            )
        };
        let init = &mut disk["initializeParams"];
        init["diskType"] = json!("hyperdisk-balanced");
        init["sourceImage"] = json!(image.path);
        init["diskSizeGb"] = json!(size.to_string());
        init["provisionedIops"] = json!(iops.to_string());
        init["provisionedThroughput"] = json!(throughput.to_string());
    }
    Ok(json!({"metadata":{"items":items},"disks":disks}))
}

impl Release {
    /// Preserve the solver's qualified zone and reserve just one personal-IAM
    /// request. The external submitter independently rebuilds the same batch.
    pub fn delegated_batch(
        &self,
        plan_id: &str,
        request_id: &str,
        budget: &Budget,
        zone: &str,
    ) -> Result<Batch> {
        let mut matches = budget.candidates.iter().filter(|m| m.zone == zone);
        let candidate = matches.next().ok_or("unqualified delegated zone")?;
        if !self.config.native_delivery_shape()
            || matches.next().is_some()
            || budget.limit(candidate) == 0
            || self.artifact.native(&self.config)?.is_none()
        {
            return Err("invalid or exhausted delegated capacity".into());
        }
        self.batch(plan_id, request_id, candidate, 1)
    }

    pub fn binary_digest(&self) -> &str {
        &self.artifact.binary_digest
    }

    pub fn batch(
        &self,
        plan_id: &str,
        request_id: &str,
        candidate: &Candidate,
        count: u32,
    ) -> Result<Batch> {
        let c = &self.config;
        if !name(plan_id)
            || plan_id.len() > 49
            || vm_prefix(&c.environment, plan_id).len() + 4 > 63
            || uuid::Uuid::parse_str(request_id)?.is_nil()
            || !(1..=5000).contains(&count)
            || c.is_mock_pool() && count != 1
            || !c.machines.iter().any(|m| {
                m.machine == candidate.machine
                    && m.zone == candidate.zone
                    && m.cost == candidate.cost
            })
        {
            return Err("invalid or unqualified Runner batch".into());
        }
        let mut properties = self.overrides.clone();
        properties["machineType"] = json!(candidate.machine);
        properties["labels"] = json!({"boxlite-stage":c.environment,"boxlite-pool":"next","boxlite-role":"runner","boxlite-plan":plan_id});
        if c.environment == "ultra" {
            properties["labels"]["boxlite-channel"] = json!(c.channel());
        }
        let body = json!({
            "count":count.to_string(),"minCount":"1","namePattern":format!("{}####",vm_prefix(&c.environment,plan_id)),
            "sourceInstanceTemplate":format!("projects/{}/global/instanceTemplates/{}",c.project,c.template),
            "locationPolicy":location_policy(&candidate.zone, &[]),
            "instanceProperties":properties
        });
        Ok(Batch {
            project: c.project.clone(),
            region: c.region.clone(),
            pool_id: c.pool_id.clone(),
            plan_id: plan_id.into(),
            request_id: request_id.into(),
            config_version: c.config_version,
            template_id: self.template_id.clone(),
            candidate: candidate.clone(),
            fallback_zones: Vec::new(),
            count,
            tag: self.tag.clone(),
            manifest_sha256: self.manifest_sha256.clone(),
            binary_digest: self.artifact.binary_digest.clone(),
            native: self.artifact.native(c)?,
            system_image: self.artifact.system_image.clone(),
            data_image: self.artifact.data_image.clone(),
            body,
        })
    }
}

// ALLOW alone still permits placement outside the allocation. The explicit
// list is part of the immutable request and must survive a lost reply.
pub(super) fn location_policy(first: &str, rest: &[String]) -> Value {
    let mut zones = Vec::new();
    let mut locations = json!({});
    for zone in std::iter::once(first).chain(rest.iter().map(String::as_str)) {
        let path = format!("zones/{zone}");
        zones.push(json!({"zone":path}));
        locations[path] = json!({"preference":"ALLOW"});
    }
    json!({"targetShape":"ANY","zones":zones,"locations":locations})
}

impl Release {
    /// One isolated VM, with GCE free to choose between qualified zones.
    /// Reserve the common dimensions once and Hyperdisk performance in every
    /// possible zone until the delivered VM establishes its actual location.
    pub fn rehearsal_batch(&self, plan: &str, request: &str, budget: &Budget) -> Result<Batch> {
        let c = &self.config;
        let first = budget.candidates.first().ok_or("no qualified candidate")?;
        if !c.is_mock_pool() || c.machines.len() != budget.candidates.len() {
            return Err("incomplete rehearsal inventory".into());
        }
        let mut batch = self.batch(plan, request, first, 1)?;
        for (m, candidate) in c.machines.iter().zip(&budget.candidates) {
            if m.zone != candidate.zone
                || m.machine != first.machine
                || candidate.machine != first.machine
                || candidate.physical != first.physical
                || m.cost != first.cost
                || candidate.cost != first.cost
                || candidate.capabilities != first.capabilities
                || budget.limit(candidate) == 0
            {
                return Err("inconsistent or exhausted rehearsal shape".into());
            }
            for kind in ["iops", "throughput"] {
                let key = format!("{kind}/{}", m.zone);
                let amount = *candidate.charges.get(&key).ok_or("missing zonal charge")?;
                batch.candidate.charges.insert(key, amount);
            }
            if m.zone != first.zone {
                batch.fallback_zones.push(m.zone.clone());
            }
        }
        batch.validate_zones(c)?;
        batch.body["locationPolicy"] = location_policy(&first.zone, &batch.fallback_zones);
        Ok(batch)
    }
}

impl Batch {
    pub(crate) fn matches_registration(
        &self,
        info: &cp_contracts::redis::native::RunnerInfo,
    ) -> bool {
        info.matches_binary(&self.binary_digest)
            && self
                .native
                .as_ref()
                .is_none_or(|n| info.image_digest == n.image)
    }

    pub(crate) fn boot_program(&self) -> Option<BootProgram> {
        let n = self.native.as_ref()?;
        let p = n.program.as_ref()?;
        Some(BootProgram {
            uri: p.uri.clone(),
            sha256: p.sha256.clone(),
            binary_digest: self.binary_digest.clone(),
            runtime: n.runtime.clone(),
            image: n.image.clone(),
        })
    }

    pub(crate) fn matches_issuance(&self, vm: &cp_gce::Instance, env: &str) -> bool {
        self.native
            .as_ref()
            .is_some_and(|n| n.runtime == vm.runtime && n.image == vm.image_digest)
            && self.boot_program() == vm.program
            && self.check_program(env).is_ok()
    }

    fn check_program(&self, env: &str) -> Result<()> {
        let program = self.boot_program();
        check_program_image(
            &self.project,
            &self.system_image,
            &self.data_image,
            program.is_some(),
        )?;
        let properties = &self.body["instanceProperties"];
        if self.body.get("perInstanceProperties").is_some()
            || BootProgram::read(env, properties).map_err(|_| "invalid native program metadata")?
                != program
        {
            return Err("native program metadata changed after planning".into());
        }
        if let Some(p) = self.native.as_ref().and_then(|n| n.program.as_ref())
            && (p.source != "package-v1"
                || self.tag.starts_with("mock-")
                || !self.tag.split('.').all(name)
                || self.tag.len() > 128
                || !hex(&self.manifest_sha256, 64))
        {
            return Err("inconsistent package boot request".into());
        }
        if program.is_some() || properties.get("disks").is_some() {
            let disks = array(&properties["disks"])?;
            if disks.len() != 2
                || disks
                    .iter()
                    .zip([&self.system_image, &self.data_image])
                    .any(|(disk, image)| {
                        disk.get("source").is_some()
                            || disk["initializeParams"].get("sourceSnapshot").is_some()
                            || disk["initializeParams"]["sourceImage"] != image.path
                    })
            {
                return Err("Runner images changed after planning".into());
            }
        }
        Ok(())
    }

    pub(crate) fn check_native(&self, c: &Config) -> Result<()> {
        self.check_program(&c.environment)?;
        if let Some(n) = &self.native
            && (c.is_mock_pool()
                || !hex(&n.runtime, 64)
                || !valid_binary_digest(&n.image)
                || !valid_binary_digest(&self.binary_digest)
                || n.program
                    .as_ref()
                    .is_some_and(|p| BootProgram::bucket(&p.uri) != Some(&c.bucket)))
        {
            return Err("invalid frozen native Runner identity".into());
        }
        let items = array(&self.body["instanceProperties"]["metadata"]["items"])?;
        let mut expected = self
            .native
            .as_ref()
            .map(|n| n.metadata(&c.environment, &self.binary_digest))
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let mut keys = HashSet::new();
        for item in items {
            let key = item["key"].as_str().ok_or("missing metadata key")?;
            let lower = metadata_key(key)?;
            if (lower.starts_with("boxlite-native-")
                || matches!(
                    lower.as_str(),
                    "boxlite-environment" | "boxlite-image-digest"
                ))
                && !expected
                    .remove(key)
                    .is_some_and(|value| item["value"] == value)
                || !c.is_mock_pool() && lower.starts_with("boxlite-mock-")
                || !keys.insert(lower)
            {
                return Err("unexpected native Runner metadata".into());
            }
        }
        if !expected.is_empty() {
            return Err("native Runner metadata missing after planning".into());
        }
        Ok(())
    }

    pub(super) fn zones(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.candidate.zone.as_str())
            .chain(self.fallback_zones.iter().map(String::as_str))
    }

    // In flight, every eligible zone needs headroom. After placement, pin
    // historical inventory and delayed quota accounting to the actual zone.
    pub(crate) fn placed(mut self, c: &Config, zone: &str) -> Result<Candidate> {
        self.validate_zones(c)?;
        if !self.zones().any(|z| z == zone) {
            return Err("VM outside the allocated zones".into());
        }
        if !self.fallback_zones.is_empty() {
            if self.body["locationPolicy"]
                != location_policy(&self.candidate.zone, &self.fallback_zones)
            {
                return Err("inconsistent stored location policy".into());
            }
            self.candidate.zone = zone.to_owned();
            self.candidate.charges.retain(|key, _| {
                key.strip_prefix("iops/")
                    .or_else(|| key.strip_prefix("throughput/"))
                    .is_none_or(|z| z == zone)
            });
        }
        Ok(self.candidate)
    }

    pub(super) fn validate_zones(&self, c: &Config) -> Result<()> {
        if self.fallback_zones.is_empty() {
            return Ok(());
        }
        if !c.is_mock_pool()
            || self.count != 1
            || !self.zones().eq(c.machines.iter().map(|m| m.zone.as_str()))
        {
            return Err("unapproved alternative zones".into());
        }
        for m in &c.machines {
            let charge = |key: &str| {
                self.candidate
                    .charges
                    .get(&format!("{key}/{}", m.zone))
                    .copied()
            };
            if m.machine != self.candidate.machine
                || m.cost != self.candidate.cost
                || charge("iops") != Some(3000 + c.storage.iops)
                || charge("throughput") != Some(140 + c.storage.throughput_mibps)
            {
                return Err("unreserved alternative zone".into());
            }
        }
        Ok(())
    }
}
