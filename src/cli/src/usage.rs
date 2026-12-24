//! Command paths come from clap, after alias resolution. No argument values
//! or credentials cross the usage boundary.
use crate::cli::GlobalFlags;
use boxlite::telemetry::{Sdk, usage::Usage};
use clap::ArgMatches;

pub fn feature(path: &[&str], matches: &ArgMatches) -> Option<String> {
    match path {
        [] | ["completion" | "telemetry", ..] => None,
        ["ssh"] => {
            let ssh = matches.subcommand_matches("ssh")?;
            let mode = [
                ("configure", "configure"),
                ("status", "status"),
                ("enable", "enable"),
                ("disable", "disable"),
                ("tunnel", "tunnel"),
                ("proxy", "proxy"),
                ("install_ssh_config", "install_config"),
            ]
            .into_iter()
            .find(|(flag, _)| ssh.get_flag(flag))
            .map_or("launch", |(_, key)| key);
            Some(format!("cli.ssh.{mode}"))
        }
        ["network", "tunnel"]
            if matches
                .subcommand_matches("network")?
                .subcommand_matches("tunnel")?
                .get_flag("revoke") =>
        {
            Some("cli.network.tunnel_revoke".into())
        }
        _ => Some(format!("cli.{}", path.join("."))),
    }
}

pub fn record(global: &GlobalFlags, key: &str) {
    // Reuse the selected backend without opening a credential store or loading runtime options.
    let profile = global
        .selected_context
        .as_ref()
        .and_then(|selected| selected.profile.as_ref());
    let url = global
        .url
        .as_deref()
        .or_else(|| profile.map(|p| p.url.as_str()))
        .or_else(|| {
            (key.starts_with("cli.app.") || key == "cli.api")
                .then_some(crate::defaults::DEFAULT_REST_URL)
        });
    Usage::new(Sdk::Cli, url).count(&[key]);
}

#[cfg(test)]
mod tests {
    use crate::cli::try_parse_from;

    #[test]
    fn telemetry_command_keys_match_the_clap_tree() {
        use std::collections::BTreeSet;

        fn collect(cmd: &clap::Command, path: &str, keys: &mut BTreeSet<String>) {
            if !cmd.has_subcommands() {
                keys.insert(path.to_owned());
            }
            for child in cmd.get_subcommands() {
                let name = child.get_name();
                if !matches!(name, "completion" | "telemetry" | "help") {
                    collect(child, &format!("{path}.{name}"), keys);
                }
            }
        }

        let mut keys = BTreeSet::new();
        collect(&crate::cli::command(), "cli", &mut keys);
        assert!(keys.remove("cli.ssh"));
        for mode in [
            "launch",
            "status",
            "configure",
            "enable",
            "disable",
            "tunnel",
            "proxy",
            "install_config",
        ] {
            keys.insert(format!("cli.ssh.{mode}"));
        }
        keys.insert("cli.network.tunnel_revoke".into());
        let registry: BTreeSet<_> = include_str!("../../boxlite/src/telemetry/usage/features.tsv")
            .lines()
            .filter(|s| s.starts_with("cli."))
            .map(|s| s.split_once('\t').unwrap().0.to_owned())
            .collect();
        assert_eq!(
            keys.symmetric_difference(&registry).collect::<Vec<_>>(),
            Vec::<&String>::new()
        );
    }

    #[test]
    fn telemetry_command_keys_exclude_targets_and_normalize_modes() {
        for (args, key) in [
            ("list", Some("cli.list")),
            ("ssh private-name --status", Some("cli.ssh.status")),
            ("ssh private-name", Some("cli.ssh.launch")),
            (
                "network tunnel private-name 3000 --revoke",
                Some("cli.network.tunnel_revoke"),
            ),
            ("telemetry status", None),
        ] {
            let parsed =
                try_parse_from(std::iter::once("boxlite").chain(args.split_whitespace())).unwrap();
            assert_eq!(parsed.usage_key.as_deref(), key);
        }
    }
}
