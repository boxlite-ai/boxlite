//! Submit synthetic workload and fault transitions only to the test API.
mod client;

use client::{Api, Result};
use serde_json::json;

const USAGE: &str = "mock-workload status | load ID CPU% MEM% DISK% | queue COUNT | \
    fault ID none|offline|no_ack|reserved|isolated|pending";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let (action, payload) = match args.as_slice() {
        [cmd] if cmd == "status" => ("status", json!({})),
        [cmd, id, cpu, memory, disk] if cmd == "load" => {
            let usage = json!({
                "id": id,
                "cpu": cpu.parse::<u8>()?,
                "memory": memory.parse::<u8>()?,
                "disk": disk.parse::<u8>()?,
            });
            ("load", usage)
        }
        [cmd, count] if cmd == "queue" => ("queue", json!({"count": count.parse::<u16>()?})),
        [cmd, id, fault] if cmd == "fault" => ("fault", json!({"id": id, "fault": fault})),
        _ => return Err(USAGE.into()),
    };
    println!("{}", Api::new()?.post(action, &payload).await?);
    Ok(())
}
