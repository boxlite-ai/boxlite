//! Display resource usage statistics for a box.

use crate::cli::GlobalFlags;
use crate::formatter::{self, OutputFormat};
use boxlite::BoxMetrics;
use clap::Args;
use serde::Serialize;
use std::io::Write;
use tabled::Tabled;

#[derive(Args, Debug)]
pub struct StatsArgs {
    /// Box ID or name
    #[arg(index = 1, value_name = "BOX")]
    pub target: String,

    /// Output format (table, json, yaml)
    #[arg(long, default_value = "table")]
    pub format: String,

    /// Stream stats in real-time
    #[arg(short = 's', long = "stream")]
    pub stream: bool,
}

#[derive(Tabled, Serialize)]
struct StatsPresenter {
    #[tabled(rename = "METRIC")]
    #[serde(rename = "Metric")]
    metric: String,

    #[tabled(rename = "VALUE")]
    #[serde(rename = "Value")]
    value: String,
}

const SINGLE_SHOT_CPU_WINDOW: std::time::Duration = std::time::Duration::from_millis(250);

pub async fn execute(args: StatsArgs, global: &GlobalFlags) -> anyhow::Result<()> {
    let rt = global.create_runtime()?;
    let litebox = rt
        .get(&args.target)
        .await?
        .ok_or_else(|| anyhow::anyhow!("No such box: {}", args.target))?;

    let format = OutputFormat::from_str(&args.format)?;

    if args.stream {
        loop {
            // Clear screen and move cursor to top-left
            print!("\x1B[2J\x1B[1;1H");
            std::io::stdout().flush()?;

            let metrics = litebox.metrics().await?;
            let presenters = format_metrics(metrics);

            formatter::print_output(
                &mut std::io::stdout().lock(),
                &presenters,
                format,
                |writer, data| {
                    let table = formatter::create_table(data).to_string();
                    writeln!(writer, "{}", table)?;
                    Ok(())
                },
            )?;

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    break;
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            }
        }
    } else {
        let first = litebox.metrics().await?;
        let metrics = if first.cpu_percent.is_none() {
            tokio::time::sleep(SINGLE_SHOT_CPU_WINDOW).await;
            litebox.metrics().await?
        } else {
            first
        };
        let presenters = format_metrics(metrics);
        formatter::print_output(
            &mut std::io::stdout().lock(),
            &presenters,
            format,
            |writer, data| {
                let table = formatter::create_table(data).to_string();
                writeln!(writer, "{}", table)?;
                Ok(())
            },
        )?;
    }

    Ok(())
}

fn format_metrics(metrics: BoxMetrics) -> Vec<StatsPresenter> {
    vec![
        StatsPresenter {
            metric: "CPU".to_string(),
            value: format_percent(metrics.cpu_percent),
        },
        StatsPresenter {
            metric: "Memory".to_string(),
            value: format_usage_pair(metrics.memory_bytes, metrics.memory_total_bytes),
        },
        StatsPresenter {
            metric: "Disk".to_string(),
            value: format_usage_pair(metrics.disk_used_bytes, metrics.disk_total_bytes),
        },
        StatsPresenter {
            metric: "Commands".to_string(),
            value: metrics.commands_executed_total.to_string(),
        },
        StatsPresenter {
            metric: "Errors".to_string(),
            value: metrics.exec_errors_total.to_string(),
        },
        StatsPresenter {
            metric: "Boot Time".to_string(),
            value: format_duration_ms(metrics.guest_boot_duration_ms),
        },
        StatsPresenter {
            metric: "Net RX".to_string(),
            value: format_bytes(metrics.network_bytes_sent),
        },
        StatsPresenter {
            metric: "Net TX".to_string(),
            value: format_bytes(metrics.network_bytes_received),
        },
        StatsPresenter {
            metric: "TCP Connections".to_string(),
            value: format_optional_u64(metrics.network_tcp_connections),
        },
        StatsPresenter {
            metric: "TCP Errors".to_string(),
            value: format_optional_u64(metrics.network_tcp_errors),
        },
    ]
}

/// Format optional percent value.
fn format_percent(value: Option<f32>) -> String {
    match value {
        Some(p) => format!("{:.1}%", p),
        None => "N/A".to_string(),
    }
}

fn format_bytes(value: Option<u64>) -> String {
    match value {
        Some(bytes) => {
            const KB: u64 = 1024;
            const MB: u64 = KB * 1024;
            const GB: u64 = MB * 1024;

            if bytes < KB {
                format!("{} B", bytes)
            } else if bytes < MB {
                format!("{:.1} KiB", bytes as f64 / KB as f64)
            } else if bytes < GB {
                format!("{:.1} MiB", bytes as f64 / MB as f64)
            } else {
                format!("{:.1} GiB", bytes as f64 / GB as f64)
            }
        }
        None => "N/A".to_string(),
    }
}

