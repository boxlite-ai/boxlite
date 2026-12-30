//! Single-step GCE delivery. The caller holds the release lock, persists each
//! Batch before submit and accounts for the whole run, including unknown VMs.
//! Keep CONFIG in the same private directory for the entire run. Never retry a
//! submission after an error. Reconcile by the original request ID instead.
//!
//! ultra_probe CONFIG capacity | inventory | verify TAG SHA256
//! ultra_probe CONFIG prepare TAG SHA256 PLAN_ID REQUEST_UUID [ZONE]
//! ultra_probe CONFIG submit BATCH | reconcile BATCH [RECEIPT] | label BATCH VM_ID
//! Supply CP_ULTRA_ACCESS_TOKEN and, for writes, CP_ULTRA_WRITE_REQUEST_ID.
//! Inputs and outputs are the adapter's JSON types. There is no delete command.

use cp_autoscaler::{
    Result,
    gcp::{Batch, Budget, Cloud, Config, Receipt, Vm},
};
use cp_contracts::config::ULTRA_MOCK_MAX_INSTANCES;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

fn read<T: DeserializeOwned>(path: &str) -> Result<T> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

fn emit(value: impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(&value)?);
    Ok(())
}

fn check_config(c: &Config, native: bool) -> Result<()> {
    c.validate()?;
    let Some(m) = c.machines.first() else {
        return Err("expected one qualified shape".into());
    };
    let d = &c.storage;
    if c.environment != "ultra"
        || native == c.bucket.starts_with("ultra-mock-")
        || c.region != "us-east5"
        || c.machines.iter().any(|v| {
            !matches!(v.zone.as_str(), "us-east5-a" | "us-east5-b" | "us-east5-c")
                || v.machine != m.machine
                || v.cost != m.cost
                || v.capabilities != m.capabilities
        })
        || !native && c.machines.len() == 1 && m.zone != "us-east5-a"
        || m.machine != "n4-standard-32"
        || (d.boot_gib, d.data_gib, d.iops, d.throughput_mibps) != (100, 640, 3600, 290)
        || !native && c.hourly_budget_micros > 15_000_000
        || native && m.cost > 15_000_000 / 4
        || m.cost > c.hourly_budget_micros
        || c.safety.get("ip").copied().unwrap_or_default() < 4
        || c.safety.get("vm").copied().unwrap_or_default() < 2
    {
        return Err("outside the approved ultra delivery scope".into());
    }
    Ok(())
}

fn request(id: &str) -> Result<Uuid> {
    let uuid = Uuid::parse_str(id)?;
    if uuid.is_nil() || uuid.to_string() != id {
        return Err("expected a canonical nonzero request UUID".into());
    }
    Ok(uuid)
}

fn authorize(batch: &Batch) -> Result<()> {
    if env::var("CP_ULTRA_WRITE_REQUEST_ID").as_deref() != Ok(batch.request_id.as_str()) {
        return Err("write authorization does not match request".into());
    }
    Ok(())
}

fn load_batch(path: &str, config: &Config) -> Result<Batch> {
    let b: Batch = read(path)?;
    request(&b.request_id)?;
    let native = !config.bucket.starts_with("ultra-mock-");
    if b.count != 1
        || !config.machines.iter().any(|m| m.zone == b.candidate.zone)
        || !native && b.candidate.zone != config.machines[0].zone
        || native && (!b.fallback_zones.is_empty() || request(&b.plan_id).is_err())
        || b.candidate.machine != config.machines[0].machine
        || b.config_version != config.config_version
    {
        return Err("batch outside this delivery scope".into());
    }
    Ok(b)
}

fn now_ms() -> Result<u64> {
    Ok(chrono::Utc::now().timestamp_millis().try_into()?)
}

async fn capacity(cloud: &Cloud, inventory: &[Vm]) -> Result<Budget> {
    let mut budget = cloud.capacity(now_ms()?).await?;
    if budget.candidates.is_empty() {
        return Err("no qualified machine".into());
    }
    for vm in inventory {
        let candidate = budget
            .candidates
            .iter()
            .find(|v| v.zone == vm.zone && v.machine == vm.machine)
            .cloned()
            .ok_or("unexpected machine in delivery pool")?;
        budget.deduct_lag(vm, &candidate);
        let left = budget.remaining.get_mut("cost").ok_or("missing budget")?;
        *left = left.saturating_sub(candidate.cost);
    }
    Ok(budget)
}

