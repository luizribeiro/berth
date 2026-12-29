//! Which operations each command uses.
//!
//! Every command module says so in `bindings`, beside the Clap definitions that it is about. A test
//! writes that to `commands.json`, from which `just features` knows what a command is for. The tests
//! with a fake node compare it with what the commands ask for.

use std::{collections::BTreeMap, fmt::Display};

use clap::{Arg, Command};
use roost_api::{Collection, OPS, Op};
use serde_json::json;

use crate::object::Kind;

#[derive(Clone, Debug, Default)]
pub struct Binding {
    /// Below the parent command, with a dot between levels.
    name: String,
    /// What the command is for.
    pub operations: Vec<&'static str>,
    /// What it also asks for on the way. This leaves out what the client library asks for to find a
    /// node, such as `placement.plan` and `roster.get`, and `operation.get` if the command has
    /// `--no-wait`.
    pub needs: Vec<&'static str>,
    reason: Option<&'static str>,
}

pub fn bind<P, Q, B, R>(name: &str, op: &Op<P, Q, B, R>) -> Binding {
    Binding::default().named(name).and(op)
}

/// A command that asks no node, and why it can do without.
pub fn local(name: &str, reason: &'static str) -> Binding {
    Binding::default().named(name).note(reason)
}

pub fn under(parent: &str, bindings: impl IntoIterator<Item = Binding>) -> Vec<Binding> {
    let below = |binding: Binding| {
        let name = format!("{parent}.{}", binding.name);
        binding.named(&name)
    };
    bindings.into_iter().map(below).collect()
}

impl<R: Collection> Kind<R> {
    pub fn bindings(&self) -> [Binding; 4] {
        [
            bind("list", &R::LIST),
            bind("show", &R::GET),
            bind("set", &R::PUT).needs(&R::GET),
            bind("delete", &R::DELETE),
        ]
    }
}

impl Binding {
    pub fn named(mut self, name: &str) -> Self {
        name.clone_into(&mut self.name);
        self
    }

    pub fn and<P, Q, B, R>(mut self, op: &Op<P, Q, B, R>) -> Self {
        self.operations.push(op.spec.id);
        self
    }

    pub fn needs<P, Q, B, R>(mut self, op: &Op<P, Q, B, R>) -> Self {
        self.needs.push(op.spec.id);
        self
    }

    /// What the operations alone do not tell about the command.
    pub fn note(mut self, reason: &'static str) -> Self {
        self.reason = Some(reason);
        self
    }
}

fn runnable<'a>(command: &'a Command, prefix: &str, found: &mut BTreeMap<String, &'a Command>) {
    for command in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        let name = format!("{prefix}{}", command.get_name());
        runnable(command, &format!("{name}."), found);
        if !command.is_subcommand_required_set() {
            found.insert(name, command);
        }
    }
}

/// The arguments of a command as people write them, such as `--output -o table|json`.
fn arguments(command: &Command) -> Vec<String> {
    let spell = |arg: &Arg| {
        let mut words = Vec::from_iter(arg.get_long().map(|long| format!("--{long}")));
        words.extend(arg.get_short().map(|short| format!("-{short}")));
        if arg.is_positional() {
            let names = arg.get_value_names().unwrap_or_default();
            let name = names
                .first()
                .map_or(arg.get_id().as_str(), |name| name.as_str());
            words.push(format!("<{name}>"));
        }
        let choices = arg.get_possible_values();
        if arg.get_action().takes_values() && !choices.is_empty() {
            let choices = choices.iter().map(|choice| choice.get_name());
            words.push(Vec::from_iter(choices).join("|"));
        }
        words.join(" ")
    };
    let seen = command.get_arguments().filter(|arg| !arg.is_hide_set());
    seen.map(spell).collect()
}