fn format_duration_ms(value: Option<u128>) -> String {
    match value {
        Some(ms) => format!("{} ms", ms),
        None => "N/A".to_string(),
    }
}

fn format_usage_pair(used: Option<u64>, total: Option<u64>) -> String {
    match (used, total) {
        (Some(u), Some(t)) => format!("{} / {}", format_bytes(Some(u)), format_bytes(Some(t))),
        (Some(u), None) => format_bytes(Some(u)),
        (None, _) => "N/A".to_string(),
    }
}

fn format_optional_u64(value: Option<u64>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "N/A".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_percent() {
        assert_eq!(format_percent(Some(12.5)), "12.5%".to_string());
        assert_eq!(format_percent(None), "N/A".to_string());
        assert_eq!(format_percent(Some(0.0)), "0.0%".to_string());
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(Some(1024)), "1.0 KiB".to_string());
        assert_eq!(format_bytes(Some(1024 * 1024)), "1.0 MiB".to_string());
        assert_eq!(
            format_bytes(Some(1024 * 1024 * 1024)),
            "1.0 GiB".to_string()
        );
        assert_eq!(format_bytes(None), "N/A".to_string());
    }

    #[test]
    fn test_format_duration_ms() {
        assert_eq!(format_duration_ms(Some(450)), "450 ms".to_string());
        assert_eq!(format_duration_ms(None), "N/A".to_string());
    }

    #[test]
    fn test_format_optional_u64() {
        assert_eq!(format_optional_u64(Some(42)), "42".to_string());
        assert_eq!(format_optional_u64(None), "N/A".to_string());
    }

    #[test]
    fn test_format_usage_pair() {
        assert_eq!(
            format_usage_pair(Some(1024 * 1024), Some(1024 * 1024 * 1024)),
            "1.0 MiB / 1.0 GiB"
        );
        assert_eq!(format_usage_pair(Some(0), Some(1024)), "0 B / 1.0 KiB");
        assert_eq!(format_usage_pair(Some(512), None), "512 B");
        assert_eq!(format_usage_pair(None, Some(1024)), "N/A");
        assert_eq!(format_usage_pair(None, None), "N/A");
    }

    #[test]
    fn test_format_metrics_populated_and_missing() {
        let populated = format_metrics(BoxMetrics {
            commands_executed_total: 12,
            exec_errors_total: 2,
            bytes_sent_total: 0,
            bytes_received_total: 0,
            total_create_duration_ms: Some(120),
            guest_boot_duration_ms: Some(45),
            cpu_percent: Some(33.3),
            memory_bytes: Some(2 * 1024 * 1024),
            memory_total_bytes: Some(1024 * 1024 * 1024),
            disk_used_bytes: Some(1024),
            disk_total_bytes: Some(2 * 1024 * 1024),
            network_bytes_sent: Some(2048),
            network_bytes_received: Some(4096),
            network_tcp_connections: Some(7),
            network_tcp_errors: Some(1),
            stage_filesystem_setup_ms: None,
            stage_image_prepare_ms: None,
            stage_guest_rootfs_ms: None,
            stage_box_config_ms: None,
            stage_box_spawn_ms: None,
            stage_container_init_ms: None,
        });
        let rows: Vec<(&str, &str)> = populated
            .iter()
            .map(|p| (p.metric.as_str(), p.value.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("CPU", "33.3%"),
                ("Memory", "2.0 MiB / 1.0 GiB"),
                ("Disk", "1.0 KiB / 2.0 MiB"),
                ("Commands", "12"),
                ("Errors", "2"),
                ("Boot Time", "45 ms"),
                ("Net RX", "2.0 KiB"),
                ("Net TX", "4.0 KiB"),
                ("TCP Connections", "7"),
                ("TCP Errors", "1"),
            ]
        );

        let missing = format_metrics(BoxMetrics {
            commands_executed_total: 0,
            exec_errors_total: 0,
            bytes_sent_total: 0,
            bytes_received_total: 0,
            total_create_duration_ms: None,
            guest_boot_duration_ms: None,
            cpu_percent: None,
            memory_bytes: None,
            memory_total_bytes: None,
            disk_used_bytes: None,
            disk_total_bytes: None,
            network_bytes_sent: None,
            network_bytes_received: None,
            network_tcp_connections: None,
            network_tcp_errors: None,
            stage_filesystem_setup_ms: None,
            stage_image_prepare_ms: None,
            stage_guest_rootfs_ms: None,
            stage_box_config_ms: None,
            stage_box_spawn_ms: None,
            stage_container_init_ms: None,
        });
        assert_eq!(missing[0].value, "N/A");
        assert_eq!(missing[1].value, "N/A");
        assert_eq!(missing[2].value, "N/A");
        assert_eq!(missing[5].value, "N/A");
        assert_eq!(missing[6].value, "N/A");
        assert_eq!(missing[7].value, "N/A");
        assert_eq!(missing[8].value, "N/A");
        assert_eq!(missing[9].value, "N/A");
    }
}