async fn prepare(
    cloud: &Cloud,
    tag: &str,
    sha: &str,
    plan: &str,
    id: &str,
    zone: Option<&str>,
) -> Result<Batch> {
    request(id)?;
    let inventory = cloud.inventory().await?;
    if inventory.len() >= ULTRA_MOCK_MAX_INSTANCES as usize
        || inventory
            .iter()
            .any(|vm| vm.plan_id == plan || vm.status != "RUNNING" || !vm.labeled())
    {
        return Err("pool full, plan reused or earlier delivery unresolved".into());
    }
    let release = cloud.prepare(tag, sha).await?;
    let budget = capacity(cloud, &inventory).await?;
    if budget.refresh_due(now_ms()?, true, false) {
        return Err("no confirmed headroom for another machine".into());
    }
    if let Some(zone) = zone {
        request(plan)?;
        return release.delegated_batch(plan, id, &budget, zone);
    }
    release.rehearsal_batch(plan, id, &budget)
}

fn marker(dir: &Path, batch: &Batch) -> Result<PathBuf> {
    Ok(dir.join(format!(".{}.submitted", request(&batch.request_id)?)))
}

fn fingerprint(batch: &Batch) -> Result<Vec<u8>> {
    Ok(Sha256::digest(serde_json::to_vec(batch)?).to_vec())
}

// Even if the response or stdout is lost, a second process cannot submit this
// request from the same run directory. A torn marker also blocks another POST.
fn mark(dir: &Path, path: &Path, digest: &[u8]) -> Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(digest)?;
    file.sync_all()?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

// Check again after the adapter has finished all blocking cloud lookups.
fn fence(b: &Batch, action: &str, native: bool) -> Result<()> {
    authorize(b)?;
    if env::var_os("CP_ULTRA_FENCE").is_none() {
        return if native {
            Err("native delivery requires controller authorization".into())
        } else {
            Ok(())
        };
    }
    use std::io;
    if native && action == "submit" {
        // The witness persists the adapter's exact marker before granting POST.
        let digest = Sha256::digest(serde_json::to_vec(b)?);
        println!("ready {} {digest:x}", b.request_id);
    } else {
        println!("ready {}", b.request_id);
    }
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line != format!("{action} {}\n", b.request_id) {
        return Err("missing final delivery authorization".into());
    }
    Ok(())
}

async fn submit(cloud: &Cloud, dir: &Path, b: &Batch, native: bool) -> Result<()> {
    authorize(b)?;
    let path = marker(dir, b)?;
    if path.try_exists()? {
        return Err("request already marked, reconcile only".into());
    }
    let expected = prepare(
        cloud,
        &b.tag,
        &b.manifest_sha256,
        &b.plan_id,
        &b.request_id,
        native.then_some(b.candidate.zone.as_str()),
    )
    .await?;
    if expected != *b {
        return Err("batch differs from freshly verified release".into());
    }
    let inventory = cloud.inventory().await?;
    let report = cloud.reconcile(b, None, &inventory).await?;
    if inventory.len() >= ULTRA_MOCK_MAX_INSTANCES as usize
        || report.receipt.is_some()
        || !report.delivered.is_empty()
    {
        return Err("existing operation or machine, reconcile only".into());
    }
    fence(b, "submit", native)?;
    mark(dir, &path, &fingerprint(b)?)?;
    emit(cloud.submit(b).await?)
}

