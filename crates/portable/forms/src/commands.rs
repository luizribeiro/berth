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
                let choices = arg.get_possible_values();
                for choice in choices.iter().filter(|choice| !choice.is_hide_set()) {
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

/// Help for the website, including groups that have no runnable command of their own.
pub fn reference(mut root: Command) -> serde_json::Value {
    fn argument(arg: &clap::Arg) -> serde_json::Value {
        let signature = match (arg.get_short(), arg.get_long()) {
            (Some(short), Some(_)) => format!("-{short}, {arg}"),
            _ => arg.to_string(),
        };
        let help = arg.get_long_help().or_else(|| arg.get_help());
        let env = arg.get_env().filter(|_| !arg.is_hide_env_set());
        let values = arg.get_action().takes_values();
        let defaults = if values && !arg.is_hide_default_value_set() {
            arg.get_default_values()
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let choices: Vec<_> = arg
            .get_possible_values()
            .iter()
            .filter(|value| values && !arg.is_hide_possible_values_set() && !value.is_hide_set())
            .map(|value| {
                (
                    value.get_name().to_owned(),
                    value.get_help().map(ToString::to_string),
                )
            })
            .collect();
        json!({
            "heading": arg.get_help_heading().unwrap_or(if arg.is_positional() {"Arguments"} else {"Options"}),
            "signature": signature,
            "help": help.map(ToString::to_string),
            "env": env.map(|s| s.to_string_lossy()),
            "defaults": defaults,
            "choices": choices,
            "aliases": arg.get_visible_aliases().unwrap_or_default(),
        })
    }

    fn visit(cmd: &mut Command, root: bool) -> serde_json::Value {
        let mut args: Vec<_> = cmd
            .get_arguments()
            .filter(|arg| {
                !arg.is_hide_set() && !arg.is_hide_long_help_set() && (root || !arg.is_global_set())
            })
            .collect();
        args.sort_by_key(|a| {
            (
                a.get_help_heading().is_some(),
                !a.is_positional(),
                a.get_display_order(),
            )
        });
        let args: Vec<_> = args.into_iter().map(argument).collect();
        let children: Vec<_> = cmd
            .get_subcommands_mut()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(|sub| visit(sub, false))
            .collect();
        let usage = cmd.render_usage().to_string();
        json!({
            "name": cmd.get_name(),
            "aliases": cmd.get_visible_aliases().collect::<Vec<_>>(),
            "about": cmd.get_about().map(ToString::to_string),
            "description": cmd.get_long_about().or_else(|| cmd.get_about()).map(ToString::to_string),
            "usage": usage.trim_start_matches("Usage: ").lines().map(str::trim_start).collect::<Vec<_>>().join("\n"),
            "args": args,
            "children": children,
        })
    }

    root.build();
    visit(&mut root, true)
}

#[cfg(test)]
mod tests {
    use clap::{Arg, builder::PossibleValue};

    use super::*;

    #[test]
    fn the_reference_uses_visible_names_and_keeps_the_environment_private() {
        let arg = Arg::new("where")
            .long("where")
            .visible_alias("site")
            .alias("internal")
            .env("HOME")
            .help("First line.\n\nSecond line.");
        let cmd = Command::new("list")
            .arg(arg.short('w'))
            .arg(Arg::new("hidden").long("hidden").hide(true))
            .arg(
                Arg::new("flag")
                    .long("flag")
                    .action(clap::ArgAction::SetTrue),
            )
            .arg(
                Arg::new("mode")
                    .long("mode")
                    .value_parser(["on", "off"])
                    .hide_possible_values(true),
            )
            .visible_alias("ls")
            .alias("private");
        let reference = reference(Command::new("tool").subcommand(cmd));
        let child = &reference["children"][0];
        assert_eq!(child["aliases"], json!(["ls"]));
        let args = child["args"].as_array().unwrap();
        let signatures: Vec<_> = args
            .iter()
            .map(|arg| arg["signature"].as_str().unwrap())
            .collect();
        assert_eq!(
            signatures,
            [
                "-w, --where <where>",
                "--flag",
                "--mode <mode>",
                "-h, --help"
            ]
        );
        assert_eq!(args[1]["defaults"], json!([]));
        assert_eq!(args[2]["choices"], json!([]));
        assert_eq!(reference["children"].as_array().unwrap().len(), 1);
        let arg = &child["args"][0];
        assert_eq!(arg["aliases"], json!(["site"]));
        assert_eq!(arg["env"], "HOME");
        assert_eq!(arg["defaults"], json!([]));
        assert_eq!(arg["help"], "First line.\n\nSecond line.");
    }

    #[test]
    fn accepted_spellings_survive_a_help_edit() {
        let inventory = |help: &'static str| {
            let value = PossibleValue::new("all").alias("everything");
            let hidden = PossibleValue::new("none").alias("nothing").hide(true);
            let arg = Arg::new("scope")
                .long("scope")
                .alias("where")
                .short('s')
                .short_alias('w')
                .help(help)
                .value_parser([value, hidden]);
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
            for hidden in ["none", "nothing"] {
                assert!(!names.contains(&format!("{flag} {hidden}")));
            }
        }
    }
}
