use anyhow::{Result, anyhow};
use boxlite::runtime::options::{InboundNetworkConfig, NetworkMode, OutboundNetworkConfig};
use clap::Args;

use crate::cli::GlobalFlags;

#[derive(Args, Debug)]
pub struct InboundArgs {
    /// Box ID or name.
    #[arg(value_name = "BOX")]
    pub target: String,
    /// Access mode: enabled or disabled.
    #[arg(value_name = "MODE", value_parser = ["enabled", "disabled"])]
    pub mode: String,
}

#[derive(Args, Debug)]
pub struct OutboundArgs {
    #[command(flatten)]
    pub access: InboundArgs,
    /// Allow a host, wildcard, IP or CIDR with optional port (repeatable).
    #[arg(long, value_name = "RULE")]
    pub allow_net: Vec<String>,
    /// Replace all denied destinations (repeatable). Hostname denials also
    /// block UDP and unnamed TCP on the matching ports.
    #[arg(long, value_name = "RULE")]
    pub deny_net: Vec<String>,
    /// Explicitly remove all denials.
    #[arg(long, conflicts_with = "deny_net")]
    pub clear_deny_net: bool,
    /// Replace UDP routing on a proxy-bound Cloud Box. Omit to keep it.
    #[arg(long, value_name = "proxy|blocked")]
    pub udp: Option<boxlite::OutboundUdpMode>,
}

impl OutboundArgs {
    fn config(&self) -> Result<OutboundNetworkConfig> {
        let config = OutboundNetworkConfig {
            deny_net: (self.clear_deny_net || !self.deny_net.is_empty())
                .then(|| self.deny_net.clone()),
            mode: self.access.mode.parse::<NetworkMode>()?,
            allow_net: self.allow_net.clone(),
        };
        config.validate()?;
        Ok(config)
    }
}

pub async fn set_inbound(args: InboundArgs, global: &GlobalFlags) -> Result<()> {
    let config = InboundNetworkConfig {
        mode: args.mode.parse()?,
        allow_net: Vec::new(),
    };
    let runtime = global.create_runtime()?;
    let handle = runtime
        .get(&args.target)
        .await?
        .ok_or_else(|| anyhow!("No such box: {}", args.target))?;
    handle.network().update_inbound(config).await?;
    Ok(())
}

pub async fn set_outbound(args: OutboundArgs, global: &GlobalFlags) -> Result<()> {
    let config = args.config()?;
    let runtime = global.create_runtime()?;
    let handle = runtime
        .get(&args.access.target)
        .await?
        .ok_or_else(|| anyhow!("No such box: {}", args.access.target))?;
    match args.udp {
        Some(udp) => {
            handle
                .network()
                .update_outbound_with_udp(config, udp)
                .await?
        }
        None => handle.network().update_outbound(config).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::cli::{Cli, Commands};
    use crate::commands::network::NetworkCommand;
    use clap::Parser;

    #[test]
    fn network_policy_requires_box_mode_and_direction_specific_flags() {
        for args in [
            vec!["boxlite", "network", "inbound"],
            vec!["boxlite", "network", "inbound", "box"],
            vec!["boxlite", "network", "outbound", "box"],
            vec!["boxlite", "network", "outbound", "box", "on"],
            vec![
                "boxlite",
                "network",
                "inbound",
                "box",
                "enabled",
                "--allow-net",
                "example.com",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn network_policy_replaces_allowlist_and_rejects_conflicts() {
        let parse = |tail: &[&str]| {
            let mut args = vec!["boxlite", "network", "outbound", "box"];
            args.extend_from_slice(tail);
            let cli = Cli::try_parse_from(args).unwrap();
            let Commands::Network(args) = cli.command else {
                panic!("network command")
            };
            let NetworkCommand::Outbound(args) = args.command else {
                panic!("outbound")
            };
            args.config()
        };
        let config = parse(&[
            "enabled",
            "--allow-net",
            "*.example.com",
            "--allow-net",
            "10.0.0.0/8",
        ])
        .unwrap();
        assert_eq!(config.allow_net, ["*.example.com", "10.0.0.0/8"]);
        assert_eq!(
            serde_json::to_value(parse(&["enabled"]).unwrap()).unwrap(),
            serde_json::json!({"mode": "enabled", "allow_net": []})
        );
        let cleared = parse(&["enabled", "--clear-deny-net"]).unwrap();
        assert_eq!(cleared.deny_net, Some(vec![]));
        let blocked = parse(&[
            "enabled",
            "--deny-net",
            "example.org:443",
            "--deny-net",
            "[2001:db8::1]:53",
        ])
        .unwrap();
        assert_eq!(
            blocked.deny_net.unwrap(),
            ["example.org:443", "[2001:db8::1]:53"]
        );
        assert!(
            Cli::try_parse_from([
                "boxlite",
                "network",
                "outbound",
                "box",
                "enabled",
                "--clear-deny-net",
                "--deny-net",
                "example.org"
            ])
            .is_err()
        );
        let disabled = parse(&["disabled"]).unwrap();
        assert_eq!(
            serde_json::to_value(disabled).unwrap(),
            serde_json::json!({"mode": "disabled", "allow_net": []})
        );
        for args in [
            vec!["disabled", "--allow-net", "example.com"],
            // Create rejects an empty rule, so updates do too; omit the flag
            // for the empty list.
            vec!["enabled", "--allow-net", ""],
            vec!["disabled", "--allow-net", ""],
            vec!["enabled", "--allow-net", "", "--allow-net", "example.com"],
            vec!["enabled", "--allow-net", "example.com", "--allow-net", ""],
            vec!["enabled", "--allow-net", "", "--allow-net", ""],
            vec!["enabled", "--allow-net", "a.com,b.com"],
            vec!["enabled", "--allow-net", "10.0.0.0/33"],
        ] {
            assert!(parse(&args).is_err());
        }
    }
}
