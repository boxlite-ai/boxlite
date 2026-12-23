//! A mock process reports its own bytes and applies admission changes on heartbeat.
mod client;

use client::{Api, Result};
use cp_contracts::types::Resources;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

fn size(name: &str, default: u64) -> Result<u64> {
    match env::var(name) {
        Ok(s) => Ok(s.parse()?),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(e.into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut file = if cfg!(target_os = "linux") {
        File::open("/proc/self/exe")?
    } else {
        File::open(env::current_exe()?)?
    };
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let digest = format!("sha256:{:x}", hasher.finalize());
    if env::args().nth(1).as_deref() == Some("--digest") {
        println!("{digest}");
        return Ok(());
    }
    let api = Api::new()?;
    let physical = Resources {
        cpu_milli: size("CP_MOCK_CPU_MILLI", 8000)?,
        memory_mib: size("CP_MOCK_MEM_MIB", 4096)?,
        disk_bytes: size("CP_MOCK_DISK_GIB", 100)?
            .checked_mul(1 << 30)
            .ok_or("disk too large")?,
    };
    let epoch = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros())?;
    let mut beat = json!({
        "id":env::var("CP_MOCK_ID")?, "name":env::var("CP_MOCK_NAME")?,
        "zone":env::var("CP_MOCK_ZONE")?, "disk":env::var("CP_MOCK_DISK")?,
        "epoch":epoch, "process":Uuid::new_v4().to_string(), "binary":digest,
        "version":option_env!("CP_MOCK_VERSION").unwrap_or("mock-v1"),
        "physical":physical, "applied":0, "accepting":false,
    });
    let mut seq = 0_u64;
    loop {
        seq += 1;
        beat["sequence"] = json!(seq);
        match api.post("heartbeat", &beat).await {
            Ok(reply) => {
                beat["applied"] = json!(reply["revision"].as_u64().ok_or("missing revision")?);
                beat["accepting"] = json!(!reply["stopped"].as_bool().ok_or("missing fence")?);
            }
            Err(e) => eprintln!("heartbeat unavailable: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