async fn label(cloud: &Cloud, dir: &Path, b: &Batch, id: &str, native: bool) -> Result<()> {
    authorize(b)?;
    if fs::read(marker(dir, b)?)? != fingerprint(b)? {
        return Err("no matching submission in this run".into());
    }
    let report = cloud.reconcile(b, None, &cloud.inventory().await?).await?;
    let [vm] = report.delivered.as_slice() else {
        return Err("expected one delivery".into());
    };
    if report.receipt.is_none()
        || vm.id != id
        || vm.status != "RUNNING"
        || native && (!report.confirmed_insert(vm) || vm.zone != b.candidate.zone)
    {
        return Err("unconfirmed operation, identity or VM status".into());
    }
    cloud
        .label_guarded(vm, || fence(b, "label", native))
        .await?;
    let updated = cloud
        .inventory()
        .await?
        .into_iter()
        .find(|x| x.id == vm.id && x.name == vm.name && x.plan_id == vm.plan_id && x.labeled())
        .ok_or("host label not confirmed")?;
    emit(updated)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [path, cmd, params @ ..] = args.as_slice() else {
        return Err("expected CONFIG COMMAND [arguments]".into());
    };
    let config: Config = read(path)?;
    let native = match env::var_os("CP_ULTRA_NATIVE_DELIVERY") {
        None => false,
        Some(v) if v == "mac" => true,
        _ => return Err("unrecognized delivery mode".into()),
    };
    check_config(&config, native)?;
    let dir = Path::new(path).canonicalize()?;
    let dir = dir.parent().ok_or("missing run directory")?;
    let token = env::var("CP_ULTRA_ACCESS_TOKEN").map_err(|_| "missing short-lived token")?;
    if token.is_empty() || token.bytes().any(|c| !c.is_ascii_graphic()) {
        return Err("invalid short-lived token".into());
    }
    let cloud =
        Cloud::new(config.clone(), Arc::new(move || Ok(token.clone())))?.with_read_retries();
    match (cmd.as_str(), params) {
        ("capacity", []) => emit(capacity(&cloud, &cloud.inventory().await?).await?),
        ("inventory", []) => emit(cloud.inventory().await?),
        ("verify", [tag, sha]) => {
            let release = cloud.prepare(tag, sha).await?;
            emit(json!({"binary_digest": release.binary_digest()}))
        }
        ("prepare", [tag, sha, plan, id]) if !native => {
            emit(prepare(&cloud, tag, sha, plan, id, None).await?)
        }
        ("prepare", [tag, sha, plan, id, zone]) if native => {
            emit(prepare(&cloud, tag, sha, plan, id, Some(zone)).await?)
        }
        ("submit", [batch]) => submit(&cloud, dir, &load_batch(batch, &config)?, native).await,
        ("reconcile", [batch, rest @ ..]) if rest.len() <= 1 => {
            let b = load_batch(batch, &config)?;
            let saved = rest.first().map(|s| read::<Receipt>(s)).transpose()?;
            if saved.as_ref().is_some_and(|r| {
                r.operation_id.is_empty()
                    || !r
                        .operation_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }) {
                return Err("invalid operation ID".into());
            }
            let inventory = cloud.inventory().await?;
            let report = cloud.reconcile(&b, saved.as_ref(), &inventory).await?;
            if native
                && report
                    .delivered
                    .iter()
                    .any(|vm| !report.confirmed_insert(vm))
            {
                return Err("insert not confirmed by GCE".into());
            }
            emit(report)
        }
        ("label", [batch, id]) => {
            label(&cloud, dir, &load_batch(batch, &config)?, id, native).await
        }
        _ => Err("invalid command or argument count".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rehearsal() -> Config {
        let mut c: Config = serde_json::from_str(
            &include_str!("../tests/fixtures/gcp.json")
                .replace("next-dev-v1", "ultra-runner-v1")
                .replace("next-dev", "ultra")
                .replace("dev", "ultra")
                .replace("example-next", "example-ultra")
                .replace("example-releases", "ultra-mock-releases"),
        )
        .unwrap();
        c.hourly_budget_micros = 15_000_000;
        c.machines = vec![c.machines.remove(1)];
        c
    }

    #[test]
    fn not_a_general_launch_tool() {
        let c = rehearsal();
        check_config(&c, false).unwrap();
        let mut bad = c.clone();
        bad.bucket = "ultra-releases".into();
        assert!(check_config(&bad, false).is_err());
        let mut bad = c.clone();
        bad.machines[0].zone = "us-east5-b".into();
        assert!(check_config(&bad, false).is_err());
        let mut bad = c.clone();
        bad.storage.data_gib += 1;
        assert!(check_config(&bad, false).is_err());
        let mut bad = c.clone();
        bad.hourly_budget_micros += 1;
        assert!(check_config(&bad, false).is_err());
        let mut bad = c;
        bad.safety.clear();
        assert!(check_config(&bad, false).is_err());
    }

    #[test]
    fn native_delivery_requires_an_explicit_channel_and_approved_shape() {
        let mut c = rehearsal();
        assert!(check_config(&c, true).is_err());
        c.bucket = "ultra-releases".into();
        c.hourly_budget_micros = 400_000_000;
        check_config(&c, true).unwrap();
        assert!(check_config(&c, false).is_err());
        c.machines[0].zone = "us-east5-b".into();
        check_config(&c, true).unwrap();
        c.machines[0].cost = 3_750_001;
        assert!(check_config(&c, true).is_err());
        c.machines[0].cost = 1_720_000;
        c.storage.boot_gib = 101;
        assert!(check_config(&c, true).is_err());
    }

    #[test]
    fn one_marker_even_after_a_lost_response() -> Result<()> {
        let id = Uuid::new_v4().to_string();
        assert!(request(&id).is_ok());
        assert!(request(&id.replace('-', "")).is_err());
        assert!(request(&Uuid::nil().to_string()).is_err());
        let dir = env::temp_dir().join(format!("ultra-{id}"));
        fs::create_dir(&dir)?;
        let file = dir.join(format!(".{id}.submitted"));
        mark(&dir, &file, b"first")?;
        assert!(mark(&dir, &file, b"again").is_err());
        assert_eq!(fs::read(&file)?, b"first");
        fs::remove_file(file)?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
