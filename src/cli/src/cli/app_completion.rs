//! Fish completions for nested hosted App commands.

use std::io;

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
