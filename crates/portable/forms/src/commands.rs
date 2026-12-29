//! Inputs of a CLI, from Clap before it copies global arguments into every subcommand.

use std::{collections::BTreeMap, path::Path};

use clap::Command;
use serde_json::json;

pub struct Invocation<'a> {
    pub command: &'a Command,
    pub aliases: Vec<String>,
}

/// Runnable commands, including those whose parents have another spelling.
pub fn runnable(root: &Command) -> BTreeMap<String, Invocation<'_>> {
    fn visit<'a>(
        parent: &'a Command,
        prefixes: &[String],
        commands: &mut BTreeMap<String, Invocation<'a>>,
    ) {
        for command in parent.get_subcommands().filter(|sub| !sub.is_hide_set()) {
            let mut paths = Vec::new();
            for prefix in prefixes {
                let names = std::iter::once(command.get_name()).chain(command.get_all_aliases());
                paths.extend(names.map(|name| format!("{prefix}{name}")));
            }
            if command.has_subcommands() {
                let nested: Vec<_> = paths.iter().map(|path| format!("{path}.")).collect();
                visit(command, &nested, commands);
            }
            if !command.is_subcommand_required_set() {
                let name = paths.remove(0);
                commands.insert(
                    name,
                    Invocation {
                        command,
                        aliases: paths,
                    },
                );
            }
        }
    }

    let mut commands = BTreeMap::new();
    visit(root, &[String::new()], &mut commands);
    commands
}

/// Each spelling and choice separately, so removing one affects only its own entry.
pub fn arguments(command: &Command) -> Vec<String> {
    let mut found = Vec::new();
    for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
        let long = arg
            .get_long()
            .into_iter()
            .chain(arg.get_all_aliases().unwrap_or_default());
        let short = arg
            .get_short()
            .into_iter()
            .chain(arg.get_all_short_aliases().unwrap_or_default());
        let mut names: Vec<_> = long.map(|name| format!("--{name}")).collect();
        names.extend(short.map(|name| format!("-{name}")));
        if arg.is_positional() {
            let names_given = arg.get_value_names().unwrap_or_default();
            let name = names_given
                .first()
                .map_or(arg.get_id().as_str(), |name| name.as_str());
            names.push(format!("<{name}>"));
        }
        for name in names {
            if arg.get_action().takes_values() {
                for choice in arg.get_possible_values() {
                    found.extend(
                        choice
                            .get_name_and_aliases()
                            .map(|value| format!("{name} {value}")),
                    );
                }
            }
            found.push(name);
        }
    }
    found
}

/// A line for each command, so that a difference shows only what changed.
pub fn document(root: &Command, entries: &[String]) -> String {
    let commands = entries.join(",\n");
    let args = json!(arguments(root));
    format!("{{\n\"args\": {args},\n\"commands\": [\n{commands}\n]\n}}\n")
}

/// For binaries whose commands have no bindings to API operations.
pub fn check(file: impl AsRef<Path>, root: &Command) {
    let mut entries = Vec::new();
    for (path, invocation) in runnable(root) {
        let args = arguments(invocation.command);
        entries
            .push(json!({"path": path, "aliases": invocation.aliases, "args": args}).to_string());
    }
    crate::check_generated(file, &document(root, &entries));
}

#[cfg(test)]
mod tests {
    use clap::{Arg, builder::PossibleValue};

    use super::*;

    #[test]
    fn accepted_spellings_survive_a_help_edit() {
        let inventory = |help: &'static str| {
            let value = PossibleValue::new("all").alias("everything");
            let arg = Arg::new("scope")
                .long("scope")
                .alias("where")
                .short('s')
                .short_alias('w')
                .help(help)
                .value_parser([value]);
            let command = Command::new("list").alias("ls").arg(arg);
            let parent = Command::new("vm").alias("guest").subcommand_required(true);
            let root = Command::new("cli").subcommand(parent.subcommand(command));
            let commands = runnable(&root);
            let invocation = &commands["vm.list"];
            assert_eq!(invocation.aliases, ["vm.ls", "guest.list", "guest.ls"]);
            arguments(invocation.command)
        };
        let names = inventory("first");
        assert_eq!(names, inventory("second"));
        for flag in ["--scope", "--where", "-s", "-w"] {
            for suffix in ["", " all", " everything"] {
                assert!(names.contains(&format!("{flag}{suffix}")));
            }
        }
    }
}
