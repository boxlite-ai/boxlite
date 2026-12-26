use boxlite::ResizeOptions;
use clap::Args;

use crate::cli::GlobalFlags;
use crate::formatter::{self, OutputFormat};

/// Resize CPU, memory, and/or root disk of a box (or query current resources).
#[derive(Args, Debug)]
pub struct ResizeArgs {
    /// Box ID or name
    #[arg(value_name = "BOX")]
    pub box_id: String,

    /// Target CPU cores (fractional values allowed on Linux with jailer)
    #[arg(long)]
    pub cpus: Option<f64>,

    /// Target memory in MiB
    #[arg(long = "memory", alias = "memory-mib")]
    pub memory_mib: Option<u32>,

    /// Target root disk size in GiB (growth only, 1–1024)
    #[arg(long = "disk-size", alias = "disk-size-gb")]
    pub disk_size_gb: Option<u64>,

    /// Output format
    #[arg(long, value_enum, default_value = "table")]
    pub format: OutputFormat,
}

pub async fn execute(args: ResizeArgs, global: &GlobalFlags) -> anyhow::Result<()> {
    let rt = global.create_runtime()?;
    let litebox = rt
        .get(&args.box_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("No such box: {}", args.box_id))?;

    let options = ResizeOptions {
        cpus: args.cpus,
        memory_mib: args.memory_mib,
        disk_size_gb: args.disk_size_gb,
    };

    let res = litebox.resize(options).await?;

    #[derive(serde::Serialize)]
    struct ResizeOutput {
        disk_size_gb: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        cpus: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        memory_mib: Option<u32>,
    }

    let output = ResizeOutput {
        disk_size_gb: res.disk_size_gb,
        cpus: res.cpus.map(|c| c.cores()),
        memory_mib: res.memory_mib,
    };

    match args.format {
        OutputFormat::Json => println!("{}", formatter::format_json(&output)?),
        OutputFormat::Yaml => println!("{}", formatter::format_yaml(&output)?),
        OutputFormat::Table => {
            let cpus = output
                .cpus
                .map(|c| format!("{c}"))
                .unwrap_or_else(|| "-".into());
            let mem = output
                .memory_mib
                .map(|m| format!("{m} MiB"))
                .unwrap_or_else(|| "-".into());
            println!(
                "CPUS: {cpus}  MEMORY: {mem}  DISK: {} GiB",
                output.disk_size_gb
            );
        }
    }
    Ok(())
}