/// What `commands.json` has to say, or what is wrong with the bindings.
pub fn inventory(root: &Command, bindings: &[Binding]) -> Result<String, String> {
    let mut commands = BTreeMap::new();
    runnable(root, "", &mut commands);
    let mut bound = BTreeMap::new();
    for binding in bindings {
        let name = &binding.name;
        if !commands.contains_key(name) {
            return Err(format!("{name}: there is no such command"));
        }
        if bound.insert(name, binding).is_some() {
            return Err(format!("{name}: bound twice"));
        }
    }
    let mut entries = Vec::new();
    for (name, command) in &commands {
        let binding = bound.get(name);
        let binding = binding.ok_or(format!("{name}: say in `bindings` what it uses"))?;
        // The catalogue would take the command and the operation for one feature.
        let is_other = !binding.operations.contains(&name.as_str());
        if is_other && OPS.iter().any(|op| op.id == name) {
            return Err(format!("{name}: it is not for the operation of its name"));
        }
        let aliases: Vec<_> = command.get_all_aliases().collect();
        let waits = (command.get_arguments()).any(|arg| arg.get_id() == "no_wait");
        entries.push(object(&[
            ("path", &json!(name)),
            ("aliases", &json!(aliases)),
            ("operations", &json!(binding.operations)),
            ("needs", &json!(binding.needs)),
            ("waits", &json!(waits)),
            ("reason", &json!(binding.reason)),
            ("args", &json!(arguments(command))),
        ]));
    }
    // A line for each entry, so that a difference shows only what changed.
    let commands = entries.join(",\n");
    let args = json!(arguments(root));
    Ok(format!(
        "{{\n\"args\": {args},\n\"commands\": [\n{commands}\n]\n}}\n"
    ))
}

/// The members of a JSON object that say something.
fn object(members: &[(&str, &dyn Display)]) -> String {
    let mut said = Vec::new();
    for (name, value) in members {
        let value = value.to_string();
        if !["null", "false", "[]"].contains(&value.as_str()) {
            said.push(format!("\"{name}\":{value}"));
        }
    }
    format!("{{{}}}", said.join(","))
}

mod tests {
    use roost_api::ops::{VM_GET, VM_START};

    use super::*;

    /// What is wrong with the bindings of `vm try`.
    fn problem(bindings: &[Binding]) -> String {
        let vm = Command::new("vm").subcommand_required(true);
        let vm = vm.subcommand(Command::new("try"));
        let root = Command::new("roost").subcommand(vm);
        inventory(&root, bindings).err().unwrap_or_default()
    }

    #[test]
    fn a_command_has_to_say_what_it_uses() {
        assert_eq!(problem(&[]), "vm.try: say in `bindings` what it uses");
        assert_eq!(problem(&[bind("vm.try", &VM_GET)]), "");
        assert_eq!(problem(&[local("vm.try", "why")]), "");
    }

    #[test]
    fn a_binding_is_about_one_command() {
        let known = bind("vm.try", &VM_GET);
        let unknown = [known.clone(), bind("vm.tried", &VM_GET)];
        assert_eq!(problem(&unknown), "vm.tried: there is no such command");
        let twice = [known.clone(), known];
        assert_eq!(problem(&twice), "vm.try: bound twice");
    }

    #[test]
    fn a_command_with_the_name_of_an_operation_is_for_it() {
        let root = Command::new("roost").subcommand(Command::new("vm.start"));
        let problem = |binding| inventory(&root, &[binding]).err().unwrap_or_default();
        let other = bind("vm.start", &VM_GET).needs(&VM_START);
        assert_eq!(
            problem(other),
            "vm.start: it is not for the operation of its name"
        );
        assert_eq!(problem(bind("vm.start", &VM_GET).and(&VM_START)), "");
    }

    #[test]
    fn the_inventory_has_a_line_for_each_command() {
        let start = Command::new("start").alias("boot");
        let start = start.arg(clap::arg!(no_wait: -n --"no-wait"));
        let start = start.arg(clap::arg!(<to> "").value_parser(["on", "off"]));
        let vm = Command::new("vm").subcommand_required(true);
        let vm = vm.subcommands([start, Command::new("help"), Command::new("old").hide(true)]);
        let bindings = [
            bind("start", &VM_START).needs(&VM_GET),
            local("help", "why"),
        ];
        let expected = r#"{
"args": [],
"commands": [
{"path":"vm.help","reason":"why"},
{"path":"vm.start","aliases":["boot"],"operations":["vm.start"],"needs":["vm.get"],"waits":true,"args":["--no-wait -n","<to> on|off"]}
]
}
"#;
        let root = Command::new("roost").subcommand(vm);
        let found = inventory(&root, &under("vm", bindings));
        assert_eq!(found.as_deref(), Ok(expected));
    }
}
