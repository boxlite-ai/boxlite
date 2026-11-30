//! Shell completion for the command tree published with the App engine.

use std::io;

#[derive(serde::Deserialize)]
struct AppCommand<'a> {
    name: &'a str,
    about: String,
    aliases: Vec<&'a str>,
    options: Vec<AppOption<'a>>,
    commands: Vec<AppCommand<'a>>,
}

#[derive(serde::Deserialize)]
struct AppOption<'a> {
    long: &'a str,
    short: Option<char>,
    value: bool,
    help: String,
}

impl AppCommand<'static> {
    fn into_clap(self, app_root: bool) -> clap::Command {
        let options = self.options.into_iter().map(|o| {
            let action = if o.value {
                clap::ArgAction::Set
            } else {
                clap::ArgAction::SetTrue
            };
            clap::Arg::new(o.long)
                .long(o.long)
                .short(o.short)
                .help(o.help)
                .action(action)
                .global(app_root && o.long != "version")
        });
        clap::Command::new(self.name)
            .about(self.about)
            .visible_aliases(self.aliases)
            .args(options)
            .subcommands(self.commands.into_iter().map(|cmd| cmd.into_clap(false)))
    }
}

/// Complete the public Commander tree without invoking Node from the shell.
pub(super) fn command(native: clap::Command) -> clap::Command {
    let app: AppCommand<'static> =
        serde_json::from_str(include_str!("../../assets/app-completion.json"))
            .expect("generated Cloud App command definitions");
    app.into_clap(true).args(
        native
            .get_arguments()
            .filter(|a| a.get_id() != "args")
            .cloned()
            .map(|a| a.global(false)),
    )
}

// clap_complete's Fish generator stops at two subcommands. App groups such
// as "db migration new" need the full path, including option values before it.
pub(super) fn write_fish(
    app: &clap::Command,
    name: &str,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    let root = format!("__fish_{}", name.replace('-', "_"));
    let helper = format!("{root}_app_path");
    let options = app
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .filter_map(|arg| {
            Some(format!(
                "{}{}",
                arg.get_long()?,
                if arg.get_action().takes_values() {
                    "="
                } else {
                    ""
                }
            ))
        })
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(
        out,
        "function {helper}
    set -l kind $argv[1]
    set -l path $argv[2..-1]
    set -l words (commandline -opc)
    set -e words[1]
    for part in $path
        argparse -s ({root}_global_optspecs) {options} -- $words 2>/dev/null; or return 1
        test \"$argv[1]\" = \"$part\"; or return 1
        set words $argv[2..-1]
    end
    if test $kind = group
        argparse -s ({root}_global_optspecs) {options} -- $words 2>/dev/null; or return 1
        test (count $argv) -eq 0; or return 1
    end
    return 0
end"
    )?;
    fish_commands(app, name, &helper, "app", out)
}

fn fish_commands(
    cmd: &clap::Command,
    name: &str,
    helper: &str,
    path: &str,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    let kind = if cmd.has_subcommands() {
        "group"
    } else {
        "leaf"
    };
    let rule = format!("complete -c {name} -n '{helper} {kind} {path}'");
    for arg in cmd.get_arguments() {
        if let Some(long) = arg.get_long() {
            write!(out, "{rule} -l {long}")?;
            if let Some(short) = arg.get_short() {
                write!(out, " -s {short}")?;
            }
            writeln!(
                out,
                "{}",
                if arg.get_action().takes_values() {
                    " -r"
                } else {
                    ""
                }
            )?;
        }
    }
    for child in cmd.get_subcommands().filter(|c| c.get_name() != "help") {
        for alias in child.get_name_and_visible_aliases() {
            writeln!(out, "{rule} -f -a {alias}")?;
            fish_commands(child, name, helper, &format!("{path} {alias}"), out)?;
        }
    }
    Ok(())
}
